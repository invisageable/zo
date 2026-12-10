//! zo-ui-protocol - The shared contract between zo compiler and runtime
//!
//! This crate defines the UI command protocol that allows compiled zo code
//! to communicate with the zo runtime for rendering user interfaces.

use serde::{Deserialize, Serialize};

/// The per-item placeholder inside a list binding's recipe.
///
/// A list binding's item recipe is a `Vec<UiCommand>` sub-stream
/// (e.g. `<li>{t}</li>` → `Element(Li)`, `Text(SENTINEL)`,
/// `EndElement`). Codegen embeds it with this sentinel where the
/// item value goes; the runtime substitutes each array element
/// for the sentinel `Text` as it renders the list. The NUL
/// wrapping makes a collision with real user text impossible.
pub const LIST_ITEM_SENTINEL: &str = "\u{0}__zo_list_item__\u{0}";

/// The per-field placeholder inside a struct-list recipe, with the
/// field index appended (`…__N`). `<li>{t.task}</li>` over a
/// `[]Struct` embeds one of these per `{t.field}`; the runtime
/// substitutes `row[N]` for it. Same NUL-wrapped collision-proof
/// shape as [`LIST_ITEM_SENTINEL`].
pub const LIST_ITEM_FIELD_SENTINEL_PREFIX: &str = "\u{0}__zo_list_field__\u{0}";

/// Encode a field-`N` list placeholder (`LIST_ITEM_FIELD_SENTINEL_PREFIX`
/// + the index).
pub fn list_item_field_sentinel(field: u16) -> String {
  format!("{LIST_ITEM_FIELD_SENTINEL_PREFIX}{field}")
}

/// Decode a field-`N` list placeholder back to its index, or `None`
/// when `text` is not a field sentinel.
pub fn list_item_field_index(text: &str) -> Option<u16> {
  text
    .strip_prefix(LIST_ITEM_FIELD_SENTINEL_PREFIX)
    .and_then(|n| n.parse().ok())
}

/// Handler-name prefix for a row control wired to the item's own
/// closure field (`@change={t.on_click}` over a `Fn` field). The
/// suffix is the field index; each row dispatches the closure stored
/// at that field. Distinct from a synthesized parent-captured handler.
pub const LIST_ITEM_CLOSURE_HANDLER_PREFIX: &str = "__zo_item_closure_";

/// Encode the handler name for the item closure stored at field `N`.
pub fn list_item_closure_handler(field: u16) -> String {
  format!("{LIST_ITEM_CLOSURE_HANDLER_PREFIX}{field}")
}

/// Separates an item-closure handler name from the list it belongs
/// to.
const LIST_ITEM_CLOSURE_LIST_SEPARATOR: char = '@';

/// Decode an item-closure handler name back to its field index, or
/// `None` for an ordinary handler. The dispatcher reads the firing
/// row's field-`N` value (the closure box pointer) and invokes it.
/// The name may carry its list (see
/// [`list_item_closure_handler_in`]).
pub fn list_item_closure_field(name: &str) -> Option<u16> {
  name
    .strip_prefix(LIST_ITEM_CLOSURE_HANDLER_PREFIX)
    .and_then(|rest| rest.split(LIST_ITEM_CLOSURE_LIST_SEPARATOR).next())
    .and_then(|n| n.parse().ok())
}

/// The name an item-closure handler has in the list at position
/// `list` of the template, or `None` when `name` is an ordinary
/// handler. The compiler names the handler after the field alone,
/// so two lists whose rows keep a closure in the same field share a
/// name; the list tells their rows apart.
pub fn list_item_closure_handler_in(name: &str, list: u32) -> Option<String> {
  list_item_closure_field(name)?;

  Some(format!("{name}{LIST_ITEM_CLOSURE_LIST_SEPARATOR}{list}"))
}

/// Stylesheet scope.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub enum StyleScope {
  /// `$: { ... }` — styles only apply to the component.
  Scoped,
  /// `pub $: { ... }` — styles apply globally.
  Global,
}

/// The core UI command enum — the entire UI language,
/// modeled as a stream of HTML-parity open/close events with
/// every attribute flowing through a generic `Vec<Attr>`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub enum UiCommand {
  /// Open an HTML-parity element. Self-closing elements (img,
  /// input, br) emit no matching `EndElement`.
  Element {
    tag: ElementTag,
    attrs: Vec<Attr>,
    self_closing: bool,
  },

  /// Close the most recently opened non-self-closing element.
  EndElement,

  /// Inline text (HTML PCDATA). No style discriminator — the
  /// enclosing element's tag carries all visual semantics.
  Text(String),

  /// Event command (for event routing).
  Event {
    widget_id: String,
    event_kind: EventKind,
    handler: String,
  },

  /// Inject a stylesheet (scoped or global).
  StyleSheet {
    css: String,
    scope: StyleScope,
    /// Scope hash for class rewriting (e.g. `"_zo_a3f2"`).
    /// Present only when `scope == Scoped`.
    scope_hash: Option<String>,
  },
}

