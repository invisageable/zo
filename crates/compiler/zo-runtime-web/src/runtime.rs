//! Web runtime for zo applications using wry webview

use zo_codegen_web::WebGen;

use zo_runtime_render::aot::{ListViewOp, UpdateReport, ViewDelta};
use zo_runtime_render::render::{
  EventPayload, EventRegistry, RuntimeConfig, build_event_map,
};
use zo_ui_protocol::ui::has_image_extension;
use zo_ui_protocol::{EventKind, UiCommand};

/// Web runtime for zo applications
pub struct Runtime {
  config: RuntimeConfig,
  events: EventRegistry,
  /// Shared command buffer — single source of truth.
  commands: std::sync::Arc<std::sync::Mutex<Vec<UiCommand>>>,
  /// Per-event report the registry fills; the patch loop reads its
  /// `removed` to drop a popped list item without an `innerHTML`
  /// rebuild.
  report: std::sync::Arc<std::sync::Mutex<UpdateReport>>,
}

impl Runtime {
  /// Create a new web runtime with default configuration
  pub fn new() -> Self {
    Self::with_config(RuntimeConfig::default())
  }

  /// Create a new web runtime with custom configuration
  pub fn with_config(config: RuntimeConfig) -> Self {
    Self {
      config,
      events: EventRegistry::new(),
      commands: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
      report: std::sync::Arc::new(std::sync::Mutex::new(
        UpdateReport::default(),
      )),
    }
  }

  /// Set the shared command buffer.
  pub fn set_shared_commands(
    &mut self,
    shared: std::sync::Arc<std::sync::Mutex<Vec<UiCommand>>>,
  ) {
    self.commands = shared;
  }

  /// Set event handler registry.
  pub fn set_events(&mut self, events: EventRegistry) {
    self.events = events;
  }

  /// Share the registry's update report so the patch loop can read what
  /// each event did (e.g. a popped list item).
  pub fn set_report(
    &mut self,
    report: std::sync::Arc<std::sync::Mutex<UpdateReport>>,
  ) {
    self.report = report;
  }

  /// Run the application with HTML in webview
  pub fn run(self) -> Result<(), Box<dyn std::error::Error>> {
    use winit::{
      application::ApplicationHandler,
      event::WindowEvent,
      event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
      window::{Window, WindowId},
    };
    use wry::WebView;

    let commands = self.commands.lock().unwrap().clone();
    let mut html_renderer = WebGen::new();
    let html = html_renderer.render_to_html(&commands);

    struct App {
      title: String,
      size: (f32, f32),
      html: String,
      events: EventRegistry,
      /// Current commands for diffing.
      commands: Vec<UiCommand>,
      /// Shared buffer — handlers write here.
      shared: std::sync::Arc<std::sync::Mutex<Vec<UiCommand>>>,
      /// Shared report — handlers fill it; the patch loop reads
      /// `removed` to drop a popped list item in place.
      report: std::sync::Arc<std::sync::Mutex<UpdateReport>>,
      /// Reused across patch-loop frames so the
      /// length-mismatch fallback's `render_body_inner`
      /// doesn't allocate a fresh `String` buffer +
      /// `event_map` each event.
      renderer: WebGen,
      proxy: EventLoopProxy<String>,
      // WebView must drop before Window.
      webview: Option<WebView>,
      window: Option<Window>,
    }

    impl ApplicationHandler<String> for App {
      fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let window_attrs = Window::default_attributes()
          .with_title(&self.title)
          .with_inner_size(winit::dpi::LogicalSize::new(
            self.size.0,
            self.size.1,
          ));

        let window = event_loop.create_window(window_attrs).unwrap();

        // Clone proxy for the IPC handler closure.
        let ipc_proxy = self.proxy.clone();

        // Serve the document and local image assets through a
        // custom `zo://` protocol. Loading the HTML via custom
        // protocol (instead of `with_html`) gives the page a
        // stable `zo://localhost` origin — same-origin requests
        // for `zo://localhost/<abs-path>` assets then succeed
        // where bare `file://` URLs would be blocked.
        let html = self.html.clone();

        let webview = wry::WebViewBuilder::new()
          .with_custom_protocol("zo".into(), move |_id, request| {
            serve_asset(&html, request)
          })
          .with_url("zo://localhost/")
          .with_ipc_handler(move |req| {
            // Forward IPC messages to the event loop.
            let body = req.body().clone();

            ipc_proxy.send_event(body).ok();
          })
          .with_bounds(wry::Rect {
            position: wry::dpi::LogicalPosition::new(0, 0).into(),
            size: wry::dpi::LogicalSize::new(
              self.size.0 as u32,
              self.size.1 as u32,
            )
            .into(),
          })
          .build_as_child(&window)
          .unwrap();

        self.window = Some(window);
        self.webview = Some(webview);
      }

      fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
      ) {
        match event {
          WindowEvent::CloseRequested => event_loop.exit(),
          WindowEvent::Resized(size) => {
            if let Some(wv) = &self.webview {
              let _ = wv.set_bounds(wry::Rect {
                position: wry::dpi::LogicalPosition::new(0, 0).into(),
                size: wry::dpi::LogicalSize::new(size.width, size.height)
                  .into(),
              });
            }
          }
          _ => {}
        }
      }

      fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: String) {
        // IPC messages from JS:
        //   "click:{widget_id}"           — no payload
        //   "input:{widget_id}:{value}"   — payload.value
        //   "focus:{widget_id}"           — no payload
        //   "submit:{widget_id}:{value}"  — payload.value (Enter)
        //   "change:{widget_id}:{value}"  — payload.value (future)
        //
        // Returning `None` here means the IPC frame is not
        // an event the runtime knows how to dispatch — silently
        // drop instead of panicking, since the JS bridge may
        // grow new prefixes ahead of the Rust side.
        let Some((widget_id, kind, payload)) = parse_ipc_event(&event) else {
          return;
        };

        // Rebuild from the current command buffer instead of
        // walking it linearly per IPC frame. With N elements
        // and one event per keystroke, the linear scan was
        // O(N) per character; the map is O(1). The keying on
        // (widget_id, kind) also lets a single input bind
        // both `@input` and `@submit` without overwriting.
        let handler_name = build_event_map(&self.commands)
          .get(&(widget_id.to_string(), kind))
          .cloned();

        if let Some(name) = handler_name {
          // Decode the firing row from the widget id (the DOM
          // `data-id` is the encoded decimal) so a per-row handler
          // (`fn(t, i) => … todos[i] …`) reads `i` via `zo_event_row`;
          // `-1` for a top-level control.
          zo_runtime_render::aot::set_event_row(
            zo_runtime_render::aot::event_row_of_widget(widget_id),
          );

          self.events.dispatch(&name, &payload);

          // Read updated commands + what the event did from shared
          // state.
          let updated = self.shared.lock().unwrap().clone();
          let delta = self.report.lock().unwrap().delta.clone();

          // `ZO_UI_TRACE=1` prints the patch path per event so a manual
          // run confirms the incremental path fired, not a silent
          // rebuild.
          if std::env::var_os("ZO_UI_TRACE").is_some() {
            let path = match &delta {
              ViewDelta::Removed(_) => "list-remove (removeChild + re-index)",
              ViewDelta::Inserted(_) => {
                "list-insert (insertAdjacentHTML + re-index)"
              }
              ViewDelta::Moved(_) => "list-move (relocate + re-index)",
              ViewDelta::MultiEdit(_) => {
                "list-multi-edit (replay ops + re-index)"
              }
              _ if self.commands.len() != updated.len() => {
                "rebuild (innerHTML)"
              }
              _ => "patch (text/attr in place)",
            };

            eprintln!("[zo-ui] {path}");
          }

          // Granular DOM update: walk the command diff and
          // emit a targeted JS patch for each changed
          // command. All elements carry a uniform
          // `data-zo-cmd="{idx}"` id, so the same selector
          // works for text, attributes, and future element
          // types.
          if let Some(wv) = &self.webview {
            let js = build_patch_js(
              &mut self.renderer,
              &self.commands,
              &updated,
              &delta,
            );

            if !js.is_empty() {
              wv.evaluate_script(&js).ok();
            }

            self.commands = updated;
          }
        }
      }
    }

    // Create event loop with user event support for IPC.
    let event_loop = EventLoop::<String>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();

    let mut app = App {
      title: self.config.title,
      size: self.config.size,
      html,
      events: self.events,
      commands,
      shared: self.commands,
      report: self.report,
      renderer: html_renderer,
      proxy,
      webview: None,
      window: None,
    };

    event_loop.run_app(&mut app)?;
    Ok(())
  }
}

impl Default for Runtime {
  fn default() -> Self {
    Self::new()
  }
}

/// Serve a request on the `zo://` custom protocol.
///
/// - `/` (or empty path) → the generated HTML document.
/// - a path to an image → the file at that absolute path, else the
///   asset's basename in the app's resource dir (a distributed `.app`
///   carries its assets there; the baked `src` may be a build-machine
///   path that no longer exists).
/// - any other path → 403. The page's own HTML, script and styles are
///   inlined, so images are all the protocol has to serve. Serving
///   every path would let any script that runs in the page read any
///   file the user can.
fn serve_asset(
  html: &str,
  request: wry::http::Request<Vec<u8>>,
) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
  use wry::http::{Response, header::CONTENT_TYPE};

  let path = request.uri().path();

  if path.is_empty() || path == "/" {
    return Response::builder()
      .header(CONTENT_TYPE, "text/html")
      .body(html.as_bytes().to_vec().into())
      .unwrap();
  }

  if !has_image_extension(std::path::Path::new(path)) {
    return Response::builder()
      .status(403)
      .header(CONTENT_TYPE, "text/plain")
      .body(Vec::<u8>::new().into())
      .unwrap();
  }

  // Custom protocol strips the scheme+host; `path` is the
  // absolute filesystem path with a single leading `/`.
  // On Windows, drive-letter paths reach us as `/C:/foo.png`
  // — strip the leading `/` so `std::fs::read` sees a valid
  // `C:/foo.png` path.
  let fs_path_str = uri_path_to_fs(path);

  // Absolute read first (the in-process `zo run` path resolves srcs to
  // real paths); fall back to the bundled copy by basename for a
  // relocated `.app`.
  let bytes = std::fs::read(&fs_path_str).ok().or_else(|| {
    bundle_resource(basename(&fs_path_str))
      .and_then(|resource| std::fs::read(resource).ok())
  });

  match bytes {
    Some(bytes) => Response::builder()
      .header(CONTENT_TYPE, mime_from_path(path))
      .body(bytes.into())
      .unwrap(),
    None => Response::builder()
      .status(404)
      .header(CONTENT_TYPE, "text/plain")
      .body(Vec::<u8>::new().into())
      .unwrap(),
  }
}

/// The macOS `.app` resource path for an asset `name` —
/// `<exe-dir>/../Resources/<name>` (the executable lives in
/// `Contents/MacOS/`, assets in `Contents/Resources/`). `None` when no
/// such file exists, so the in-process path (no bundle) skips it.
fn bundle_resource(name: &str) -> Option<std::path::PathBuf> {
  let exe = std::env::current_exe().ok()?;

  bundle_resource_in(exe.parent()?, name)
}

