use crate::tests::common::assert_nodes_stream;
use zo_token::Token::*;
use zo_tree::NodeValue;

#[test]
fn test_unary_negation() {
  assert_nodes_stream(
    r#"
      fun main() {
        x = -42;
        y = -x;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // x = -42 (postfix: 42, -)
      (Ident, Some(NodeValue::TextRange(28, 1))), // "x"
      (Eq, None),
      (Int, Some(NodeValue::Literal(0))), // 42
      (UnaryMinus, None),                 // unary minus
      (Semicolon, None),
      // y = -x (postfix: x, -)
      (Ident, Some(NodeValue::TextRange(45, 1))), // "y"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(50, 1))), // "x"
      (UnaryMinus, None),                         // unary minus
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_not() {
  assert_nodes_stream(
    r#"
      fun main() {
        a = !true;
        b = !flag;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // a = !true (postfix: true, !)
      (Ident, Some(NodeValue::TextRange(28, 1))), // "a"
      (Eq, None),
      (True, None),
      (Bang, None), // unary not
      (Semicolon, None),
      // b = !flag (postfix: flag, !)
      (Ident, Some(NodeValue::TextRange(47, 1))), // "b"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(52, 4))), // "flag"
      (Bang, None),                               // unary not
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_in_expression() {
  assert_nodes_stream(
    r#"
      fun main() {
        result = x + -y;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // result = x + -y (postfix: x, y, -, +)
      (Ident, Some(NodeValue::TextRange(28, 6))), // "result"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(37, 1))), // "x"
      (Ident, Some(NodeValue::TextRange(42, 1))), // "y"
      (UnaryMinus, None),                         // unary minus
      (Plus, None),                               // binary plus
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_not_binds_looser_than_dot_call() {
  assert_nodes_stream(
    r#"
      fun main() {
        a = !x.foo();
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))),
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      (Ident, Some(NodeValue::TextRange(28, 1))),
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(33, 1))),
      (Ident, Some(NodeValue::TextRange(35, 3))),
      (Dot, None),
      (LParen, None),
      (RParen, None),
      (Bang, None),
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_not_binds_looser_than_index_field() {
  assert_nodes_stream(
    r#"
      fun main() {
        c = !a[0].done;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))),
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      (Ident, Some(NodeValue::TextRange(28, 1))),
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(33, 1))),
      (LBracket, None),
      (Int, Some(NodeValue::Literal(0))),
      (RBracket, None),
      (Ident, Some(NodeValue::TextRange(38, 4))),
      (Dot, None),
      (Bang, None),
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_not_binds_looser_than_call_field() {
  assert_nodes_stream(
    r#"
      fun main() {
        c = !f(0).done;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))),
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      (Ident, Some(NodeValue::TextRange(28, 1))),
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(33, 1))),
      (LParen, None),
      (Int, Some(NodeValue::Literal(0))),
      (RParen, None),
      (Ident, Some(NodeValue::TextRange(38, 4))),
      (Dot, None),
      (Bang, None),
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_reference() {
  assert_nodes_stream(
    r#"
      fun main() {
        ptr = &value;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // ptr = &value (postfix: value, &)
      (Ident, Some(NodeValue::TextRange(28, 3))), // "ptr"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(35, 5))), // "value"
      (Amp, None),                                // unary reference
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_dereference() {
  assert_nodes_stream(
    r#"
      fun main() {
        value = *ptr;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // value = *ptr (postfix: ptr, *)
      (Ident, Some(NodeValue::TextRange(28, 5))), // "value"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(37, 3))), // "ptr"
      (Star, None),                               // unary dereference
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_in_parens() {
  assert_nodes_stream(
    r#"
      fun main() {
        x = (-5);
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // x = (-5) (postfix: 5, -)
      (Ident, Some(NodeValue::TextRange(28, 1))), // "x"
      (Eq, None),
      (LParen, None),
      (Int, Some(NodeValue::Literal(0))), // 5
      (UnaryMinus, None),                 // unary minus
      (RParen, None),
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_multiple_unary() {
  assert_nodes_stream(
    r#"
      fun main() {
        x = !!flag;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // x = !!flag (postfix: flag, !, !)
      (Ident, Some(NodeValue::TextRange(28, 1))), // "x"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(34, 4))), // "flag"
      (Bang, None),                               // inner not
      (Bang, None),                               // outer not
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_not_on_function_call() {
  assert_nodes_stream(
    r#"
      fun main() {
        x = !f(0);
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      // x = !f(0) — ! comes AFTER the complete call.
      (Ident, Some(NodeValue::TextRange(28, 1))), // "x"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(33, 1))), // "f"
      (LParen, None),
      (Int, Some(NodeValue::Literal(0))), // 0
      (RParen, None),
      (Bang, None), // unary not after call result
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

#[test]
fn test_unary_not_on_field_access() {
  // `!f.on` must parse postorder as `f, on, Dot, Bang` —
  // the `Bang` lands AFTER the `Dot` so the executor's
  // `is_dot_member` check at the field ident sees the Dot
  // and skips its undefined-variable lookup. Earlier the
  // operand drain ran when the next token wasn't `Dot`,
  // not noticing the `Dot` already pending in the operator
  // stack — emitting `f, on, Bang, Dot` and breaking
  // `!self.field` / `!recv.field` everywhere.
  assert_nodes_stream(
    r#"
      fun main() {
        b = !f.on;
      }
    "#,
    &[
      (Fun, None),
      (Ident, Some(NodeValue::TextRange(11, 4))), // "main"
      (LParen, None),
      (RParen, None),
      (LBrace, None),
      (Ident, Some(NodeValue::TextRange(28, 1))), // "b"
      (Eq, None),
      (Ident, Some(NodeValue::TextRange(33, 1))), // "f"
      (Ident, Some(NodeValue::TextRange(35, 2))), // "on"
      (Dot, None),
      (Bang, None),
      (Semicolon, None),
      (RBrace, None),
    ],
  );
}

/// The node stream of `fun main() { <statement> }`, with every
/// identifier written as the same placeholder: the helper
/// compares the kind of a value, not its text.
fn assert_statement_stream(statement: &str, expected: &[zo_token::Token]) {
  let name = Some(NodeValue::TextRange(0, 0));
  let mut nodes = vec![
    (Fun, None),
    (Ident, name),
    (LParen, None),
    (RParen, None),
    (LBrace, None),
  ];

  nodes.extend(expected.iter().map(|token| match token {
    Ident => (Ident, name),
    token => (*token, None),
  }));
  nodes.push((RBrace, None));

  assert_nodes_stream(&format!("fun main() {{ {statement} }}"), &nodes);
}

#[test]
fn minus_after_a_call_in_a_sum_is_a_subtraction() {
  assert_statement_stream(
    "r = a + f(x) - n;",
    &[
      Ident, Eq, Ident, Ident, LParen, Ident, RParen, Plus, Ident, Minus,
      Semicolon,
    ],
  );
}

#[test]
fn minus_after_an_index_in_a_sum_is_a_subtraction() {
  assert_statement_stream(
    "r = a + v[i] - n;",
    &[
      Ident, Eq, Ident, Ident, LBracket, Ident, RBracket, Plus, Ident, Minus,
      Semicolon,
    ],
  );
}

#[test]
fn minus_after_an_operator_that_follows_a_call_is_a_negation() {
  assert_statement_stream(
    "r = f(x) + -n;",
    &[
      Ident, Eq, Ident, LParen, Ident, RParen, Ident, UnaryMinus, Plus,
      Semicolon,
    ],
  );
}

#[test]
fn minus_that_opens_the_arguments_of_a_called_result_is_a_negation() {
  assert_statement_stream(
    "r = f()(-n);",
    &[
      Ident, Eq, Ident, LParen, RParen, LParen, Ident, UnaryMinus, RParen,
      Semicolon,
    ],
  );
}

#[test]
fn minus_after_a_cast_is_a_subtraction() {
  assert_statement_stream(
    "r = x as int - n;",
    &[Ident, Eq, Ident, As, IntType, Ident, Minus, Semicolon],
  );
}

#[test]
fn minus_after_a_range_operator_is_a_negation() {
  assert_statement_stream(
    "r = a..-n;",
    &[Ident, Eq, Ident, Ident, UnaryMinus, DotDot, Semicolon],
  );
}

#[test]
fn array_literal_argument_keeps_the_sum_around_its_call() {
  assert_statement_stream(
    "r = a + f([b, c]) - n;",
    &[
      Ident, Eq, Ident, Ident, LParen, LBracket, Ident, Comma, Ident, RBracket,
      RParen, Plus, Ident, Minus, Semicolon,
    ],
  );
}

#[test]
fn minus_after_a_match_used_as_a_value_is_a_subtraction() {
  assert_statement_stream(
    "r = match k { a => b, c => d } - n;",
    &[
      Ident, Eq, Match, Ident, LBrace, Ident, FatArrow, Ident, Comma, Ident,
      FatArrow, Ident, RBrace, Ident, Minus, Semicolon,
    ],
  );
}

#[test]
fn a_match_in_a_sum_keeps_the_operand_before_it() {
  assert_statement_stream(
    "r = a + match k { b => c } - n;",
    &[
      Ident, Eq, Ident, Match, Ident, LBrace, Ident, FatArrow, Ident, RBrace,
      Plus, Ident, Minus, Semicolon,
    ],
  );
}

#[test]
fn minus_after_a_match_used_as_a_statement_is_a_negation() {
  assert_statement_stream(
    "match k { a => b } -n;",
    &[
      Match, Ident, LBrace, Ident, FatArrow, Ident, RBrace, Ident, UnaryMinus,
      Semicolon,
    ],
  );
}

#[test]
fn a_when_in_a_sum_keeps_the_operand_before_it() {
  assert_statement_stream(
    "r = a + when c ? b : d;",
    &[
      Ident, Eq, Ident, When, Ident, Question, Ident, Colon, Ident, Plus,
      Semicolon,
    ],
  );
}

#[test]
fn a_when_argument_in_a_sum_ends_at_the_closing_paren() {
  assert_statement_stream(
    "r = a + f(when c ? b : d) - n;",
    &[
      Ident, Eq, Ident, Ident, LParen, When, Ident, Question, Ident, Colon,
      Ident, RParen, Plus, Ident, Minus, Semicolon,
    ],
  );
}

#[test]
fn a_when_that_is_a_whole_initializer_keeps_its_semicolon() {
  assert_statement_stream(
    "r = when c ? b : d;",
    &[
      Ident, Eq, When, Ident, Question, Ident, Colon, Ident, Semicolon,
    ],
  );
}

#[test]
fn a_when_in_a_true_arm_ends_at_the_outer_colon() {
  let source = "fun main() { r = when c ? when d ? a : b : e; }";
  let mut interner = zo_interner::Interner::new();
  let tokenization =
    zo_tokenizer::Tokenizer::new(source, &mut interner).tokenize();
  let parsing = crate::Parser::new(&tokenization, source).parse();
  let nodes = &parsing.tree.nodes;
  let outer = nodes.iter().position(|node| node.token == When).unwrap();
  let inner = outer
    + 1
    + nodes[outer + 1..]
      .iter()
      .position(|node| node.token == When)
      .unwrap();
  let end_of =
    |at: usize| (nodes[at].child_start + nodes[at].child_count()) as usize;

  // The inner `when` stops before the second `:`, which is a
  // child of the outer one.
  assert_eq!(nodes[end_of(inner)].token, Colon);
  assert!(end_of(inner) < end_of(outer));
}

#[test]
fn an_inline_closure_argument_ends_at_the_comma() {
  let source = "fun main() { r = f(fn(x) => x, n); }";
  let mut interner = zo_interner::Interner::new();
  let tokenization =
    zo_tokenizer::Tokenizer::new(source, &mut interner).tokenize();
  let parsing = crate::Parser::new(&tokenization, source).parse();
  let nodes = &parsing.tree.nodes;
  let closure = nodes.iter().position(|node| node.token == Fn).unwrap();
  let end =
    (nodes[closure].child_start + nodes[closure].child_count()) as usize;

  assert_eq!(nodes[end].token, Comma);
}