impl UiCommand {
  /// Get the numeric type code for memory layout (used in ARM codegen).
  pub fn type_code(&self) -> u32 {
    match self {
      Self::Element { .. } => 0,
      Self::EndElement => 1,
      Self::Text(_) => 2,
      Self::Event { .. } => 3,
      Self::StyleSheet { .. } => 4,
    }
  }

  /// Generic attribute setter for reactive updates. Finds an
  /// attribute named `name` on an `Element` command and
  /// overwrites its value with the parsed form of `value`.
  /// Updates both `Attr::Prop` and `Attr::Dynamic` entries so
  /// reactive bindings stay in sync with the initial eager
  /// value. No-op on non-`Element` commands or when the
  /// attribute is absent.
  pub fn set_attr(&mut self, name: &str, value: &str) {
    let Self::Element { attrs, .. } = self else {
      return;
    };

    for attr in attrs {
      if attr.name() != name {
        continue;
      }

      match attr {
        Attr::Prop { value: v, .. } => {
          *v = PropValue::parse(value);
        }
        Attr::Dynamic { initial, .. } => {
          *initial = PropValue::parse(value);
        }
        _ => {}
      }

      return;
    }
  }
}

/// HTML-parity element tag. One variant per enumerated tag, plus
/// a `Custom(String)` escape hatch for any tag the compiler hasn't
/// wired into the classifier.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub enum ElementTag {
  // Block containers
  Div,
  Section,
  Main,
  Article,
  Aside,
  Header,
  Footer,
  Nav,
  Form,
  Ul,
  Ol,
  Li,
  // Inline container
  Span,
  // Text (headings + paragraph)
  H1,
  H2,
  H3,
  H4,
  H5,
  H6,
  P,
  // Media
  Img,
  /// Determinate gauge: `<progress value={e} max={d}>`. A leaf
  /// the renderer paints as a filled bar; `value`/`max` ride the
  /// reactive Dynamic-attr machinery.
  Progress,
  // Interactive
  Button,
  Input,
  Textarea,
  // Dropdown: `<select>` + its `<option>` children.
  Select,
  Option,
  // Escape hatch for any HTML tag the compiler hasn't enumerated.
  Custom(String),
}

impl ElementTag {
  /// Canonical HTML tag name.
  pub fn as_str(&self) -> &str {
    match self {
      Self::Div => "div",
      Self::Section => "section",
      Self::Main => "main",
      Self::Article => "article",
      Self::Aside => "aside",
      Self::Header => "header",
      Self::Footer => "footer",
      Self::Nav => "nav",
      Self::Form => "form",
      Self::Ul => "ul",
      Self::Ol => "ol",
      Self::Li => "li",
      Self::Span => "span",
      Self::H1 => "h1",
      Self::H2 => "h2",
      Self::H3 => "h3",
      Self::H4 => "h4",
      Self::H5 => "h5",
      Self::H6 => "h6",
      Self::P => "p",
      Self::Img => "img",
      Self::Progress => "progress",
      Self::Button => "button",
      Self::Input => "input",
      Self::Textarea => "textarea",
      Self::Select => "select",
      Self::Option => "option",
      Self::Custom(s) => s.as_str(),
    }
  }

  /// Self-closing by default in HTML5 (img, input).
  pub fn is_self_closing_default(&self) -> bool {
    matches!(self, Self::Img | Self::Input)
  }

  /// Resolve a tag name (the bit between `<` and `>` /
  /// attributes) into an `ElementTag`. Unknown names fall
  /// back to `Custom` so user code can compose any HTML
  /// tag the renderer understands generically.
  pub fn from_name(name: &str) -> Option<Self> {
    Some(match name {
      "div" => Self::Div,
      "section" => Self::Section,
      "main" => Self::Main,
      "article" => Self::Article,
      "aside" => Self::Aside,
      "header" => Self::Header,
      "footer" => Self::Footer,
      "nav" => Self::Nav,
      "form" => Self::Form,
      "ul" => Self::Ul,
      "ol" => Self::Ol,
      "li" => Self::Li,
      "span" => Self::Span,
      "h1" => Self::H1,
      "h2" => Self::H2,
      "h3" => Self::H3,
      "h4" => Self::H4,
      "h5" => Self::H5,
      "h6" => Self::H6,
      "p" => Self::P,
      "img" => Self::Img,
      "progress" => Self::Progress,
      "button" => Self::Button,
      "input" => Self::Input,
      "textarea" => Self::Textarea,
      "select" => Self::Select,
      "option" => Self::Option,
      "" => return None,
      other => Self::Custom(other.to_string()),
    })
  }

