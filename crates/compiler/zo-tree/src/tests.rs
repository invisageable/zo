//! `Tree::nodes_in` — the ranged `(index, node)` iterator the
//! executor's token scans run on. Pins the two edge cases the
//! index form handled implicitly: an inverted range is empty,
//! and a range past the tail stops at the last node.

use crate::Tree;

use zo_span::Span;
use zo_token::Token;

/// Five nodes with distinct tokens so every yielded pair can
/// be checked against its slot.
fn five_node_tree() -> (Tree, [Token; 5]) {
  let tokens = [
    Token::Fun,
    Token::Ident,
    Token::LBrace,
    Token::Return,
    Token::RBrace,
  ];
  let mut tree = Tree::new();

  for token in tokens {
    tree.push_node(token, Span::ZERO);
  }

  (tree, tokens)
}

#[test]
fn nodes_in_yields_index_and_node_for_each_slot_in_range() {
  let (tree, tokens) = five_node_tree();

  let seen: Vec<(usize, Token)> =
    tree.nodes_in(1..4).map(|(i, n)| (i, n.token)).collect();

  assert_eq!(seen, vec![(1, tokens[1]), (2, tokens[2]), (3, tokens[3])]);
}

#[test]
fn nodes_in_inverted_range_is_empty() {
  let (tree, _) = five_node_tree();
  let last = tree.nodes.len() - 1;
  let mid = tree.nodes.len() / 2;

  assert_eq!(tree.nodes_in(last..1).count(), 0);
  assert_eq!(tree.nodes_in(mid..mid).count(), 0);
}

#[test]
fn nodes_in_stops_at_the_last_node() {
  let (tree, tokens) = five_node_tree();

  let seen: Vec<(usize, Token)> =
    tree.nodes_in(3..10).map(|(i, n)| (i, n.token)).collect();

  assert_eq!(seen, vec![(3, tokens[3]), (4, tokens[4])]);
}
