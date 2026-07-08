//! Egui-based renderer for UI commands

use crate::loader::image::{ImageLoader, ImageState};

use zo_runtime_render::aot::LIST_WIDGET_FLAG;
use zo_runtime_render::layout::InteractionAuthors;
use zo_runtime_render::layout::{LayoutTree, collapse_text};
use zo_runtime_render::render::{EventId, EventPayload, Render, WidgetId};
use zo_ui_protocol::style::{
  ComputedStyle, FontFamily, Overflow, Rgba, StylePatch, cascade,
};
use zo_ui_protocol::{Attr, ElementTag, EventKind, UiCommand};

use eframe::egui;
use rustc_hash::FxHashMap as HashMap;
use thin_vec::ThinVec;

/// State for managing UI elements
#[derive(Default)]
pub struct UiState {
  /// Text input values indexed by ID
  text_inputs: HashMap<u32, String>,
  /// Last-seen `value` attribute per input id. Compared
  /// against the incoming attr each frame; on mismatch,
  /// the program-side state has overwritten the input
  /// (`input_val = ""`) and the renderer's
  /// `text_inputs[id]` must be re-synced. Without this,
  /// the program-side clear silently keeps the stale
  /// user-typed text.
  last_value_attr: HashMap<u32, String>,
  /// Checkbox state per widget id, synced from the `checked`
  /// attribute the same way `text_inputs` syncs from `value`.
  checkboxes: HashMap<u32, bool>,
  /// Last-seen `checked` attribute per checkbox id — the resync
  /// gate (program-side `agreed = false` overrides the toggle).
  last_checked_attr: HashMap<u32, bool>,
  /// Radio group selection: `name` → the selected option `value`.
  /// Radios sharing a `name` are mutually exclusive.
  radios: HashMap<String, String>,
  /// Select (dropdown) current value per widget id.
  selects: HashMap<u32, String>,
  /// Range-slider live values, same resync protocol as
  /// `text_inputs`.
  sliders: HashMap<u32, f64>,
  /// Events fired this frame and waiting to be drained
  /// by the runtime, as `(widget_id, kind, payload)`. The
  /// `payload.value` is empty for `Click`-shaped events
  /// and carries the input's current text for the
  /// payload-bearing kinds (`Input`, `Change`, `Submit`).
  pending_events: ThinVec<(u32, EventKind, EventPayload)>,
}

/// Egui-based renderer for zo UI commands
pub struct Renderer {
  state: UiState,
  /// Store commands for rendering in the egui context
  pending_commands: ThinVec<UiCommand>,
  /// Async image loader — decodes on a worker thread,
  /// uploads textures to the GPU on the main thread.
  image_loader: ImageLoader,
  /// Scroll offset per scroll container, keyed by the container's
  /// COMMAND index (stable across frames for a static structure).
  /// The renderer owns scrolling — no egui `ScrollArea` — so every
  /// target consuming the shared solve stays pixel-identical.
  scroll_offsets: HashMap<usize, egui::Vec2>,
}

impl Renderer {
  /// Creates native [`Renderer`] instance.
  pub fn new() -> Self {
    Self {
      state: UiState::default(),
      pending_commands: ThinVec::new(),
      image_loader: ImageLoader::new(),
      scroll_offsets: HashMap::default(),
    }
  }

