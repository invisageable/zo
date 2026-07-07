//! Headless scripted-event driver for end-to-end UI testing.
//!
//! Gated by the `ZO_HEADLESS` env var, this stands in for the eframe
//! window. It drives the **real** compiled `_zo_dispatch` — through
//! the same [`EventRegistry`] callbacks the egui loop dispatches
//! through — against a scripted event sequence, and prints a snapshot
//! of the re-rendered command stream after the initial frame and each
//! event. That makes the click → state mutation → re-render chain
//! observable to an automated test with no GPU window.
//!
//! The driver mirrors the egui loop's per-event work exactly: resolve
//! the firing widget, seed `zo_event_row` from its id, then
//! `EventRegistry::dispatch`. So it exercises the genuine path —
//! compiled handler, runtime state FFIs, and the
//! `rebuild_with_regions` refresh — not a hand-built stand-in.

use zo_runtime_render::aot::{decode_row, set_event_row};
use zo_runtime_render::render::{EventPayload, EventRegistry};
use zo_ui_protocol::{EventKind, UiCommand};

use std::sync::{Arc, Mutex};

/// Line prefix opening a render snapshot for step `N` (`0` = the
/// initial frame). A test filters the program's own stdout from the
/// snapshot by this marker.
const STEP_MARK: &str = "@@ZO_HEADLESS_STEP";

/// Line prefix closing the render snapshot for step `N`.
const END_MARK: &str = "@@ZO_HEADLESS_END";

/// Drive the scripted event sequence and print a render snapshot after
/// the initial frame and each event.
///
/// The script comes from `ZO_HEADLESS_SCRIPT`: events separated by
/// `;`, each `kind:ordinal:payload`. `kind` is an event name
/// (`click`, `input`, `change`, `submit`, …); `ordinal` selects the
/// Nth control of that kind in the *current* render (0-based), which
/// for a list is the Nth row's control; `payload` is the value an
/// `@input`/`@change` handler reads. Selecting by kind + ordinal — not
/// a handler name — keeps a script stable against closure renumbering
/// and reads like a real user action ("toggle the 1st checkbox").
pub fn run(
  events: Option<&EventRegistry>,
  shared: &Arc<Mutex<Vec<UiCommand>>>,
) {
  dump(0, shared);

  let script = std::env::var("ZO_HEADLESS_SCRIPT").unwrap_or_default();

  for (step, raw) in script
    .split(';')
    .map(str::trim)
    .filter(|step| !step.is_empty())
    .enumerate()
  {
    let mut parts = raw.splitn(3, ':');
    let kind = parts.next().and_then(EventKind::from_name);
    let ordinal = parts
      .next()
      .and_then(|n| n.trim().parse().ok())
      .unwrap_or(0);
    let payload = parts.next().unwrap_or("");

    if let Some(kind) = kind {
      fire(events, shared, kind, ordinal, payload);
    }

    dump(step + 1, shared);
  }
}

/// Resolve the `ordinal`-th `Event` of `kind` in the current render
/// and dispatch it through the live registry — the same two calls the
/// egui loop makes per pending event (`set_event_row` then
/// `EventRegistry::dispatch`). A miss (no such control) is a no-op, so
/// the dump still prints and the test reports the mismatch.
fn fire(
  events: Option<&EventRegistry>,
  shared: &Arc<Mutex<Vec<UiCommand>>>,
  kind: EventKind,
  ordinal: usize,
  payload: &str,
) {
  let target = shared
    .lock()
    .unwrap()
    .iter()
    .filter_map(|command| match command {
      UiCommand::Event {
        widget_id,
        event_kind,
        handler,
      } if *event_kind == kind => Some((widget_id.clone(), handler.clone())),
      _ => None,
    })
    .nth(ordinal);

  if let Some((widget_id, handler)) = target {
    let row = widget_id.parse::<u32>().map(decode_row).unwrap_or(-1);

    set_event_row(row);

    if let Some(events) = events {
      events.dispatch(&handler, &EventPayload::with_value(payload));
    }
  }
}

/// Print a deterministic snapshot of the current command stream. Text
/// and event lines carry the observable content; sentinel-bearing text
/// (an unsubstituted list placeholder) is skipped so the dump reflects
/// what a viewer would see.
fn dump(step: usize, shared: &Arc<Mutex<Vec<UiCommand>>>) {
  let commands = shared.lock().unwrap_or_else(|e| e.into_inner());

  println!("{STEP_MARK} {step}");

  for command in commands.iter() {
    match command {
      UiCommand::Text(text) => {
        let text = text.trim();

        if !text.is_empty() && !text.contains('\u{0}') {
          println!("TEXT {text}");
        }
      }
      UiCommand::Element {
        tag,
        attrs,
        self_closing,
      } => {
        let slash = if *self_closing { " /" } else { "" };

        // Attrs make state visible to a script: `value={x}`
        // updates are the OBSERVABLE of an input-driven test
        // (the temperature converter's whole behavior is two
        // `value` attributes).
        let mut printed = String::new();

        for attr in attrs {
          // Auto-assigned routing ids are internal noise — a
          // shifted id would break every expectation without
          // telling the author anything about their program.
          if attr.name() == "data-id" {
            continue;
          }

          if let Some(text) = attr.as_str() {
            printed.push_str(&format!(" {}=\"{text}\"", attr.name()));
          } else if let Some(number) = attr.as_num() {
            printed.push_str(&format!(" {}={number}", attr.name()));
          } else {
            printed.push_str(&format!(" {}", attr.name()));
          }
        }

        println!("ELEM {tag:?}{printed}{slash}");
      }
      UiCommand::EndElement => println!("/ELEM"),
      UiCommand::Event {
        event_kind,
        handler,
        ..
      } => println!("EVENT {event_kind:?} {handler}"),
      UiCommand::StyleSheet { .. } => {}
    }
  }

  println!("{END_MARK} {step}");
}