  /// Inline vs block layout. Drives egui horizontal/vertical
  /// container selection on the native renderer.
  pub fn is_inline(&self) -> bool {
    matches!(self, Self::Span)
  }

  /// Text tags that expect inline PCDATA children and imply a
  /// specific font/weight on native. The web renderer renders them
  /// as-is; native renderers use this to pick a font size.
  pub fn is_text_tag(&self) -> bool {
    matches!(
      self,
      Self::H1
        | Self::H2
        | Self::H3
        | Self::H4
        | Self::H5
        | Self::H6
        | Self::P
        | Self::Span
    )
  }

  /// Numeric tag code for binary layout (R1.2 encoder). Codes
  /// follow the enum declaration order so headings stay grouped.
  pub fn as_u32(&self) -> u32 {
    match self {
      Self::Div => 0,
      Self::Section => 1,
      Self::Main => 2,
      Self::Article => 3,
      Self::Aside => 4,
      Self::Header => 5,
      Self::Footer => 6,
      Self::Nav => 7,
      Self::Form => 8,
      Self::Ul => 9,
      Self::Ol => 10,
      Self::Li => 11,
      Self::Span => 12,
      Self::H1 => 13,
      Self::H2 => 14,
      Self::H3 => 15,
      Self::H4 => 16,
      Self::H5 => 17,
      Self::H6 => 18,
      Self::P => 19,
      Self::Img => 20,
      Self::Button => 21,
      Self::Input => 22,
      Self::Textarea => 23,
      Self::Select => 24,
      Self::Option => 25,
      Self::Custom(_) => 26,
      // Appended after Custom: the codes are a wire format —
      // existing encodings must keep their numbers.
      Self::Progress => 27,
    }
  }

  /// Inverse of `as_u32`. `Custom(_)` decoding requires a separate
  /// string fetch from the binary string table.
  pub fn from_u32(code: u32) -> Option<Self> {
    Some(match code {
      0 => Self::Div,
      1 => Self::Section,
      2 => Self::Main,
      3 => Self::Article,
      4 => Self::Aside,
      5 => Self::Header,
      6 => Self::Footer,
      7 => Self::Nav,
      8 => Self::Form,
      9 => Self::Ul,
      10 => Self::Ol,
      11 => Self::Li,
      12 => Self::Span,
      13 => Self::H1,
      14 => Self::H2,
      15 => Self::H3,
      16 => Self::H4,
      17 => Self::H5,
      18 => Self::H6,
      19 => Self::P,
      20 => Self::Img,
      21 => Self::Button,
      22 => Self::Input,
      23 => Self::Textarea,
      24 => Self::Select,
      25 => Self::Option,
      27 => Self::Progress,
      _ => return None,
    })
  }
}

/// Tier-2 conditional branch payload, postcard-encoded into the
/// AOT context's `ConditionalBindingAbi`: both compiled branch
/// blobs plus their reactive text interps as
/// `(branch_relative_idx, state_slot, is_str)` triples the runtime
/// substitutes at splice time.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct ConditionalPayload {
  pub on_true: Vec<UiCommand>,
  pub true_text: Vec<(u32, u32, bool)>,
  pub on_false: Vec<UiCommand>,
  pub false_text: Vec<(u32, u32, bool)>,
}

/// Event types that can occur in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum EventKind {
  Click,
  Hover,
  Change,
  Input,
  Focus,
  Blur,
  /// Fired when the user presses Enter inside a text input.
  /// Payload carries the input's current value (same shape
  /// as `Input`/`Change`). Native binding: egui's
  /// `lost_focus() && Enter`. Web binding: `keydown` with
  /// `key === "Enter"`.
  Submit,
  /// Frame clock: fired by the platform at frame cadence while
  /// the template declares an `@tick` handler. Payload is the
  /// elapsed time since the previous tick in MILLISECONDS as a
  /// decimal string — handlers integrate `dt`, so a
  /// fixed-interval timer is an accumulating handler. Enters
  /// the same queue as user events: competing user/tick
  /// interactions serialize by construction.
  Tick,
}