  /// Render commands with an egui UI context. One shared Taffy
  /// solve fixes geometry; egui paints widgets at the solved rects
  /// and routes their input — the row/column flow logic lives in
  /// the solver, identical to every other native target.
  pub fn render_with_ui(&mut self, ui: &mut egui::Ui) {
    // Drain pending image loads before rendering.
    self.image_loader.poll();

    if self.pending_commands.is_empty() {
      return;
    }

    let commands = std::mem::take(&mut self.pending_commands);

    let available = ui.available_size();
    let mut tree = LayoutTree::build(&commands);
    let rects = tree.solve((available.x, available.y));
    let styles = tree.styles();
    let authors = tree.authors();
    let interactions = tree.interactions();
    let origin = ui.min_rect().min;
    let scroll_ancestors = tree.scroll_ancestors();
    let content_sizes = tree.content_sizes();

    // --- scrolling, pass 1: fold each placement's ancestor-chain
    // translation and clip. Ancestors precede descendants in
    // placement order, so one forward pass suffices.
    let mut translations = vec![egui::Vec2::ZERO; rects.len()];
    let mut clips: Vec<Option<egui::Rect>> = vec![None; rects.len()];

    for i in 0..rects.len() {
      let Some(ancestor) = scroll_ancestors[i] else {
        continue;
      };

      let offset = self
        .scroll_offsets
        .get(&rects[ancestor].0)
        .copied()
        .unwrap_or(egui::Vec2::ZERO);

      translations[i] = translations[ancestor] - offset;

      let a = rects[ancestor].1;
      let a_rect = egui::Rect::from_min_size(
        origin + egui::vec2(a.x, a.y) + translations[ancestor],
        egui::vec2(a.width, a.height),
      );

      clips[i] = Some(match clips[ancestor] {
        Some(clip) => clip.intersect(a_rect),
        None => a_rect,
      });
    }

    // --- scrolling, pass 2: wheel input over a scroll container
    // adjusts its offset, clamped to the content overhang. `Hidden`
    // clips but never scrolls, so only Scroll/Auto listen.
    let wheel = ui.input(|input| input.smooth_scroll_delta);

    if wheel != egui::Vec2::ZERO {
      // Innermost hovered container wins: descendants come after
      // ancestors in placement order, so the LAST hovered hit is
      // the deepest.
      let mut target: Option<usize> = None;

      for (i, (_, rect)) in rects.iter().enumerate() {
        if !matches!(styles[i].overflow, Overflow::Scroll | Overflow::Auto) {
          continue;
        }

        let container = egui::Rect::from_min_size(
          origin + egui::vec2(rect.x, rect.y) + translations[i],
          egui::vec2(rect.width, rect.height),
        );

        if ui.rect_contains_pointer(container) {
          target = Some(i);
        }
      }

      if let Some(i) = target {
        let (_, rect) = rects[i];
        let (content_w, content_h) = content_sizes[i];
        let entry = self
          .scroll_offsets
          .entry(rects[i].0)
          .or_insert(egui::Vec2::ZERO);

        // Whole-point offsets: fractional smooth-scroll deltas
        // would land every translated rect off the pixel grid —
        // egui's `show_unaligned` debug paints orange edges on
        // those, and text shimmers.
        entry.x = (entry.x - wheel.x)
          .clamp(0.0, (content_w - rect.width).max(0.0))
          .round();
        entry.y = (entry.y - wheel.y)
          .clamp(0.0, (content_h - rect.height).max(0.0))
          .round();
      }
    }

    let debug_ids = std::env::var_os("ZO_DEBUG_IDS").is_some();
    let mut seen_ids: HashMap<egui::Id, (usize, egui::Rect)> =
      HashMap::default();

    for (i, (idx, rect)) in rects.iter().enumerate() {
      let placement = egui::Rect::from_min_size(
        origin + egui::vec2(rect.x, rect.y) + translations[i],
        egui::vec2(rect.width, rect.height),
      );

      // Fully-clipped placements still PLACE (their paint and
      // interaction are clipped away): egui's debug pass warns —
      // a bare red rect, `warn_if_rect_changes_id` — when a rect
      // reappears under a new id while the old id vanished, and
      // scrolling by a row pitch does exactly that if off-screen
      // rows are culled. Keeping every id alive satisfies the
      // "widgets merely shifted" heuristic. Virtualize when lists
      // get big enough to care.

      // Interaction states resolve at paint time: immediate mode
      // re-runs this every frame, so overlaying the matching state
      // patch on the static author patch is the whole mechanism —
      // no retained state machine. Focus needs the widget id egui
      // assigns during `put`, which doesn't exist yet here; it
      // lands with the form-controls phase.
      let (effective_style, effective_author) = resolve_interaction_state(
        ui,
        &commands[*idx],
        placement,
        (&styles[i], &authors[i]),
        &interactions[i],
      );

      // Every placement gets an explicit id scope keyed by its
      // COMMAND index: egui's auto-ids follow per-frame placement
      // order, and scroll culling changes that order between
      // frames — without the scope, every widget after a culled
      // row shifts identity and egui flags the clash (red debug
      // rect). The child scope also carries the clip: painting
      // and interaction constrain to the scroll chain, and the
      // caller's clip is untouched outside the scope.
      let scope = ui.push_id(("zo-cmd", *idx), |ui| {
        if let Some(clip) = clips[i] {
          let narrowed = clip.intersect(ui.clip_rect());

          ui.set_clip_rect(narrowed);
        }

        self.put_command(
          ui,
          &commands,
          *idx,
          placement,
          &effective_style,
          &effective_author,
        );
      });

      // `ZO_DEBUG_IDS=1` mirrors egui's id-clash rule on OUR side
      // and names both parties (egui only paints the second): the
      // per-placement scope id must be unique per pass; a repeat
      // with a different rect is exactly the red-rect condition.
      if debug_ids {
        let scope_id = scope.response.id;

        if let Some((prev_idx, prev_rect)) =
          seen_ids.insert(scope_id, (*idx, placement))
        {
          eprintln!(
            "zo-debug-ids: scope {scope_id:?} reused — cmd {prev_idx} \
             at {prev_rect:?} vs cmd {idx} at {placement:?}",
          );
        }
      }
    }
  }

