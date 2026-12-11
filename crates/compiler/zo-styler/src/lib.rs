/// Shorthand-to-CSS property mapping table.
///
/// Tailwind-inspired short names that expand to full CSS
/// properties. Stored as a static lookup — no allocation.
const PROPERTIES: &[(&str, &str)] = &[
  // dimensions.
  ("w", "width"),
  ("h", "height"),
  ("mw", "max-width"),
  ("mh", "max-height"),
  ("mnw", "min-width"),
  ("mnh", "min-height"),
  // spacing.
  ("m", "margin"),
  ("mt", "margin-top"),
  ("mr", "margin-right"),
  ("mb", "margin-bottom"),
  ("ml", "margin-left"),
  ("mx", "margin-inline"),
  ("my", "margin-block"),
  ("p", "padding"),
  ("pt", "padding-top"),
  ("pr", "padding-right"),
  ("pb", "padding-bottom"),
  ("pl", "padding-left"),
  ("px", "padding-inline"),
  ("py", "padding-block"),
  // typography.
  ("fs", "font-size"),
  ("fw", "font-weight"),
  ("ff", "font-family"),
  ("lh", "line-height"),
  ("ls", "letter-spacing"),
  ("ta", "text-align"),
  ("td", "text-decoration"),
  ("tt", "text-transform"),
  // display and layout.
  ("d", "display"),
  ("pos", "position"),
  ("t", "top"),
  ("r", "right"),
  ("b", "bottom"),
  ("l", "left"),
  ("z", "z-index"),
  ("ov", "overflow"),
  ("fl", "flex"),
  ("fd", "flex-direction"),
  ("fwr", "flex-wrap"),
  ("ai", "align-items"),
  ("jc", "justify-content"),
  ("g", "gap"),
  // visual.
  ("bg", "background"),
  ("c", "color"),
  ("op", "opacity"),
  ("br", "border-radius"),
  ("bw", "border-width"),
  ("bc", "border-color"),
  ("bd", "border"),
  ("bs", "box-shadow"),
  ("cur", "cursor"),
  ("tr", "transition"),
];

/// Resolves a shorthand property name to its full CSS name.
///
/// If the name is found in the dictionary, the full CSS name is
/// returned. Otherwise the input is returned verbatim — this
/// handles full CSS names and custom properties (`--foo`).
#[inline]
pub fn resolve(name: &str) -> &str {
  for &(short, full) in PROPERTIES {
    if short == name {
      return full;
    }
  }

  name
}

// --- Style rule types ---

/// A single CSS property declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleProp {
  /// Property name (short or full, pre-resolution).
  pub name: String,
  /// Raw CSS value string.
  pub value: String,
}

/// A CSS rule: selector + declarations.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleRule {
  /// Selector string: `"p"`, `".btn"`, `"html body"`.
  pub selector: String,
  /// Property declarations.
  pub props: Vec<StyleProp>,
}

/// A complete stylesheet block.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleSheet {
  pub rules: Vec<StyleRule>,
  pub scope_hash: Option<String>,
}

/// Generates a scope hash from a source byte slice.
///
/// Uses FNV-1a for speed (the hash only needs to be unique
/// within a single compilation unit, not cryptographic).
///
/// All 32 bits go into the class name. Cut to 16, two style
/// blocks of one program share a class once there are a few
/// hundred of them, and each then styles the other's elements.
pub fn scope_hash(source: &[u8]) -> String {
  let mut h: u32 = 0x811c_9dc5;

  for &b in source {
    h ^= b as u32;
    h = h.wrapping_mul(0x0100_0193);
  }

  format!("_zo_{h:x}")
}

/// Compiles a [`StyleSheet`] into a CSS string.
///
/// Resolves shorthand property names, applies the optional
/// scope hash to selectors.
pub fn compile(sheet: &StyleSheet) -> String {
  let mut css = String::new();

  for rule in &sheet.rules {
    emit_rule(&mut css, rule, sheet.scope_hash.as_deref());
  }

  css
}