/// `<macos_dir>/../Resources/<name>` when it's a file. Split from
/// [`bundle_resource`] so the path logic is testable without the
/// process's real `current_exe` layout.
fn bundle_resource_in(
  macos_dir: &std::path::Path,
  name: &str,
) -> Option<std::path::PathBuf> {
  let resource = macos_dir.join("..").join("Resources").join(name);

  resource.is_file().then_some(resource)
}

/// The final path component of `path` (handles `/` and `\`).
fn basename(path: &str) -> &str {
  path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Convert a URI path (`/C:/foo.png` or `/tmp/foo.png`) to a
/// filesystem path string. On Windows, a leading `/` followed
/// by a drive letter is stripped (`/C:/foo.png` → `C:/foo.png`).
/// Unix paths pass through unchanged.
fn uri_path_to_fs(uri_path: &str) -> String {
  #[cfg(windows)]
  {
    // Match `/X:/...` where X is an ASCII letter.
    let bytes = uri_path.as_bytes();

    if bytes.len() >= 4
      && bytes[0] == b'/'
      && bytes[1].is_ascii_alphabetic()
      && bytes[2] == b':'
      && (bytes[3] == b'/' || bytes[3] == b'\\')
    {
      return uri_path[1..].to_string();
    }
  }

  uri_path.to_string()
}

/// Infer a MIME type from a file extension.
fn mime_from_path(path: &str) -> &'static str {
  let ext = std::path::Path::new(path)
    .extension()
    .and_then(|e| e.to_str())
    .map(|e| e.to_ascii_lowercase());

  match ext.as_deref() {
    Some("html" | "htm") => "text/html",
    Some("js") => "text/javascript",
    Some("css") => "text/css",
    Some("jpg" | "jpeg") => "image/jpeg",
    Some("png") => "image/png",
    Some("gif") => "image/gif",
    Some("webp") => "image/webp",
    Some("svg") => "image/svg+xml",
    _ => "application/octet-stream",
  }
}

/// Parse an IPC frame coming from `assets/bridge.js` into
/// `(widget_id, kind, EventPayload)`. The bridge encodes
/// no-payload events as `"<kind>:<id>"` and value-bearing
/// events as `"<kind>:<id>:<value>"`. Unrecognized prefixes
/// return `None` so the runtime can drop them.
///
/// Source of truth for which prefixes are valid is
/// `EventKind::from_name`; whether the value field is
/// expected is `EventKind::has_value_payload`. The kind
/// is returned alongside the id so the dispatcher can
/// match `(widget_id, kind)` instead of widget-only.
fn parse_ipc_event(event: &str) -> Option<(&str, EventKind, EventPayload)> {
  let (kind_name, rest) = event.split_once(':')?;
  let kind = EventKind::from_name(kind_name)?;

  if kind.has_value_payload() {
    let (id, value) = rest.split_once(':').unwrap_or((rest, ""));

    Some((id, kind, EventPayload::with_value(value)))
  } else {
    Some((rest, kind, EventPayload::default()))
  }
}

/// Whether `count` commands starting at `at` lie inside `cmds`.
fn block_in(cmds: &[UiCommand], at: usize, count: usize) -> bool {
  at.checked_add(count).is_some_and(|end| end <= cmds.len())
}

/// The script that replaces the whole body with `new` rendered.
fn full_body_js(renderer: &mut WebGen, new: &[UiCommand]) -> String {
  let html = renderer.render_body_inner(new);

  // The bridge.js click/input handlers were registered
  // on `document` (event delegation), so they survive
  // the innerHTML replacement — no need to re-attach.
  //
  // KNOWN: a full innerHTML replacement loses input
  // focus, scroll position, and IME composition state.
  // Still the path for inserts / reorders / multi-edits until
  // their keyed view ops land.
  format!("document.body.innerHTML={};", escape_js_string(&html),)
}