  /// Paint the placed leaf at `commands[idx]` into `rect` and route
  /// its input. Containers carry no entry, so this only ever sees a
  /// paintable widget (button, image, input, text tag, free text).
  /// `style` is the resolved cascade; `author` says which colours the
  /// stylesheet declared, so undeclared widgets keep egui's defaults.
  fn put_command(
    &mut self,
    ui: &mut egui::Ui,
    commands: &[UiCommand],
    idx: usize,
    rect: egui::Rect,
    style: &ComputedStyle,
    author: &StylePatch,
  ) {
    match &commands[idx] {
      UiCommand::Element { tag, attrs, .. } => match tag {
        ElementTag::Button => {
          let id = attr_num(attrs, "data-id").unwrap_or(0);
          let mut label = egui::RichText::new(collapse_text(commands, idx + 1));

          // Declared `color` paints the title; otherwise egui's
          // default button text colour stands.
          if author.color.is_some() {
            label = label.color(rgba_to_color32(style.color));
          }

          let mut button = egui::Button::new(label);

          if author.background.is_some() {
            button = button.fill(rgba_to_color32(style.background));
          }

          if author.border_width.is_some() || author.border_color.is_some() {
            button = button.stroke(egui::Stroke::new(
              style.border_width.max(1.0),
              rgba_to_color32(style.border_color),
            ));
          }

          if author.border_radius.is_some() {
            button = button.corner_radius(egui::CornerRadius::same(
              style.border_radius as u8,
            ));
          }

          let enabled = !attr_flag(attrs, "disabled");
          let clicked = ui
            .add_enabled_ui(enabled, |ui| ui.put(rect, button).clicked())
            .inner;

          if clicked {
            self.state.pending_events.push((
              id,
              EventKind::Click,
              EventPayload::default(),
            ));
          }
        }

        ElementTag::Img => {
          let src = attr_str(attrs, "src").unwrap_or("");

          self.put_image(ui, src, rect);
        }

        ElementTag::Input => match attr_str(attrs, "type").unwrap_or("text") {
          "checkbox" => self.put_checkbox(ui, attrs, rect),
          "radio" => self.put_radio(ui, attrs, rect),
          "range" => self.put_range(ui, attrs, rect),
          _ => self.put_input(ui, attrs, rect),
        },

        ElementTag::Textarea => self.put_input(ui, attrs, rect),

        ElementTag::Select => self.put_select(ui, commands, idx, attrs, rect),

        ElementTag::Progress => {
          let value = attr_float(attrs, "value").unwrap_or(0.0);
          let max = attr_float(attrs, "max").unwrap_or(1.0);
          let fraction = if max > 0.0 {
            (value / max).clamp(0.0, 1.0) as f32
          } else {
            0.0
          };

          ui.put(rect, egui::ProgressBar::new(fraction));
        }

        t if t.is_text_tag() => {
          let content = collapse_text(commands, idx + 1);
          let text = apply_computed(egui::RichText::new(content), style);

          ui.put(rect, egui::Label::new(text));
        }

        // Containers paint their surface (shadow, fill, border)
        // behind the children the layout placed after them.
        _ => {
          paint_surface(ui, rect, style, author);
        }
      },

      UiCommand::Text(content) => {
        let text = apply_computed(egui::RichText::new(content), style);

        ui.put(rect, egui::Label::new(text));
      }

      _ => {}
    }
  }