impl EventKind {
  /// Parse an event name (the bit after `@` in markup, or
  /// the IPC frame prefix from the web bridge) into an
  /// `EventKind`. Single source of truth for the
  /// name → variant mapping; callers that previously open-
  /// coded the same `match` (the executor at the
  /// `Token::At` arm, the web runtime's IPC parser) drive
  /// off this helper instead.
  pub fn from_name(name: &str) -> Option<Self> {
    Some(match name {
      "click" => Self::Click,
      "hover" => Self::Hover,
      "change" => Self::Change,
      "input" => Self::Input,
      "focus" => Self::Focus,
      "blur" => Self::Blur,
      "submit" => Self::Submit,
      "tick" => Self::Tick,
      _ => return None,
    })
  }

  /// True when the event carries a string `value` payload —
  /// `@input`, `@change`, and `@submit` ship the input
  /// element's current text. Other kinds (`@click`,
  /// `@focus`, …) deliver an empty payload.
  pub fn has_value_payload(self) -> bool {
    matches!(self, Self::Input | Self::Change | Self::Submit | Self::Tick)
  }
}

/// How a reactive state slot's raw `i64` cell is interpreted for
/// display. The compiler stamps this onto every text / attribute
/// binding record (`TextBinding` / `AttrBindingAbi`) so the runtime
/// formats the cell correctly: an integer prints its decimal, a
/// string reads the parallel string store, and a `float` reads the
/// cell's `i64` back as the bit pattern of an `f64`.
///
/// The discriminants are the wire encoding — a `u32` in the binding
/// ABI. They are append-only: `Int` / `Str` predate `Float`, so a
/// value's number must never change or a stale compiled binary would
/// misread the tag against a newer runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotKind {
  /// Integer / bool / char cell — the `i64` prints as its decimal.
  Int = 0,
  /// String cell — the display text lives in the parallel string
  /// store, not this cell.
  Str = 1,
  /// `f64` cell — the `i64` is the float's bit pattern, decoded with
  /// `f64::from_bits` before formatting.
  Float = 2,
}

impl SlotKind {
  /// Decode a wire tag back to a [`SlotKind`]. Any unknown value
  /// falls back to [`SlotKind::Int`] — a stale binary reads soft
  /// rather than panicking.
  pub fn from_u32(tag: u32) -> Self {
    match tag {
      1 => Self::Str,
      2 => Self::Float,
      _ => Self::Int,
    }
  }
}

/// Typed property value for template attributes.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub enum PropValue {
  /// String value: src="logo.png", placeholder="Enter name"
  Str(String),
  /// Numeric value: width="128", height="64"
  Num(u32),
  /// Boolean value: disabled, checked, readonly
  Bool(bool),
}

impl PropValue {
  /// Parse a string into the narrowest matching PropValue. Numbers
  /// beat bools beat strings. Used by attribute construction and
  /// `UiCommand::set_attr` (R3).
  pub fn parse(raw: &str) -> Self {
    if let Ok(n) = raw.parse::<u32>() {
      return Self::Num(n);
    }

    match raw {
      "true" => Self::Bool(true),
      "false" => Self::Bool(false),
      _ => Self::Str(raw.to_string()),
    }
  }

  /// Render as a display string. Mirrors the implicit conversion
  /// that happens when attributes reach the renderer.
  pub fn to_display(&self) -> String {
    match self {
      Self::Str(s) => s.clone(),
      Self::Num(n) => n.to_string(),
      Self::Bool(b) => b.to_string(),
    }
  }
}

/// Typed template attribute — compile-time representation
/// of what appears between `<tag` and `>`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub enum Attr {
  /// Static property: src="logo.png", width="128"
  Prop { name: String, value: PropValue },
  /// Event binding: @click={handler}
  Event {
    name: String,
    event_kind: EventKind,
    handler: String,
  },
  /// Inline style: style:color="red" (post-MVP)
  Style { name: String, value: String },
  /// Reactive binding: attribute reads a mutable variable. Eagerly
  /// stringified to `initial` at compile time AND tracked so the
  /// runtime can re-patch the target command when `var` changes.
  ///
  /// `var` is a raw `u32` (interner symbol id) so `zo-ui-protocol`
  /// stays independent of `zo-interner`. Callers convert
  /// `Symbol::0` ↔ `u32` at the boundary.
  Dynamic {
    name: String,
    var: u32,
    initial: PropValue,
  },
}

impl Attr {
  /// Create a string property.
  pub fn str_prop(name: &str, value: &str) -> Self {
    Self::Prop {
      name: name.to_string(),
      value: PropValue::Str(value.to_string()),
    }
  }

  /// Create a numeric property from a string, falling back
  /// to string if parsing fails.
  pub fn parse_prop(name: &str, raw: &str) -> Self {
    Self::Prop {
      name: name.to_string(),
      value: PropValue::parse(raw),
    }
  }

