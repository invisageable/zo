//! ```sh
//! cargo test -p zo-liveness --lib
//! ```

use crate::insn::{compute_value_ids, visit_uses};

use zo_sir::Insn;
use zo_ty::TyId;
use zo_value::ValueId;

// ===== insn_uses =====

#[test]
fn array_store_uses_three_values() {
  let insn = Insn::ArrayStore {
    array: ValueId(0),
    index: ValueId(1),
    value: ValueId(2),
    ty_id: TyId(8),
    owner: None,
  };

  let mut uses = Vec::new();
  visit_uses(&insn, |v| uses.push(v));

  assert_eq!(uses.len(), 3);
  assert_eq!(uses[0], ValueId(0)); // array
  assert_eq!(uses[1], ValueId(1)); // index
  assert_eq!(uses[2], ValueId(2)); // value
}

#[test]
fn array_index_uses_two_values() {
  let insn = Insn::ArrayIndex {
    dst: ValueId(3),
    array: ValueId(0),
    index: ValueId(1),
    ty_id: TyId(8),
    owner: None,
  };

  let mut uses = Vec::new();
  visit_uses(&insn, |v| uses.push(v));

  assert_eq!(uses.len(), 2);
  assert_eq!(uses[0], ValueId(0));
  assert_eq!(uses[1], ValueId(1));
}

#[test]
fn field_store_uses_two_values() {
  let insn = Insn::FieldStore {
    base: ValueId(0),
    index: 1,
    value: ValueId(2),
    ty_id: TyId(8),
  };

  let mut uses = Vec::new();
  visit_uses(&insn, |v| uses.push(v));

  assert_eq!(uses.len(), 2);
  assert_eq!(uses[0], ValueId(0));
  assert_eq!(uses[1], ValueId(2));
}

// ===== compute_value_ids =====

#[test]
fn array_store_produces_no_value() {
  let insns = vec![Insn::ArrayStore {
    array: ValueId(0),
    index: ValueId(1),
    value: ValueId(2),
    ty_id: TyId(8),
    owner: None,
  }];

  let ids = compute_value_ids(&insns);

  assert_eq!(ids.len(), 1);
  assert!(ids[0].is_none());
}

// ===== Cast =====

#[test]
fn cast_uses_src_value() {
  let insn = Insn::Cast {
    dst: ValueId(1),
    src: ValueId(0),
    from_ty: TyId(8),
    to_ty: TyId(3),
  };

  let mut uses = Vec::new();
  visit_uses(&insn, |v| uses.push(v));

  assert_eq!(uses.len(), 1);
  assert_eq!(uses[0], ValueId(0));
}

#[test]
fn cast_produces_value() {
  let insns = vec![Insn::Cast {
    dst: ValueId(1),
    src: ValueId(0),
    from_ty: TyId(8),
    to_ty: TyId(3),
  }];

  let ids = compute_value_ids(&insns);

  assert_eq!(ids.len(), 1);
  assert_eq!(ids[0], Some(ValueId(1)));
}

#[test]
fn array_index_produces_value() {
  let insns = vec![Insn::ArrayIndex {
    dst: ValueId(5),
    array: ValueId(0),
    index: ValueId(1),
    ty_id: TyId(8),
    owner: None,
  }];

  let ids = compute_value_ids(&insns);

  assert_eq!(ids.len(), 1);
  assert_eq!(ids[0], Some(ValueId(5)));
}

// ===== analyze =====

/// The integer type the bodies below give every value.
const INT_TY: TyId = TyId(8);

/// A constant definition of value `dst`.
fn constant(dst: u32) -> Insn {
  Insn::ConstInt {
    dst: ValueId(dst),
    value: 1,
    ty_id: INT_TY,
  }
}

/// An addition defining `dst` from `lhs` and `rhs`.
fn add(dst: u32, lhs: u32, rhs: u32) -> Insn {
  Insn::BinOp {
    dst: ValueId(dst),
    op: zo_sir::BinOp::Add,
    lhs: ValueId(lhs),
    rhs: ValueId(rhs),
    ty_id: INT_TY,
  }
}

/// A loop that reads `count` values defined before it on every
/// turn, so all of them stay live across the back edge. `id`
/// maps a small value number to the `ValueId` the body uses.
fn loop_body(count: u32, id: impl Fn(u32) -> u32) -> Vec<Insn> {
  let mut insns = (0..count).map(|k| constant(id(k))).collect::<Vec<_>>();
  let mut next = count;

  insns.push(Insn::Label { id: 0 });
  insns.push(add(id(next), id(0), id(1)));
  insns.push(Insn::BranchIfNot {
    cond: ValueId(id(next)),
    target: 1,
  });

  for k in 2..count {
    next += 1;
    insns.push(add(id(next), id(next - 1), id(k)));
  }

  insns.push(Insn::Jump { target: 0 });
  insns.push(Insn::Label { id: 1 });
  insns.push(Insn::Return {
    value: Some(ValueId(id(0))),
    ty_id: INT_TY,
  });

  insns
}