/// The pieces of `selector` between the bytes `is_separator`
/// accepts. A byte inside `( … )` or `[ … ]` separates nothing:
/// the comma of `:is(a, b)` and the space of `[title="a b"]` are
/// part of one compound.
fn split_outside_groups(
  selector: &str,
  is_separator: impl Fn(u8) -> bool,
) -> Vec<&str> {
  let mut pieces = Vec::new();
  let mut depth = 0u32;
  let mut start = 0;

  for (at, byte) in selector.bytes().enumerate() {
    match byte {
      b'(' | b'[' => depth += 1,
      b')' | b']' => depth = depth.saturating_sub(1),
      _ if depth == 0 && is_separator(byte) => {
        pieces.push(&selector[start..at]);
        start = at + 1;
      }
      _ => {}
    }
  }

  pieces.push(&selector[start..]);
  pieces
}

/// Where the scope class goes in one selector with no top-level
/// comma: in its last compound, before the first pseudo-class or
/// pseudo-element of that compound, or at its end.
fn scope_position(selector: &str) -> usize {
  let is_combinator =
    |byte: u8| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'+' | b'~');

  // The selector is trimmed, so its last piece is a compound.
  let last = split_outside_groups(selector, is_combinator)
    .last()
    .map_or("", |compound| *compound);

  let start = selector.len() - last.len();

  let pseudo = split_outside_groups(last, |byte| byte == b':')
    .first()
    .map_or(last.len(), |before| before.len());

  start + pseudo
}