  /// Place a text input at `rect`, syncing program-side value
  /// changes and emitting `@input` / `@submit` events.
  fn put_input(&mut self, ui: &mut egui::Ui, attrs: &[Attr], rect: egui::Rect) {
    let id = attr_num(attrs, "data-id").unwrap_or(0);
    let placeholder = attr_str(attrs, "placeholder").unwrap_or("");
    let value_attr = attr_str(attrs, "value").unwrap_or("").to_string();

    // Sync from the program-side `value` attribute when it has
    // changed since last frame — handles `input_val = ""` after an
    // Add click. User typing doesn't race because the typed text
    // fires `@input` first, and the handler's `input_val = e.value`
    // keeps the attribute in sync with what we already display.
    let resync = self
      .state
      .last_value_attr
      .get(&id)
      .map(|prev| prev != &value_attr)
      .unwrap_or(true);

    if resync {
      self.state.text_inputs.insert(id, value_attr.clone());
      self.state.last_value_attr.insert(id, value_attr);
    }

    let text = self.state.text_inputs.entry(id).or_default();
    let enabled = !attr_flag(attrs, "disabled");
    let response = ui
      .add_enabled_ui(enabled, |ui| {
        ui.put(
          rect,
          egui::TextEdit::singleline(text).hint_text(placeholder),
        )
      })
      .inner;

    if response.changed() {
      // `last_value_attr` tracks the program-side attribute only —
      // writing typed text here makes the next-frame resync wipe
      // `text_inputs[id]`.
      self.state.pending_events.push((
        id,
        EventKind::Input,
        EventPayload::with_value(text.clone()),
      ));
    }

    // `@submit` fires when the user hits Enter while the field has
    // focus. egui's idiom: the field loses focus on the Enter
    // keystroke that submits, so `lost_focus() && enter_pressed` is
    // the gate. Re-grab focus right after so the user can keep
    // typing without re-clicking the field.
    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
      self.state.pending_events.push((
        id,
        EventKind::Submit,
        EventPayload::with_value(text.clone()),
      ));

      response.request_focus();
    }
  }

  /// Place a checkbox at `rect`, bound to its `checked` attribute.
  /// Program-side writes (`agreed = false`) resync through
  /// `last_checked_attr`, mirroring `put_input`'s `value` sync; a
  /// user toggle fires `@change` carrying `"true"` / `"false"`.
  fn put_checkbox(
    &mut self,
    ui: &mut egui::Ui,
    attrs: &[Attr],
    rect: egui::Rect,
  ) {
    let id = attr_num(attrs, "data-id").unwrap_or(0);
    let checked_attr = attr_bool(attrs, "checked");

    // A per-row list checkbox reuses its widget id across DIFFERENT
    // items as the list grows/shrinks — the id encodes the row
    // POSITION, not the item's identity. Its interaction state must
    // not persist, or a removed row's "checked" leaks onto the new
    // row that reuses the slot (add → check → delete → add showed
    // the fresh todo pre-checked). Treat it as controlled: always
    // reflect the bound `checked` attr. A standalone checkbox keeps
    // its toggle until the program rebinds the value.
    let is_list_row = id & LIST_WIDGET_FLAG != 0;

    let resync = is_list_row
      || self
        .state
        .last_checked_attr
        .get(&id)
        .is_none_or(|prev| *prev != checked_attr);

    if resync {
      self.state.checkboxes.insert(id, checked_attr);
      self.state.last_checked_attr.insert(id, checked_attr);
    }

    let mut checked = self
      .state
      .checkboxes
      .get(&id)
      .copied()
      .unwrap_or(checked_attr);
    let response = ui.put(rect, egui::Checkbox::new(&mut checked, ""));

    self.state.checkboxes.insert(id, checked);

    if response.changed() {
      self.state.pending_events.push((
        id,
        EventKind::Change,
        EventPayload::with_value(checked.to_string()),
      ));
    }
  }

  /// Place a radio button at `rect`. Radios sharing a `name` are
  /// mutually exclusive — the group's selected `value` lives in
  /// `radios[name]`. An initial `checked` seeds the group default;
  /// a click selects this option and fires `@change` with its
  /// `value`.
  fn put_radio(&mut self, ui: &mut egui::Ui, attrs: &[Attr], rect: egui::Rect) {
    let id = attr_num(attrs, "data-id").unwrap_or(0);
    let group = attr_str(attrs, "name").unwrap_or("").to_string();
    let value = attr_str(attrs, "value").unwrap_or("").to_string();

    if attr_bool(attrs, "checked") && !self.state.radios.contains_key(&group) {
      self.state.radios.insert(group.clone(), value.clone());
    }

    let selected = self
      .state
      .radios
      .get(&group)
      .map(|chosen| chosen == &value)
      .unwrap_or(false);
    let response = ui.put(rect, egui::RadioButton::new(selected, ""));

    if response.clicked() {
      self.state.radios.insert(group, value.clone());
      self.state.pending_events.push((
        id,
        EventKind::Change,
        EventPayload::with_value(value),
      ));
    }
  }

  /// Place a dropdown at `rect`. The `<option>` children supply
  /// the choices (gathered from the command stream); the current
  /// value syncs from the `value` attribute and a selection fires
  /// `@change`. egui's `ComboBox` manages its own popup, so the
  /// widget is built inside a `max_rect` scope rather than `put`.
  fn put_select(
    &mut self,
    ui: &mut egui::Ui,
    commands: &[UiCommand],
    idx: usize,
    attrs: &[Attr],
    rect: egui::Rect,
  ) {
    let id = attr_num(attrs, "data-id").unwrap_or(0);
    let options = gather_options(commands, idx);
    let value_attr = attr_str(attrs, "value").unwrap_or("").to_string();

    let resync = self
      .state
      .last_value_attr
      .get(&id)
      .map(|prev| prev != &value_attr)
      .unwrap_or(true);

    if resync {
      let initial = if value_attr.is_empty() {
        options.first().cloned().unwrap_or_default()
      } else {
        value_attr.clone()
      };

      self.state.selects.insert(id, initial);
      self.state.last_value_attr.insert(id, value_attr);
    }

    let mut current = self.state.selects.get(&id).cloned().unwrap_or_default();
    let mut changed = false;

    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
      if attr_flag(attrs, "disabled") {
        ui.disable();
      }

      egui::ComboBox::from_id_salt(id)
        .selected_text(current.clone())
        .show_ui(ui, |ui| {
          for option in &options {
            if ui
              .selectable_value(&mut current, option.clone(), option.clone())
              .changed()
            {
              changed = true;
            }
          }
        });
    });

    self.state.selects.insert(id, current.clone());

    if changed {
      self.state.pending_events.push((
        id,
        EventKind::Change,
        EventPayload::with_value(current),
      ));
    }
  }

  /// `<input type="range">` → egui `Slider`. The value lives in
  /// renderer state and resyncs whenever the reactive `value`
  /// attr changes (same protocol as `put_input`); every drag
  /// movement fires `@input` — the 7GUIs "immediately, not on
  /// release" contract.
  fn put_range(&mut self, ui: &mut egui::Ui, attrs: &[Attr], rect: egui::Rect) {
    let id = attr_num(attrs, "data-id").unwrap_or(0);
    let min = attr_float(attrs, "min").unwrap_or(0.0);
    let max = attr_float(attrs, "max").unwrap_or(100.0);
    let step = attr_float(attrs, "step").unwrap_or(0.0);
    let value_attr = attr_str(attrs, "value").unwrap_or("").to_string();

    let resync = self
      .state
      .last_value_attr
      .get(&id)
      .map(|prev| prev != &value_attr)
      .unwrap_or(true);

    if resync {
      let initial = value_attr.parse::<f64>().unwrap_or(min);

      self.state.sliders.insert(id, initial);
      self.state.last_value_attr.insert(id, value_attr);
    }

    let mut value = self.state.sliders.get(&id).copied().unwrap_or(min);
    let enabled = !attr_flag(attrs, "disabled");

    let mut slider = egui::Slider::new(&mut value, min..=max);

    if step > 0.0 {
      slider = slider.step_by(step);
    }

    let changed = ui
      .add_enabled_ui(enabled, |ui| ui.put(rect, slider).changed())
      .inner;

    self.state.sliders.insert(id, value);

    if changed {
      self.state.pending_events.push((
        id,
        EventKind::Input,
        EventPayload::with_value(value.to_string()),
      ));
    }
  }

  /// Place an image at `rect`, driving the async loader's state
  /// machine (spinner while decoding, texture once ready).
  fn put_image(&mut self, ui: &mut egui::Ui, src: &str, rect: egui::Rect) {
    let size = rect.size();
    let ctx = ui.ctx().clone();
    let state = self.image_loader.state(src);

    match state {
      ImageState::Pending | ImageState::Loading => {
        ui.put(rect, egui::Spinner::new());
      }
      ImageState::Decoded(_) => {
        let image = match std::mem::replace(state, ImageState::Loading) {
          ImageState::Decoded(img) => img,
          _ => unreachable!(),
        };

        let texture =
          ctx.load_texture(src, image, egui::TextureOptions::default());

        ui.put(
          rect,
          egui::Image::from_texture(&texture).fit_to_exact_size(size),
        );

        *state = ImageState::Ready(texture);
      }
      ImageState::Ready(texture) => {
        ui.put(
          rect,
          egui::Image::from_texture(&*texture).fit_to_exact_size(size),
        );
      }
      ImageState::Failed(error) => {
        ui.put(
          rect,
          egui::Label::new(
            egui::RichText::new(format!("[image error: {error}]"))
              .color(egui::Color32::RED),
          ),
        );
      }
    }
  }

  /// Drain events fired this frame; the runtime dispatches
  /// each one against its registered handler.
  pub fn take_pending_events(
    &mut self,
  ) -> ThinVec<(u32, EventKind, EventPayload)> {
    std::mem::take(&mut self.state.pending_events)
  }
}