/// Build the JS patch string that brings the webview's DOM in
/// sync with `new` given the previously-rendered `old`
/// commands. Emits one `querySelector` + `textContent`
/// assignment per changed `UiCommand::Text`, and one
/// `querySelector` + `setAttribute` call per changed attribute
/// on a `UiCommand::Element`. Returns an empty string when
/// nothing changed. Extracted as a pure function so the logic
/// is unit-testable without a live webview.
///
/// Two cases the pairwise diff alone can't handle:
///
/// - **Length mismatch** (`new.len() != old.len()`) — list
///   bindings splice multiple commands into a single
///   placeholder slot, so the new buffer is longer. Trigger
///   a full body re-render via `WebGen::render_to_html`
///   so the new content reaches the DOM. Same shape the
///   native renderer uses (every frame reads the full shared
///   buffer).
///
/// - **`<input>` `value` attribute change** — `setAttribute`
///   only updates the *default* value; the live `.value`
///   property keeps the user-typed text. Set both so a
///   program-side clear (`input_val = ""`) actually empties
///   the field.
fn build_patch_js(
  renderer: &mut WebGen,
  old: &[UiCommand],
  new: &[UiCommand],
  delta: &ViewDelta,
) -> String {
  // A length-changing multi-edit: replay the lowered op sequence —
  // removes (descending) then inserts (ascending) — each editing the
  // DOM by data-zo-cmd id and re-indexing so the next op sees the
  // right ids. The aot gate guarantees a survivor throughout, so every
  // insert finds a live anchor (a full clear-then-refill reports
  // `Rebuild` instead).
  if let ViewDelta::MultiEdit(list_ops) = delta {
    // An insert reads its block from `new`. A hint that names
    // commands past the stream would slice out of range, so the
    // whole body is rendered in its place.
    let in_range = list_ops.iter().all(|op| match *op {
      ListViewOp::Insert { at, count, .. } => block_in(new, at, count),
      ListViewOp::Remove { .. } => true,
    });

    if !in_range {
      return full_body_js(renderer, new);
    }

    let mut js = String::new();

    for op in list_ops {
      match *op {
        ListViewOp::Remove { at, count } => {
          let shifted = at + count;

          js.push_str(&format!(
            "var e=document.querySelector('[data-zo-cmd=\"{at}\"]');\
             if(e)e.remove();\
             document.querySelectorAll('[data-zo-cmd]').forEach(function(n){{\
             var i=+n.getAttribute('data-zo-cmd');\
             if(i>={shifted})n.setAttribute('data-zo-cmd',i-{count});}});",
          ));
        }
        ListViewOp::Insert { at, count, .. } => {
          let displaced = at + count;
          let preceding = at.saturating_sub(count);
          let fragment = renderer.render_fragment(&new[at..at + count], at);

          // Bump ids at/after the splice to make room, then anchor on
          // the displaced item (mid / front) or, failing that, the
          // preceding item (tail).
          js.push_str(&format!(
            "document.querySelectorAll('[data-zo-cmd]').forEach(function(n){{\
             var i=+n.getAttribute('data-zo-cmd');\
             if(i>={at})n.setAttribute('data-zo-cmd',i+{count});}});\
             var d=document.querySelector('[data-zo-cmd=\"{displaced}\"]');\
             if(d)d.insertAdjacentHTML('beforebegin',{frag});\
             else{{var p=document.querySelector('[data-zo-cmd=\"{preceding}\"]');\
             if(p)p.insertAdjacentHTML('afterend',{frag});}}",
            frag = escape_js_string(&fragment),
          ));
        }
      }
    }

    return js;
  }

  // A reorder is same-length, so it must be caught before the pairwise
  // diff (which would text-patch every displaced item). Relocate the
  // item's DOM node, then re-number the two shifted id ranges: the
  // moved block by `to_at - from_at`, the items it passed by ∓count.
  if let ViewDelta::Moved(block) = delta
    && matches!(new.get(block.to_at), Some(UiCommand::Element { .. }))
  {
    let from_at = block.from_at;
    let to_at = block.to_at;
    let count = block.count;
    let from_end = from_at + count;
    let moved_delta = to_at as isize - from_at as isize;
    let (place, between_lo, between_hi, between_delta) = if from_at < to_at {
      ("after", from_end, to_at + count, -(count as isize))
    } else {
      ("before", to_at, from_at, count as isize)
    };

    return format!(
      "var m=document.querySelector('[data-zo-cmd=\"{from_at}\"]');\
       var a=document.querySelector('[data-zo-cmd=\"{to_at}\"]');\
       if(m&&a){{a.{place}(m);\
       document.querySelectorAll('[data-zo-cmd]').forEach(function(n){{\
       var i=+n.getAttribute('data-zo-cmd');var v=i;\
       if(i>={from_at}&&i<{from_end})v=i+({moved_delta});\
       else if(i>={between_lo}&&i<{between_hi})v=i+({between_delta});\
       n.setAttribute('data-zo-cmd',v);}});}}",
    );
  }

  if old.len() != new.len() {
    // A single list item popped: drop its root element by id and shift
    // every later element's id back over the gap. This keeps the
    // surviving DOM — and so its focus, scroll, and IME state — where a
    // full `innerHTML` rebuild would lose them.
    if let ViewDelta::Removed(block) = delta
      && old.len() == new.len() + block.count
      && matches!(old.get(block.at), Some(UiCommand::Element { .. }))
    {
      let at = block.at;
      let count = block.count;
      let shifted = at + count;

      return format!(
        "var e=document.querySelector('[data-zo-cmd=\"{at}\"]');\
         if(e)e.remove();\
         document.querySelectorAll('[data-zo-cmd]').forEach(function(n){{\
         var i=+n.getAttribute('data-zo-cmd');\
         if(i>={shifted})n.setAttribute('data-zo-cmd',i-{count});}});",
      );
    }

    // A single list item inserted mid-list: bump every id at or after
    // the splice up to make room, then splice just the new item's DOM
    // in before the element it displaced — the surviving DOM (and its
    // focus / scroll / IME state) stays put.
    if let ViewDelta::Inserted(block) = delta
      && new.len() == old.len() + block.count
      && block_in(new, block.at, block.count)
      && matches!(new.get(block.at), Some(UiCommand::Element { .. }))
    {
      let at = block.at;
      let count = block.count;
      let anchor = at + count;
      let fragment = renderer.render_fragment(&new[at..at + count], at);

      return format!(
        "document.querySelectorAll('[data-zo-cmd]').forEach(function(n){{\
         var i=+n.getAttribute('data-zo-cmd');\
         if(i>={at})n.setAttribute('data-zo-cmd',i+{count});}});\
         var a=document.querySelector('[data-zo-cmd=\"{anchor}\"]');\
         if(a)a.insertAdjacentHTML('beforebegin',{});",
        escape_js_string(&fragment),
      );
    }

    return full_body_js(renderer, new);
  }

  let mut js = String::new();

  for (idx, (a, b)) in old.iter().zip(new.iter()).enumerate() {
    if a == b {
      continue;
    }

    match (a, b) {
      // PCDATA node changed — replace element's text content
      // via the uniform `[data-zo-cmd]` selector.
      (_, UiCommand::Text(content)) => {
        js.push_str(&format!(
          "var e=document.querySelector(\
           '[data-zo-cmd=\"{idx}\"]');\
           if(e)e.textContent={};",
          escape_js_string(content),
        ));
      }
      // Element attrs changed — diff pairwise and emit
      // `setAttribute` for each updated attr. Works uniformly
      // for reactive `Attr::Dynamic` updates (the initial
      // value is re-stringified by the driver's patch loop)
      // and any other attribute source.
      (
        UiCommand::Element {
          tag: new_tag,
          attrs: old_attrs,
          ..
        },
        UiCommand::Element {
          attrs: new_attrs, ..
        },
      ) => {
        for (oa, na) in old_attrs.iter().zip(new_attrs.iter()) {
          if oa == na {
            continue;
          }

          let name = na.name();
          let value = attr_display_value(na);
          let is_input_value = name == "value"
            && matches!(
              new_tag,
              zo_ui_protocol::ElementTag::Input
                | zo_ui_protocol::ElementTag::Textarea
            );

          // For inputs/textareas, mirror the attribute
          // change onto the live `.value` property so a
          // program-side `input_val = ""` actually clears
          // what the user typed (HTML's `value` attribute
          // is the *default* value; the property holds
          // current text).
          if is_input_value {
            js.push_str(&format!(
              "var e=document.querySelector(\
               '[data-zo-cmd=\"{idx}\"]');\
               if(e){{e.value={};e.setAttribute({},{});}}",
              escape_js_string(&value),
              escape_js_string(name),
              escape_js_string(&value),
            ));
          } else {
            js.push_str(&format!(
              "var e=document.querySelector(\
               '[data-zo-cmd=\"{idx}\"]');\
               if(e)e.setAttribute({},{});",
              escape_js_string(name),
              escape_js_string(&value),
            ));
          }
        }
      }
      _ => {}
    }
  }

  js
}