/// Liveness by the textbook definition, one hash set per
/// instruction: the reference `analyze` must agree with.
fn reference_live_out(insns: &[Insn]) -> Vec<Vec<u32>> {
  let value_ids = compute_value_ids(insns);
  let n = insns.len();
  let label = |target: u32| {
    insns
      .iter()
      .position(|insn| matches!(insn, Insn::Label { id } if *id == target))
  };
  let mut live_in = vec![std::collections::BTreeSet::new(); n];
  let mut live_out = vec![std::collections::BTreeSet::new(); n];
  let mut changed = true;

  while changed {
    changed = false;

    for i in (0..n).rev() {
      let successors = match &insns[i] {
        Insn::Jump { target } => vec![label(*target)],
        Insn::BranchIfNot { target, .. } => vec![Some(i + 1), label(*target)],
        Insn::Return { .. } => vec![],
        _ => vec![Some(i + 1)],
      };
      let mut out = std::collections::BTreeSet::new();

      for successor in successors.into_iter().flatten() {
        if successor < n {
          out.extend(live_in[successor].iter().copied());
        }
      }

      let mut inn = out.clone();

      if let Some(def) = value_ids[i] {
        inn.remove(&def.0);
      }

      visit_uses(&insns[i], |used| {
        inn.insert(used.0);
      });

      if out != live_out[i] || inn != live_in[i] {
        live_out[i] = out;
        live_in[i] = inn;
        changed = true;
      }
    }
  }

  live_out
    .into_iter()
    .map(|set| set.into_iter().collect())
    .collect()
}

/// Checks `analyze` against the reference for every instruction
/// and every value the body names, plus one it does not.
fn assert_matches_reference(insns: &[Insn]) {
  let value_ids = compute_value_ids(insns);
  let expected = reference_live_out(insns);
  let liveness = crate::analyze(insns, 0, insns.len(), &value_ids, u32::MAX);
  let mut named = vec![u32::MAX - 1];

  for (i, insn) in insns.iter().enumerate() {
    named.extend(value_ids[i].map(|value| value.0));
    visit_uses(insn, |used| named.push(used.0));
  }

  for (i, live) in expected.iter().enumerate() {
    for &value in &named {
      assert_eq!(
        liveness.is_live_out_raw(i, value),
        live.contains(&value),
        "value {value} after instruction {i}",
      );
    }
  }
}

#[test]
fn loop_keeps_its_inputs_live_across_the_back_edge() {
  let insns = loop_body(4, |k| k);
  let value_ids = compute_value_ids(&insns);
  let liveness = crate::analyze(&insns, 0, insns.len(), &value_ids, 16);
  let jump = insns
    .iter()
    .position(|insn| matches!(insn, Insn::Jump { .. }))
    .unwrap();

  for value in 0..4 {
    assert!(liveness.is_live_out_raw(jump, value), "value {value}");
  }

  assert_matches_reference(&insns);
}

#[test]
fn more_than_one_word_of_values_matches_the_reference() {
  assert_matches_reference(&loop_body(150, |k| k));
}

#[test]
fn values_numbered_far_apart_match_the_reference() {
  assert_matches_reference(&loop_body(6, |k| k * 1_000_003));
  assert_matches_reference(&loop_body(150, |k| 7 + k * 40_009));
}

#[test]
fn a_body_inside_a_larger_stream_uses_local_indices() {
  let mut insns = vec![constant(900), constant(901)];
  let body = loop_body(5, |k| k + 10);
  let start = insns.len();

  insns.extend(body.iter().cloned());

  let end = insns.len();

  insns.push(constant(902));

  let value_ids = compute_value_ids(&insns);
  let liveness = crate::analyze(&insns, start, end, &value_ids, 1024);
  let expected = reference_live_out(&body);

  for (i, live) in expected.iter().enumerate() {
    for value in 10..25 {
      assert_eq!(
        liveness.is_live_out_raw(i, value),
        live.contains(&value),
        "value {value} after instruction {i}",
      );
    }
  }
}

#[test]
fn a_store_read_later_is_live_and_an_overwritten_one_is_not() {
  let name = zo_interner::Symbol::new(1);
  let store = |value: u32| Insn::Store {
    name,
    value: ValueId(value),
    ty_id: INT_TY,
  };
  let insns = vec![
    constant(0),
    store(0),
    store(0),
    Insn::Load {
      dst: ValueId(1),
      src: zo_sir::LoadSource::Local(name),
      ty_id: INT_TY,
    },
    Insn::Return {
      value: Some(ValueId(1)),
      ty_id: INT_TY,
    },
  ];
  let liveness = crate::analyze_variables(&insns, 0, insns.len());

  assert!(!liveness.is_var_live_out(1, name));
  assert!(liveness.is_var_live_out(2, name));
  assert!(!liveness.is_var_live_out(3, name));
}

#[test]
fn a_value_defined_in_both_arms_matches_the_reference() {
  let insns = vec![
    constant(0),
    constant(1),
    Insn::BranchIfNot {
      cond: ValueId(0),
      target: 0,
    },
    add(2, 0, 1),
    add(3, 2, 2),
    Insn::Jump { target: 1 },
    Insn::Label { id: 0 },
    add(4, 1, 1),
    add(3, 4, 0),
    Insn::Label { id: 1 },
    add(5, 3, 1),
    add(1, 5, 5),
    add(6, 1, 0),
    Insn::Return {
      value: Some(ValueId(6)),
      ty_id: INT_TY,
    },
    add(7, 6, 0),
  ];

  assert_matches_reference(&insns);
}

#[test]
fn a_value_redefined_inside_one_block_matches_the_reference() {
  let insns = vec![
    constant(0),
    constant(1),
    add(2, 0, 1),
    add(2, 2, 1),
    add(3, 2, 0),
    add(3, 3, 3),
    Insn::Return {
      value: Some(ValueId(3)),
      ty_id: INT_TY,
    },
  ];

  assert_matches_reference(&insns);
}

#[test]
fn an_empty_body_has_nothing_live() {
  let liveness = crate::analyze(&[], 0, 0, &[], 0);

  assert!(!liveness.is_live_out_raw(0, 0));
}
