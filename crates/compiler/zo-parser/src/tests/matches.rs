use crate::Parser;

use zo_interner::Interner;
use zo_token::Token;
use zo_tokenizer::Tokenizer;

/// For every function body in `source`, the index of its `{`
/// and the index one past its last child.
fn body_ranges(source: &str) -> Vec<(usize, usize)> {
  let mut interner = Interner::new();
  let tokenization = Tokenizer::new(source, &mut interner).tokenize();
  let parsing = Parser::new(&tokenization, source).parse();
  let nodes = &parsing.tree.nodes;

  nodes
    .iter()
    .enumerate()
    .filter(|(_, node)| node.token == Token::Fun)
    .map(|(fun, _)| {
      let open = fun
        + nodes[fun..]
          .iter()
          .position(|node| node.token == Token::LBrace)
          .unwrap();
      let node = nodes[open];

      (open, (node.child_start + node.child_count()) as usize)
    })
    .collect()
}

/// Asserts each function body ends at its own `}` and that the
/// next token after it is that `}`.
fn assert_bodies_end_at_their_brace(source: &str, bodies: usize) {
  let mut interner = Interner::new();
  let tokenization = Tokenizer::new(source, &mut interner).tokenize();
  let parsing = Parser::new(&tokenization, source).parse();
  let nodes = &parsing.tree.nodes;
  let ranges = body_ranges(source);

  assert_eq!(ranges.len(), bodies);

  for (position, &(open, end)) in ranges.iter().enumerate() {
    assert_eq!(nodes[end].token, Token::RBrace, "body {position}");

    if let Some(&(next_open, _)) = ranges.get(position + 1) {
      assert!(end < next_open, "body {position} runs into the next");
    }

    assert!(open < end);
  }
}

#[test]
fn return_in_an_arm_ends_at_the_comma() {
  assert_bodies_end_at_their_brace(
    r#"
      fun first(x: int) -> int {
        match x {
          0 => return 1,
          _ => return 2,
        }
      }

      fun second(x: int) -> int {
        return x;
      }
    "#,
    2,
  );
}

#[test]
fn return_in_the_last_arm_ends_at_the_brace() {
  assert_bodies_end_at_their_brace(
    r#"
      fun first(x: int) -> int {
        match x {
          0 => return 1,
          _ => return 2
        }
      }

      fun second(x: int) -> int {
        return x;
      }
    "#,
    2,
  );
}

#[test]
fn value_arms_keep_their_body_range() {
  assert_bodies_end_at_their_brace(
    r#"
      fun first(x: int) {
        match x {
          0 => check(true),
          _ => check(false),
        }
      }

      fun second(x: int) -> int {
        return x;
      }
    "#,
    2,
  );
}

#[test]
fn return_of_a_ternary_in_an_arm_ends_at_the_comma() {
  assert_bodies_end_at_their_brace(
    r#"
      fun first(x: int) -> int {
        match x {
          0 => return when x > 0 ? 1 : 2,
          _ => return 3,
        }
      }

      fun second(x: int) -> int {
        return x;
      }
    "#,
    2,
  );
}

#[test]
fn ternary_arms_keep_their_body_range() {
  assert_bodies_end_at_their_brace(
    r#"
      fun first(x: int) -> int {
        imu y: int = match x {
          0 => when x > 0 ? 1 : 2,
          _ => 3,
        };

        return y;
      }

      fun second(x: int) -> int {
        return x;
      }
    "#,
    2,
  );
}

#[test]
fn return_of_a_ternary_in_the_last_arm_ends_at_the_brace() {
  assert_bodies_end_at_their_brace(
    r#"
      fun first(x: int) -> int {
        match x {
          0 => return 1,
          _ => return when x > 0 ? 1 : 2
        }
      }

      fun second(x: int) -> int {
        return x;
      }
    "#,
    2,
  );
}