impl Render for Renderer {
  /// Queue commands for rendering
  fn render(&mut self, commands: &[UiCommand]) {
    self.pending_commands = commands.into();
  }

  /// Handle events from the UI
  fn handle_event(
    &mut self,
    widget_id: &WidgetId,
    event_id: &EventId,
    _event_data: ThinVec<u8>,
  ) {
    // This would be called by the application to handle events
    println!(
      "Renderer handling event: widget {} event {}",
      widget_id.0, event_id.0
    );
  }

  /// Initialize the renderer
  fn init(&mut self) -> Result<(), Box<dyn std::error::Error>> {
    Ok(())
  }

  /// Cleanup resources
  fn cleanup(&mut self) {
    self.pending_commands.clear();
    self.state.text_inputs.clear();
    self.state.pending_events.clear();
  }
}

impl Default for Renderer {
  fn default() -> Self {
    Self::new()
  }
}

// --- Element dispatch helpers ---

/// Look up the string value of a named attribute.
fn attr_str<'a>(attrs: &'a [Attr], name: &str) -> Option<&'a str> {
  for attr in attrs {
    if attr.name() == name {
      return attr.as_str();
    }
  }

  None
}

/// Look up the numeric value of a named attribute.
/// Overlay the interaction-state patches matching the element's
/// current pointer state onto its author patch, re-cascading when
/// anything applied. Returns the untouched base for elements
/// without state rules (the common case — one `is_empty` check).
fn resolve_interaction_state(
  ui: &egui::Ui,
  command: &UiCommand,
  rect: egui::Rect,
  base: (&ComputedStyle, &StylePatch),
  interactions: &InteractionAuthors,
) -> (ComputedStyle, StylePatch) {
  let (style, author) = base;

  if interactions.is_empty() {
    return (*style, *author);
  }

  let UiCommand::Element { tag, attrs, .. } = command else {
    return (*style, *author);
  };

  let hovered = ui.rect_contains_pointer(rect);
  let pressed = hovered && ui.input(|input| input.pointer.primary_down());
  let disabled = attr_flag(attrs, "disabled");

  let mut effective = *author;
  let mut applied = false;

  // Overlay order is specificity-by-state: hover under active
  // (a pressed pointer is also hovering), disabled last — a
  // disabled control must not light up under the pointer.
  if hovered && let Some(patch) = &interactions.hover {
    effective.overlay(patch);
    applied = true;
  }

  if pressed && let Some(patch) = &interactions.active {
    effective.overlay(patch);
    applied = true;
  }

  if disabled && let Some(patch) = &interactions.disabled {
    effective = *author;
    effective.overlay(patch);
    applied = true;
  }

  if !applied {
    return (*style, *author);
  }

  let resolved = cascade::resolve(tag.as_str(), Some(&effective), None);

  (resolved, effective)
}