  /// Get the string value of a Prop or Dynamic, or None.
  pub fn as_str(&self) -> Option<&str> {
    match self {
      Self::Prop {
        value: PropValue::Str(s),
        ..
      }
      | Self::Dynamic {
        initial: PropValue::Str(s),
        ..
      } => Some(s),
      _ => None,
    }
  }

  /// Get the numeric value of a Prop or Dynamic, or None.
  pub fn as_num(&self) -> Option<u32> {
    match self {
      Self::Prop {
        value: PropValue::Num(n),
        ..
      }
      | Self::Dynamic {
        initial: PropValue::Num(n),
        ..
      } => Some(*n),
      _ => None,
    }
  }

  /// Get the attribute name.
  pub fn name(&self) -> &str {
    match self {
      Self::Prop { name, .. } => name,
      Self::Event { name, .. } => name,
      Self::Style { name, .. } => name,
      Self::Dynamic { name, .. } => name,
    }
  }
}

#[cfg(test)]
mod set_attr_tests {
  use super::*;

  fn img_with(attrs: Vec<Attr>) -> UiCommand {
    UiCommand::Element {
      tag: ElementTag::Img,
      attrs,
      self_closing: true,
    }
  }

  #[test]
  fn set_attr_updates_prop_value() {
    let mut cmd = img_with(vec![Attr::str_prop("src", "/a.png")]);

    cmd.set_attr("src", "/b.png");

    if let UiCommand::Element { attrs, .. } = cmd {
      assert_eq!(
        attrs[0].as_str(),
        Some("/b.png"),
        "src should be updated in place"
      );
    } else {
      panic!("expected Element");
    }
  }

  #[test]
  fn set_attr_updates_dynamic_initial_value() {
    let mut cmd = img_with(vec![Attr::Dynamic {
      name: "src".into(),
      var: 7,
      initial: PropValue::Str("/a.png".into()),
    }]);

    cmd.set_attr("src", "/b.png");

    if let UiCommand::Element { attrs, .. } = cmd
      && let Attr::Dynamic { initial, .. } = &attrs[0]
    {
      assert_eq!(
        initial.to_display(),
        "/b.png",
        "dynamic initial should be updated"
      );
    } else {
      panic!("expected Element with Dynamic attr");
    }
  }

  #[test]
  fn set_attr_parses_numeric_value() {
    let mut cmd = img_with(vec![Attr::parse_prop("width", "10")]);

    cmd.set_attr("width", "128");

    if let UiCommand::Element { attrs, .. } = cmd {
      assert_eq!(attrs[0].as_num(), Some(128));
    } else {
      panic!("expected Element");
    }
  }

  #[test]
  fn set_attr_unknown_attr_is_noop() {
    let original = img_with(vec![Attr::str_prop("src", "/a.png")]);
    let mut cmd = original.clone();

    cmd.set_attr("bogus", "value");

    assert_eq!(cmd, original, "unknown attr should be a no-op");
  }

  #[test]
  fn set_attr_on_non_element_is_noop() {
    let mut cmd = UiCommand::Text("hello".to_string());

    cmd.set_attr("anything", "value");

    assert_eq!(
      cmd,
      UiCommand::Text("hello".to_string()),
      "non-element commands should be unaffected by set_attr"
    );
  }

  #[test]
  fn event_kind_from_name_round_trip() {
    assert_eq!(EventKind::from_name("click"), Some(EventKind::Click));
    assert_eq!(EventKind::from_name("hover"), Some(EventKind::Hover));
    assert_eq!(EventKind::from_name("change"), Some(EventKind::Change));
    assert_eq!(EventKind::from_name("input"), Some(EventKind::Input));
    assert_eq!(EventKind::from_name("focus"), Some(EventKind::Focus));
    assert_eq!(EventKind::from_name("blur"), Some(EventKind::Blur));
    assert_eq!(EventKind::from_name("submit"), Some(EventKind::Submit));
    assert_eq!(EventKind::from_name("nope"), None);
  }

  #[test]
  fn event_kind_payload_classification() {
    // Payload-bearing kinds carry the input's text.
    assert!(EventKind::Input.has_value_payload());
    assert!(EventKind::Change.has_value_payload());
    assert!(EventKind::Submit.has_value_payload());
    // Pointer/focus kinds carry an empty payload.
    assert!(!EventKind::Click.has_value_payload());
    assert!(!EventKind::Hover.has_value_payload());
    assert!(!EventKind::Focus.has_value_payload());
    assert!(!EventKind::Blur.has_value_payload());
  }
}
