//! ```sh
//! cargo test -p zo-runtime-native --test scroll_ids
//! ```
//!
//! Scrolling a pane must never trip egui's id-clash debug error:
//! widget identity has to stay stable
//! and unique while rows are culled, translated, and clipped.

use zo_runtime_native::renderer::Renderer;
use zo_runtime_render::render::Render;
use zo_ui_protocol::{Attr, ElementTag, PropValue, UiCommand};

use eframe::egui;
use egui_kittest::Harness;

/// The `zsx_overflow_scroll` shape: a bounded scroll pane with
/// twelve rows and one paragraph below it.
fn scroll_stream() -> Vec<UiCommand> {
  let mut cmds = vec![
    UiCommand::StyleSheet {
      css: ".pane { height: 100px; overflow: scroll; \
             border-width: 1px; border-color: #30363d; padding: 8px; }"
        .into(),
      scope: zo_ui_protocol::StyleScope::Global,
      scope_hash: None,
    },
    UiCommand::Element {
      tag: ElementTag::Div,
      attrs: vec![Attr::Prop {
        name: "class".into(),
        value: PropValue::Str("pane".into()),
      }],
      self_closing: false,
    },
  ];

  for row in 0..12 {
    cmds.push(UiCommand::Element {
      tag: ElementTag::P,
      attrs: vec![],
      self_closing: false,
    });
    cmds.push(UiCommand::Text(format!("row {row:02}")));
    cmds.push(UiCommand::EndElement);
  }

  cmds.push(UiCommand::EndElement);
  cmds.push(UiCommand::Element {
    tag: ElementTag::P,
    attrs: vec![],
    self_closing: false,
  });
  cmds.push(UiCommand::Text("below the pane".into()));
  cmds.push(UiCommand::EndElement);

  cmds
}

/// Every text drawn in the frame, flattened — the id-clash error
/// text surfaces here when egui detects a duplicate.
fn frame_texts(harness: &Harness<'_>) -> Vec<String> {
  harness
    .output()
    .shapes
    .iter()
    .flat_map(collect_shape_texts)
    .collect()
}

fn collect_shape_texts(clipped: &egui::epaint::ClippedShape) -> Vec<String> {
  let mut texts = Vec::new();

  collect_texts(&clipped.shape, &mut texts);
  texts
}

fn collect_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
  match shape {
    egui::epaint::Shape::Text(text) => {
      out.push(text.galley.job.text.clone());
    }
    egui::epaint::Shape::Vec(shapes) => {
      for inner in shapes {
        collect_texts(inner, out);
      }
    }
    _ => {}
  }
}

/// Count egui debug-warning rects: `warn_if_rect_changes_id`
/// paints a BARE red stroke (no caption — the message only goes
/// to `log::warn!`) with an unbounded clip. That was the live
/// "red rectangle below the pane": scrolling by a row pitch put
/// row K+1 bit-exactly on row K's previous rect while the culled
/// row K's id vanished from the pass.
fn red_warning_rects(harness: &Harness<'_>) -> usize {
  harness
    .output()
    .shapes
    .iter()
    .filter(|clipped| {
      clipped.clip_rect == egui::Rect::EVERYTHING
        && matches!(
          &clipped.shape,
          egui::epaint::Shape::Rect(rect)
            if rect.stroke.color == egui::Color32::RED
        )
    })
    .count()
}

#[test]
fn scrolling_never_trips_the_id_clash_error() {
  let mut renderer = Renderer::new();
  let commands = scroll_stream();

  // Mirror the real eframe shell exactly: the themed CentralPanel
  // wraps the renderer (`App::ui` in runtime.rs) — a harness that
  // skips the panel can miss shell-level id interactions.
  let mut harness = Harness::builder()
    .with_size(egui::vec2(800.0, 600.0))
    .with_pixels_per_point(2.0)
    .build_ui(move |ui| {
      egui::CentralPanel::default()
        .frame(zo_runtime_native::theme::body_frame())
        .show_inside(ui, |ui| {
          renderer.render(&commands);
          renderer.render_with_ui(ui);
        });
    });

  // Frame 1: no scroll yet.
  harness.run();

  // Scroll in mixed steps (whole, fractional, row-pitch-sized)
  // across the pane so every alignment case renders: fractional
  // offsets exercise `show_unaligned`, pitch-sized ones land a
  // row bit-exactly on another row's previous rect — the
  // `warn_if_rect_changes_id` trigger.
  let deltas = [-8.0_f32, -7.3, -16.0, -37.44, -1.0, -20.0];

  for step in 0..36 {
    harness
      .input_mut()
      .events
      .push(egui::Event::PointerMoved(egui::pos2(60.0, 60.0)));
    harness.input_mut().events.push(egui::Event::MouseWheel {
      unit: egui::MouseWheelUnit::Point,
      delta: egui::vec2(0.0, deltas[step % deltas.len()]),
      phase: egui::TouchPhase::Move,
      modifiers: egui::Modifiers::default(),
    });
    harness.run_steps(1);

    let fires: Vec<String> = frame_texts(&harness)
      .into_iter()
      .filter(|text| text.contains('\u{1F525}'))
      .collect();

    assert!(
      fires.is_empty(),
      "id-clash error on scroll step {step}: {fires:?}"
    );

    let warnings = red_warning_rects(&harness);

    assert_eq!(warnings, 0, "bare red debug rect on scroll step {step}");
  }
}
