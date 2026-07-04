use super::common::make_sir;
use crate::pair_div_rem;

use zo_interner::{Interner, Symbol};
use zo_sir::{BinOp, Insn, LoadSource, Sir};
use zo_ty::TyId;
use zo_value::ValueId;

const INT: TyId = TyId(8);

fn load_local(dst: u32, symbol: Symbol) -> Insn {
  Insn::Load {
    dst: ValueId(dst),
    src: LoadSource::Local(symbol),
    ty_id: INT,
  }
}

fn const_int(dst: u32, value: u64) -> Insn {
  Insn::ConstInt {
    dst: ValueId(dst),
    value,
    ty_id: INT,
  }
}

fn bin(dst: u32, op: BinOp, lhs: u32, rhs: u32) -> Insn {
  Insn::BinOp {
    dst: ValueId(dst),
    op,
    lhs: ValueId(lhs),
    rhs: ValueId(rhs),
    ty_id: INT,
  }
}

fn store(name: Symbol, value: u32) -> Insn {
  Insn::Store {
    name,
    value: ValueId(value),
    ty_id: INT,
  }
}

/// Ops of every BinOp in stream order.
fn bin_ops(sir: &Sir) -> Vec<BinOp> {
  sir
    .instructions
    .iter()
    .filter_map(|insn| match insn {
      Insn::BinOp { op, .. } => Some(*op),
      _ => None,
    })
    .collect()
}

#[test]
fn pairs_rem_then_div_over_equivalent_loads() {
  let mut interner = Interner::new();
  let temp = interner.intern("temp");

  // temp % 10 ... temp / 10, no store to temp between: the
  // munchhausen digit-loop shape.
  let mut sir = make_sir(vec![
    load_local(1, temp),
    const_int(2, 10),
    bin(3, BinOp::Rem, 1, 2),
    load_local(4, temp),
    const_int(5, 10),
    bin(6, BinOp::Div, 4, 5),
  ]);

  sir.next_value_id = 100;

  assert_eq!(pair_div_rem(&mut sir), 1);
  assert_eq!(bin_ops(&sir), vec![BinOp::Div, BinOp::Mul, BinOp::Sub]);

  // The quotient keeps the div's dst, the remainder the rem's,
  // and both read the FIRST load — the second one goes dead.
  let Insn::BinOp { dst, lhs, .. } = &sir.instructions[2] else {
    panic!("expected the hoisted div");
  };

  assert_eq!((dst.0, lhs.0), (6, 1));

  let Insn::BinOp { dst, .. } = &sir.instructions[4] else {
    panic!("expected the derived remainder");
  };

  assert_eq!(dst.0, 3);
}

#[test]
fn pairs_div_then_rem_on_same_value() {
  let mut sir = make_sir(vec![
    const_int(1, 7),
    bin(2, BinOp::Div, 0, 1),
    bin(3, BinOp::Rem, 0, 1),
  ]);

  sir.next_value_id = 100;

  assert_eq!(pair_div_rem(&mut sir), 1);
  assert_eq!(bin_ops(&sir), vec![BinOp::Div, BinOp::Mul, BinOp::Sub]);
}

#[test]
fn store_between_loads_blocks_pairing() {
  let mut interner = Interner::new();
  let temp = interner.intern("temp");

  let mut sir = make_sir(vec![
    load_local(1, temp),
    const_int(2, 10),
    bin(3, BinOp::Rem, 1, 2),
    store(temp, 3),
    load_local(4, temp),
    const_int(5, 10),
    bin(6, BinOp::Div, 4, 5),
  ]);

  sir.next_value_id = 100;

  assert_eq!(pair_div_rem(&mut sir), 0);
  assert_eq!(bin_ops(&sir), vec![BinOp::Rem, BinOp::Div]);
}

#[test]
fn block_boundary_blocks_pairing() {
  let mut sir = make_sir(vec![
    const_int(1, 7),
    bin(2, BinOp::Rem, 0, 1),
    Insn::Label { id: 0 },
    bin(3, BinOp::Div, 0, 1),
  ]);

  sir.next_value_id = 100;

  assert_eq!(pair_div_rem(&mut sir), 0);
}

#[test]
fn power_of_two_divisor_skipped() {
  let mut sir = make_sir(vec![
    const_int(1, 8),
    bin(2, BinOp::Div, 0, 1),
    bin(3, BinOp::Rem, 0, 1),
  ]);

  sir.next_value_id = 100;

  assert_eq!(pair_div_rem(&mut sir), 0);
}