/// Extract the display-string value of an `Attr`, collapsing
/// Prop / Dynamic / Style into a single `String`. Event attrs
/// flow through `UiCommand::Event` and return empty here.
fn attr_display_value(attr: &zo_ui_protocol::Attr) -> String {
  use zo_ui_protocol::Attr;

  match attr {
    Attr::Prop { value, .. } => value.to_display(),
    Attr::Dynamic { initial, .. } => initial.to_display(),
    Attr::Style { value, .. } => value.clone(),
    Attr::Event { .. } => String::new(),
  }
}

/// Escape a string for use as a JS string literal.
fn escape_js_string(s: &str) -> String {
  let mut out = String::with_capacity(s.len() + 2);

  out.push('"');

  for c in s.chars() {
    match c {
      '"' => out.push_str("\\\""),
      '\\' => out.push_str("\\\\"),
      '\n' => out.push_str("\\n"),
      '\r' => out.push_str("\\r"),
      '<' => out.push_str("\\x3c"),
      '>' => out.push_str("\\x3e"),
      _ => out.push(c),
    }
  }

  out.push('"');
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Build a `zo://localhost{path}` request. The path is
  /// normalized to forward slashes with a leading `/` so
  /// Windows temp paths (which contain backslashes) produce a
  /// valid URI instead of `InvalidUriChar`.
  fn request(path: &str) -> wry::http::Request<Vec<u8>> {
    let forward = path.replace('\\', "/");
    let with_leading = if forward.starts_with('/') {
      forward
    } else {
      format!("/{forward}")
    };

    wry::http::Request::builder()
      .uri(format!("zo://localhost{with_leading}"))
      .body(Vec::new())
      .unwrap()
  }

  #[test]
  fn parse_ipc_event_click_no_payload() {
    let (id, kind, payload) = parse_ipc_event("click:btn-7").unwrap();

    assert_eq!(id, "btn-7");
    assert_eq!(kind, EventKind::Click);
    assert_eq!(payload.value, "");
  }

  #[test]
  fn parse_ipc_event_input_extracts_value() {
    let (id, kind, payload) = parse_ipc_event("input:42:hello world").unwrap();

    assert_eq!(id, "42");
    assert_eq!(kind, EventKind::Input);
    assert_eq!(payload.value, "hello world");
  }

  #[test]
  fn parse_ipc_event_input_value_with_colons_kept_intact() {
    // The value field can contain `:` (URLs, time strings,
    // …). `split_once` peels just the first `:` after the
    // id, leaving the rest of the value verbatim.
    let (id, kind, payload) =
      parse_ipc_event("input:1:http://example.com").unwrap();

    assert_eq!(id, "1");
    assert_eq!(kind, EventKind::Input);
    assert_eq!(payload.value, "http://example.com");
  }

  #[test]
  fn parse_ipc_event_submit_extracts_value() {
    let (id, kind, payload) = parse_ipc_event("submit:42:hello world").unwrap();

    assert_eq!(id, "42");
    assert_eq!(kind, EventKind::Submit);
    assert_eq!(payload.value, "hello world");
  }

  #[test]
  fn parse_ipc_event_unknown_prefix_returns_none() {
    assert!(parse_ipc_event("doubletap:7").is_none());
    assert!(parse_ipc_event("noprefix").is_none());
  }

  #[test]
  fn mime_from_path_known_extensions() {
    assert_eq!(mime_from_path("/a.html"), "text/html");
    assert_eq!(mime_from_path("/a.htm"), "text/html");
    assert_eq!(mime_from_path("/a.js"), "text/javascript");
    assert_eq!(mime_from_path("/a.css"), "text/css");
    assert_eq!(mime_from_path("/a.jpg"), "image/jpeg");
    assert_eq!(mime_from_path("/a.jpeg"), "image/jpeg");
    assert_eq!(mime_from_path("/a.png"), "image/png");
    assert_eq!(mime_from_path("/a.gif"), "image/gif");
    assert_eq!(mime_from_path("/a.webp"), "image/webp");
    assert_eq!(mime_from_path("/a.svg"), "image/svg+xml");
  }

  #[test]
  fn mime_from_path_case_insensitive() {
    assert_eq!(mime_from_path("/a.PNG"), "image/png");
    assert_eq!(mime_from_path("/a.JPG"), "image/jpeg");
  }

  #[test]
  fn mime_from_path_unknown_is_octet_stream() {
    assert_eq!(mime_from_path("/a.xyz"), "application/octet-stream");
    assert_eq!(mime_from_path("/noext"), "application/octet-stream");
  }

  #[test]
  fn serve_asset_root_returns_html_document() {
    let html = "<!DOCTYPE html><html><body>hi</body></html>";
    let response = serve_asset(html, request("/"));

    assert_eq!(response.status(), 200);
    assert_eq!(
      response
        .headers()
        .get(wry::http::header::CONTENT_TYPE)
        .unwrap(),
      "text/html",
    );
    assert_eq!(response.body().as_ref(), html.as_bytes());
  }

  #[test]
  fn serve_asset_missing_file_returns_404() {
    let response =
      serve_asset("doc", request("/definitely/does/not/exist.png"));

    assert_eq!(response.status(), 404);
  }

  #[test]
  fn serve_asset_refuses_an_existing_file_that_is_not_an_image() {
    let manifest =
      std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");

    assert!(manifest.is_file());

    let response = serve_asset("doc", request(&manifest.to_string_lossy()));

    assert_eq!(response.status(), 403);
    assert!(response.body().is_empty());
  }

  #[test]
  fn serve_asset_existing_file_returns_bytes_and_mime() {
    // Write a real file so `std::fs::read` succeeds and we
    // can verify the content-type dispatch.
    let tmp = std::env::temp_dir().join("zo_serve_asset_test.png");
    let payload: &[u8] = b"\x89PNG\r\n\x1a\nfake";

    std::fs::write(&tmp, payload).unwrap();

    let path = format!("{}", tmp.to_string_lossy());
    let response = serve_asset("doc", request(&path));

    assert_eq!(response.status(), 200);
    assert_eq!(
      response
        .headers()
        .get(wry::http::header::CONTENT_TYPE)
        .unwrap(),
      "image/png",
    );
    assert_eq!(response.body().as_ref(), payload);

    let _ = std::fs::remove_file(&tmp);
  }

  #[test]
  fn basename_takes_final_path_component() {
    assert_eq!(basename("/Users/x/assets/logo.png"), "logo.png");
    assert_eq!(basename("logo.png"), "logo.png");
  }

  #[test]
  fn bundle_resource_resolves_against_the_app_layout() {
    // Mimic `Foo.app/Contents/{MacOS, Resources/asset.png}` — the
    // fallback a relocated `.app` uses when a baked `src` is gone.
    let root = std::env::temp_dir().join("zo_bundle_resource_test");
    let macos = root.join("Contents").join("MacOS");
    let resources = root.join("Contents").join("Resources");

    std::fs::create_dir_all(&macos).unwrap();
    std::fs::create_dir_all(&resources).unwrap();
    std::fs::write(resources.join("asset.png"), b"x").unwrap();

    assert!(bundle_resource_in(&macos, "asset.png").is_some());
    assert!(bundle_resource_in(&macos, "missing.png").is_none());

    let _ = std::fs::remove_dir_all(&root);
  }

  // ─── build_patch_js tests ──────────────────────────────

  use zo_runtime_render::aot::{InsertedItems, MovedItems, RemovedItems};
  use zo_ui_protocol::{Attr, ElementTag, PropValue};

  fn text(s: &str) -> UiCommand {
    UiCommand::Text(s.into())
  }

  fn img(attrs: Vec<Attr>) -> UiCommand {
    UiCommand::Element {
      tag: ElementTag::Img,
      attrs,
      self_closing: true,
    }
  }

  #[test]
  fn build_patch_js_rebuilds_when_a_hint_is_out_of_range() {
    let old = vec![text("a")];
    let new = vec![text("a"), text("b")];

    // Both hints name a block past the end of the stream.
    let inserted = build_patch_js(
      &mut WebGen::new(),
      &old,
      &new,
      &ViewDelta::Inserted(InsertedItems { at: 1, count: 5 }),
    );

    let multi = build_patch_js(
      &mut WebGen::new(),
      &old,
      &new,
      &ViewDelta::MultiEdit(vec![zo_runtime_render::aot::ListViewOp::Insert {
        at: 7,
        count: 3,
        index: 0,
      }]),
    );

    assert!(inserted.contains("innerHTML"), "falls back: {inserted}");
    assert!(multi.contains("innerHTML"), "falls back: {multi}");
  }

  #[test]
  fn build_patch_js_empty_when_nothing_changed() {
    let old = vec![text("hello"), text("world")];
    let new = old.clone();

    assert_eq!(
      build_patch_js(&mut WebGen::new(), &old, &new, &ViewDelta::InPlace),
      ""
    );
  }

  #[test]
  fn build_patch_js_text_change_emits_textcontent_patch() {
    let old = vec![text("hello"), text("world")];
    let new = vec![text("hello"), text("zo")];

    let js =
      build_patch_js(&mut WebGen::new(), &old, &new, &ViewDelta::InPlace);

    // Only the second command changed — expect one patch on
    // idx=1 with the new content.
    assert!(
      js.contains("data-zo-cmd=\\\"1\\\"") || js.contains("data-zo-cmd=\"1\""),
      "should target index 1, got: {js}"
    );
    assert!(js.contains("textContent"), "should set textContent: {js}");
    assert!(js.contains("zo"), "should contain new value: {js}");
    assert!(
      !js.contains("hello"),
      "should NOT contain unchanged value: {js}"
    );
  }

  #[test]
  fn build_patch_js_element_attr_change_emits_setattribute() {
    let old = vec![img(vec![
      Attr::str_prop("data-id", "img_0"),
      Attr::str_prop("src", "/a.png"),
    ])];
    let new = vec![img(vec![
      Attr::str_prop("data-id", "img_0"),
      Attr::str_prop("src", "/b.png"),
    ])];

    let js =
      build_patch_js(&mut WebGen::new(), &old, &new, &ViewDelta::InPlace);

    assert!(js.contains("setAttribute"), "should setAttribute: {js}");
    assert!(js.contains("src"), "should target src attr: {js}");
    assert!(js.contains("/b.png"), "should use new value: {js}");
    assert!(!js.contains("/a.png"), "should NOT include old value: {js}");
  }

  #[test]
  fn build_patch_js_dynamic_attr_change_emits_setattribute() {
    let old = vec![img(vec![
      Attr::str_prop("data-id", "img_0"),
      Attr::Dynamic {
        name: "width".into(),
        var: 42,
        initial: PropValue::Num(128),
      },
    ])];
    let new = vec![img(vec![
      Attr::str_prop("data-id", "img_0"),
      Attr::Dynamic {
        name: "width".into(),
        var: 42,
        initial: PropValue::Num(256),
      },
    ])];

    let js =
      build_patch_js(&mut WebGen::new(), &old, &new, &ViewDelta::InPlace);

    assert!(js.contains("setAttribute"), "should setAttribute: {js}");
    assert!(js.contains("width"), "should target width attr: {js}");
    assert!(js.contains("256"), "should use new value: {js}");
  }

  #[test]
  fn build_patch_js_unchanged_attr_within_element_is_skipped() {
    // Only `src` changed; `data-id` stayed the same — expect
    // exactly one setAttribute call.
    let old = vec![img(vec![
      Attr::str_prop("data-id", "img_0"),
      Attr::str_prop("src", "/a.png"),
    ])];
    let new = vec![img(vec![
      Attr::str_prop("data-id", "img_0"),
      Attr::str_prop("src", "/b.png"),
    ])];

    let js =
      build_patch_js(&mut WebGen::new(), &old, &new, &ViewDelta::InPlace);

    assert_eq!(
      js.matches("setAttribute").count(),
      1,
      "exactly one setAttribute call expected, got: {js}"
    );
  }

  #[test]
  fn build_patch_js_multiple_commands_one_patch_per_change() {
    let old = vec![
      img(vec![Attr::str_prop("src", "/a.png")]),
      text("hello"),
      img(vec![Attr::str_prop("src", "/c.png")]),
    ];
    let new = vec![
      img(vec![Attr::str_prop("src", "/b.png")]),
      text("hello"),
      img(vec![Attr::str_prop("src", "/d.png")]),
    ];

    let js =
      build_patch_js(&mut WebGen::new(), &old, &new, &ViewDelta::InPlace);

    // Two attr changes (idx 0 and idx 2), no text change.
    assert_eq!(
      js.matches("setAttribute").count(),
      2,
      "two setAttribute calls expected, got: {js}"
    );
    assert_eq!(
      js.matches("textContent").count(),
      0,
      "no textContent calls expected, got: {js}"
    );
  }

  #[test]
  fn build_patch_js_list_remove_drops_item_in_place_not_innerhtml() {
    // <ul><li>a</li><li>b</li></ul> → pop "a": item root at cmd 1,
    // stride 3.
    let li = |s: &str| {
      vec![
        UiCommand::Element {
          tag: ElementTag::Li,
          attrs: vec![],
          self_closing: false,
        },
        text(s),
        UiCommand::EndElement,
      ]
    };
    let ul = || UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    };

    let mut old = vec![ul()];
    old.extend(li("a"));
    old.extend(li("b"));
    old.push(UiCommand::EndElement);

    let mut new = vec![ul()];
    new.extend(li("b"));
    new.push(UiCommand::EndElement);

    let js = build_patch_js(
      &mut WebGen::new(),
      &old,
      &new,
      &ViewDelta::Removed(RemovedItems { at: 1, count: 3 }),
    );

    assert!(!js.contains("innerHTML"), "a pop must not rebuild: {js}");
    assert!(js.contains(".remove()"), "drops the item element: {js}");
    assert!(
      js.contains("[data-zo-cmd=\"1\"]"),
      "targets the removed item root at index 1: {js}"
    );
    assert!(
      js.contains("forEach") && js.contains("setAttribute"),
      "re-indexes the surviving elements: {js}"
    );
  }

  #[test]
  fn build_patch_js_length_change_without_hint_rebuilds() {
    // A length change with no `removed` / `inserted` hint falls back
    // to innerHTML.
    let old = vec![text("a")];
    let new = vec![text("a"), text("b")];

    let js =
      build_patch_js(&mut WebGen::new(), &old, &new, &ViewDelta::Rebuild);

    assert!(js.contains("innerHTML"), "no hint rebuilds: {js}");
  }

  #[test]
  fn build_patch_js_mid_insert_splices_in_place() {
    // <ul><li>a</li><li>b</li></ul> — insert "c" before "b" (item b's
    // `<li>` is at command 4). The hint drives an in-place splice, not
    // an innerHTML rebuild.
    let li = |t: &str| {
      vec![
        UiCommand::Element {
          tag: ElementTag::Li,
          attrs: vec![],
          self_closing: false,
        },
        UiCommand::Text(t.into()),
        UiCommand::EndElement,
      ]
    };
    let ul = || UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    };

    let mut old = vec![ul()];
    old.extend(li("a"));
    old.extend(li("b"));
    old.push(UiCommand::EndElement);

    let mut new = vec![ul()];
    new.extend(li("a"));
    new.extend(li("c"));
    new.extend(li("b"));
    new.push(UiCommand::EndElement);

    let js = build_patch_js(
      &mut WebGen::new(),
      &old,
      &new,
      &ViewDelta::Inserted(InsertedItems { at: 4, count: 3 }),
    );

    assert!(
      !js.contains("innerHTML"),
      "a mid insert must not rebuild: {js}"
    );
    assert!(
      js.contains("insertAdjacentHTML"),
      "splices the new item's DOM in: {js}"
    );
    assert!(
      js.contains("[data-zo-cmd=\"7\"]"),
      "inserts before the displaced element (id 4 bumped to 7): {js}"
    );
    assert!(
      js.contains("forEach") && js.contains("setAttribute"),
      "re-indexes the shifted elements: {js}"
    );
    assert!(
      js.contains("data-zo-cmd=\\\"4\\\"") || js.contains("data-zo-cmd=\"4\""),
      "the inserted item carries its global id 4: {js}"
    );
  }

  #[test]
  fn build_patch_js_reorder_relocates_node_in_place() {
    // <ul><li>a</li><li>b</li><li>c</li></ul> — move c (root id 7) to
    // the front: from_at=7 > to_at=1, so it slots before "a", not a
    // rebuild.
    let li = |t: &str| {
      vec![
        UiCommand::Element {
          tag: ElementTag::Li,
          attrs: vec![],
          self_closing: false,
        },
        UiCommand::Text(t.into()),
        UiCommand::EndElement,
      ]
    };
    let ul = || UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    };

    let mut old = vec![ul()];
    old.extend(li("a"));
    old.extend(li("b"));
    old.extend(li("c"));
    old.push(UiCommand::EndElement);

    let mut new = vec![ul()];
    new.extend(li("c"));
    new.extend(li("a"));
    new.extend(li("b"));
    new.push(UiCommand::EndElement);

    let js = build_patch_js(
      &mut WebGen::new(),
      &old,
      &new,
      &ViewDelta::Moved(MovedItems {
        from_at: 7,
        to_at: 1,
        count: 3,
      }),
    );

    assert!(
      !js.contains("innerHTML"),
      "a reorder must not rebuild: {js}"
    );
    assert!(
      js.contains("a.before(m)"),
      "moves the node up, before the target position: {js}"
    );
    assert!(
      js.contains("[data-zo-cmd=\"7\"]") && js.contains("[data-zo-cmd=\"1\"]"),
      "grabs the moved item (7) and its anchor (1): {js}"
    );
    assert!(
      js.contains("forEach") && js.contains("setAttribute"),
      "re-indexes the shifted ranges: {js}"
    );
    assert!(
      js.contains("(-6)") && js.contains("(3)"),
      "moved block shifts by to-from, passed items by +count: {js}"
    );
  }

  #[test]
  fn build_patch_js_multi_remove_drops_each_in_place() {
    // <ul>a b c</ul> → remove a (root id 1) and c (root id 7). The ops
    // arrive descending, so each removeChild + re-index composes; no
    // rebuild.
    let li = |t: &str| {
      vec![
        UiCommand::Element {
          tag: ElementTag::Li,
          attrs: vec![],
          self_closing: false,
        },
        UiCommand::Text(t.into()),
        UiCommand::EndElement,
      ]
    };
    let ul = || UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    };

    let mut old = vec![ul()];
    old.extend(li("a"));
    old.extend(li("b"));
    old.extend(li("c"));
    old.push(UiCommand::EndElement);

    let mut new = vec![ul()];
    new.extend(li("b"));
    new.push(UiCommand::EndElement);

    let ops = [
      ListViewOp::Remove { at: 7, count: 3 },
      ListViewOp::Remove { at: 1, count: 3 },
    ];
    let js = build_patch_js(
      &mut WebGen::new(),
      &old,
      &new,
      &ViewDelta::MultiEdit(ops.to_vec()),
    );

    assert!(
      !js.contains("innerHTML"),
      "a multi-remove must not rebuild: {js}"
    );
    assert_eq!(
      js.matches(".remove()").count(),
      2,
      "one removeChild per dropped item: {js}"
    );
    assert!(
      js.contains("[data-zo-cmd=\"7\"]") && js.contains("[data-zo-cmd=\"1\"]"),
      "targets both dropped item roots (7 and 1): {js}"
    );
    assert!(
      js.contains("forEach") && js.contains("setAttribute"),
      "re-indexes the survivors: {js}"
    );
  }

  #[test]
  fn build_patch_js_mixed_multi_edit_replays_ops() {
    // <ul>a b</ul> → <ul>a c d</ul>: remove b, insert c and d. The
    // lowered ops — one remove then two inserts — replay in place, not
    // an innerHTML rebuild.
    let li = |t: &str| {
      vec![
        UiCommand::Element {
          tag: ElementTag::Li,
          attrs: vec![],
          self_closing: false,
        },
        UiCommand::Text(t.into()),
        UiCommand::EndElement,
      ]
    };
    let ul = || UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    };

    let mut old = vec![ul()];
    old.extend(li("a"));
    old.extend(li("b"));
    old.push(UiCommand::EndElement);

    let mut new = vec![ul()];
    new.extend(li("a"));
    new.extend(li("c"));
    new.extend(li("d"));
    new.push(UiCommand::EndElement);

    let ops = [
      ListViewOp::Remove { at: 4, count: 3 },
      ListViewOp::Insert {
        at: 4,
        count: 3,
        index: 1,
      },
      ListViewOp::Insert {
        at: 7,
        count: 3,
        index: 2,
      },
    ];
    let js = build_patch_js(
      &mut WebGen::new(),
      &old,
      &new,
      &ViewDelta::MultiEdit(ops.to_vec()),
    );

    assert!(
      !js.contains("innerHTML"),
      "a mixed multi-edit must not rebuild: {js}"
    );
    assert_eq!(
      js.matches(".remove()").count(),
      1,
      "one removeChild for b: {js}"
    );
    assert_eq!(
      js.matches("insertAdjacentHTML").count(),
      4,
      "two anchor branches (displaced / preceding) per inserted item: {js}"
    );
    // The fragment HTML is `escape_js_string`d, so `>c<` reads as the
    // escaped `\x3ec\x3c`.
    assert!(js.contains("\\x3ec\\x3c"), "renders the inserted c: {js}");
    assert!(js.contains("\\x3ed\\x3c"), "renders the inserted d: {js}");
  }
}