/// True when a boolean attribute is SET: bare presence
/// (`<button disabled>`) or a truthy value. A reactive
/// `disabled={flag}` carries the CURRENT value (`0`/`false`
/// when clear), so presence alone would read a re-enabled
/// control as still disabled.
fn attr_flag(attrs: &[Attr], name: &str) -> bool {
  attrs.iter().any(|attr| {
    if attr.name() != name {
      return false;
    }

    if let Some(number) = attr.as_num() {
      return number != 0;
    }

    if let Some(text) = attr.as_str() {
      return !(text.is_empty() || text == "false" || text == "0");
    }

    true
  })
}

/// Paint a container's surface at its solved rect: shadow first
/// (behind), then the background fill, then the border stroke.
/// Each layer paints only when the stylesheet declared it, so
/// undeclared containers stay invisible exactly as before.
fn paint_surface(
  ui: &egui::Ui,
  rect: egui::Rect,
  style: &ComputedStyle,
  author: &StylePatch,
) {
  let radius = egui::CornerRadius::same(style.border_radius as u8);
  let painter = ui.painter();

  if let Some(shadow) = style.box_shadow {
    let egui_shadow = egui::epaint::Shadow {
      offset: [shadow.offset_x as i8, shadow.offset_y as i8],
      blur: shadow.blur as u8,
      spread: 0,
      color: rgba_to_color32(shadow.color),
    };

    painter.add(egui_shadow.as_shape(rect, radius));
  }

  if author.background.is_some() {
    painter.rect_filled(rect, radius, rgba_to_color32(style.background));
  }

  if style.border_width > 0.0 {
    painter.rect_stroke(
      rect,
      radius,
      egui::Stroke::new(
        style.border_width,
        rgba_to_color32(style.border_color),
      ),
      egui::StrokeKind::Inside,
    );
  }
}