fn emit_rule(css: &mut String, rule: &StyleRule, scope_hash: Option<&str>) {
  match scope_hash {
    Some(hash) => {
      // Scope each comma part independently. The hash goes on
      // the LAST compound of a part, the one that names the
      // element the rule styles, and BEFORE any pseudo-class so
      // the compound stays canonical:
      // `.btn:hover` → `.btn._zo_x:hover`,
      // `a:hover span` → `a:hover span._zo_x`,
      // `p, .btn` → `p._zo_x, .btn._zo_x`.
      let mut first = true;

      for part in split_outside_groups(&rule.selector, |byte| byte == b',') {
        if !first {
          css.push_str(", ");
        }

        first = false;

        let part = part.trim();
        let at = scope_position(part);

        css.push_str(&part[..at]);
        css.push('.');
        css.push_str(hash);
        css.push_str(&part[at..]);
      }
    }
    None => css.push_str(&rule.selector),
  }

  css.push_str(" {\n");

  for prop in &rule.props {
    let full_name = resolve(&prop.name);

    css.push_str("  ");
    css.push_str(full_name);
    css.push_str(": ");
    css.push_str(&prop.value);
    css.push_str(";\n");
  }

  css.push_str("}\n");
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn scope_hash_lands_before_pseudo_class() {
    let sheet = StyleSheet {
      rules: vec![StyleRule {
        selector: ".btn:hover".into(),
        props: vec![StyleProp {
          name: "bg".into(),
          value: "red".into(),
        }],
      }],
      scope_hash: Some("_zo_x".into()),
    };

    let css = compile(&sheet);

    assert!(css.starts_with(".btn._zo_x:hover {"), "got: {css}");
  }

  /// The class goes on the element the rule styles: the last
  /// compound, whatever comes before it.
  #[test]
  fn scope_hash_lands_on_the_last_compound() {
    let scoped = |selector: &str| {
      let sheet = StyleSheet {
        rules: vec![StyleRule {
          selector: selector.into(),
          props: Vec::new(),
        }],
        scope_hash: Some("_zo_x".into()),
      };

      let css = compile(&sheet);

      css[..css.find(" {").unwrap()].to_owned()
    };

    assert_eq!(scoped("a:hover span"), "a:hover span._zo_x");
    assert_eq!(scoped(".card > p"), ".card > p._zo_x");
    assert_eq!(scoped("li::before"), "li._zo_x::before");
    assert_eq!(scoped("ul li:first-child"), "ul li._zo_x:first-child");
    assert_eq!(scoped(":is(a, b) i"), ":is(a, b) i._zo_x");
    assert_eq!(scoped("[title=\"a b\"]"), "[title=\"a b\"]._zo_x");
  }

  /// The class name carries the whole hash.
  #[test]
  fn scope_hash_keeps_all_32_bits() {
    // FNV-1a of the empty input is its offset basis.
    assert_eq!(scope_hash(b""), "_zo_811c9dc5");
  }

  #[test]
  fn scope_hash_applies_to_every_comma_part() {
    let sheet = StyleSheet {
      rules: vec![StyleRule {
        selector: "p, .btn".into(),
        props: vec![StyleProp {
          name: "c".into(),
          value: "cyan".into(),
        }],
      }],
      scope_hash: Some("_zo_y".into()),
    };

    let css = compile(&sheet);

    assert!(css.starts_with("p._zo_y, .btn._zo_y {"), "got: {css}");
  }

  #[test]
  fn resolve_known_shorthands() {
    assert_eq!(resolve("w"), "width");
    assert_eq!(resolve("h"), "height");
    assert_eq!(resolve("m"), "margin");
    assert_eq!(resolve("p"), "padding");
    assert_eq!(resolve("fs"), "font-size");
    assert_eq!(resolve("fw"), "font-weight");
    assert_eq!(resolve("ta"), "text-align");
    assert_eq!(resolve("d"), "display");
    assert_eq!(resolve("bg"), "background");
    assert_eq!(resolve("c"), "color");
    assert_eq!(resolve("br"), "border-radius");
    assert_eq!(resolve("jc"), "justify-content");
    assert_eq!(resolve("ai"), "align-items");
    assert_eq!(resolve("g"), "gap");
    assert_eq!(resolve("cur"), "cursor");
    assert_eq!(resolve("tr"), "transition");
  }

  #[test]
  fn resolve_full_css_names_passthrough() {
    assert_eq!(resolve("color"), "color");
    assert_eq!(resolve("width"), "width");
    assert_eq!(resolve("font-size"), "font-size");
    assert_eq!(resolve("justify-content"), "justify-content");
  }

  #[test]
  fn resolve_custom_properties_passthrough() {
    assert_eq!(resolve("--primary"), "--primary");
    assert_eq!(resolve("--spacing-lg"), "--spacing-lg");
  }

  #[test]
  fn resolve_unknown_passthrough() {
    assert_eq!(resolve("foo"), "foo");
    assert_eq!(resolve(""), "");
  }

  #[test]
  fn compile_simple_rule() {
    let sheet = StyleSheet {
      rules: vec![StyleRule {
        selector: "p".into(),
        props: vec![
          StyleProp {
            name: "color".into(),
            value: "cyan".into(),
          },
          StyleProp {
            name: "fw".into(),
            value: "800".into(),
          },
        ],
      }],
      scope_hash: None,
    };

    let css = compile(&sheet);

    assert_eq!(css, "p {\n  color: cyan;\n  font-weight: 800;\n}\n");
  }

  #[test]
  fn compile_with_scope_hash() {
    let sheet = StyleSheet {
      rules: vec![StyleRule {
        selector: ".title".into(),
        props: vec![StyleProp {
          name: "ta".into(),
          value: "center".into(),
        }],
      }],
      scope_hash: Some("_zo_a3f2".into()),
    };

    let css = compile(&sheet);

    assert_eq!(css, ".title._zo_a3f2 {\n  text-align: center;\n}\n");
  }

  #[test]
  fn compile_multiple_rules() {
    let sheet = StyleSheet {
      rules: vec![
        StyleRule {
          selector: ".title".into(),
          props: vec![StyleProp {
            name: "c".into(),
            value: "cyan".into(),
          }],
        },
        StyleRule {
          selector: ".subtitle".into(),
          props: vec![StyleProp {
            name: "fs".into(),
            value: "14px".into(),
          }],
        },
      ],
      scope_hash: None,
    };

    let css = compile(&sheet);

    assert_eq!(
      css,
      ".title {\n  color: cyan;\n}\n\
       .subtitle {\n  font-size: 14px;\n}\n"
    );
  }

  #[test]
  fn scope_hash_deterministic() {
    let h1 = scope_hash(b"p { color: cyan; }");
    let h2 = scope_hash(b"p { color: cyan; }");

    assert_eq!(h1, h2);
    assert!(h1.starts_with("_zo_"));
  }

  #[test]
  fn scope_hash_different_inputs() {
    let h1 = scope_hash(b"p { color: cyan; }");
    let h2 = scope_hash(b".btn { bg: red; }");

    assert_ne!(h1, h2);
  }
}