/// Read a boolean attribute: present-and-truthy. A bare
/// `checked` (boolean attribute) or `checked="true"` both read
/// true; `checked="false"` reads false (the reactive bool's
/// rendered form).
fn attr_bool(attrs: &[Attr], name: &str) -> bool {
  match attrs.iter().find(|attr| attr.name() == name) {
    Some(attr) => attr.as_str().map(|v| v != "false").unwrap_or(true),
    None => false,
  }
}

/// Gather a `<select>`'s `<option>` choice strings by scanning the
/// command stream from the select element to its matching
/// `EndElement`. Each option's text becomes one choice.
fn gather_options(commands: &[UiCommand], select_idx: usize) -> Vec<String> {
  let mut options = Vec::new();
  let mut depth = 0i32;
  let mut idx = select_idx;

  while idx < commands.len() {
    match &commands[idx] {
      UiCommand::Element { tag, .. } => {
        if *tag == ElementTag::Option {
          options.push(collapse_text(commands, idx + 1));
        }

        depth += 1;
      }
      UiCommand::EndElement => {
        depth -= 1;

        if depth == 0 {
          break;
        }
      }
      _ => {}
    }

    idx += 1;
  }

  options
}

/// Numeric attribute as f64 — stored either as a `Num` (integer
/// literals) or a `Str` the reactive update wrote (`"12.5"`).
fn attr_float(attrs: &[Attr], name: &str) -> Option<f64> {
  attrs.iter().find(|attr| attr.name() == name).and_then(|a| {
    a.as_num()
      .map(f64::from)
      .or_else(|| a.as_str().and_then(|text| text.parse().ok()))
  })
}

fn attr_num(attrs: &[Attr], name: &str) -> Option<u32> {
  for attr in attrs {
    if attr.name() == name {
      return attr
        .as_num()
        .or_else(|| attr.as_str().and_then(|s| s.parse().ok()));
    }
  }

  None
}

/// Convert a target-agnostic `Rgba` from `zo-ui-protocol::style`
/// into the egui `Color32` the renderer talks to.
fn rgba_to_color32(c: Rgba) -> egui::Color32 {
  egui::Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

/// Apply a `ComputedStyle` to an `egui::RichText`. egui's text
/// API is intentionally narrow (no arbitrary font weight, no
/// percent line-height), so we collapse: weight ≥ 600 → strong,
/// `FontFamily::Mono` → monospace, italic → italics. Margins,
/// width, and the rest of the box model are honored by the
/// surrounding layout code, not by `RichText`.
fn apply_computed(rt: egui::RichText, style: &ComputedStyle) -> egui::RichText {
  let mut rt = rt.size(style.font_size).color(rgba_to_color32(style.color));

  if style.font_weight >= 600 {
    rt = rt.strong();
  }

  if matches!(style.font_style, zo_ui_protocol::style::FontStyle::Italic) {
    rt = rt.italics();
  }

  if matches!(style.font_family, FontFamily::Mono) {
    rt = rt.monospace();
  }

  if matches!(
    style.text_decoration,
    zo_ui_protocol::style::TextDecoration::Underline
  ) {
    rt = rt.underline();
  }

  rt
}
