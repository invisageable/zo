use crate::RegAlloc;
use crate::allocator::{AllocCtx, allocate_function};

use zo_interner::Interner;
use zo_liveness::compute_value_ids;
use zo_sir::Insn;
use zo_span::Span;
use zo_ty::{SelfKind, TyId};
use zo_value::{FunctionKind, Pubness, ValueId};

use rustc_hash::FxHashMap as HashMap;

/// Build a minimal `RegAlloc` with per-insn snapshot
/// vectors sized for `n` instructions.
fn empty_result(n: usize) -> RegAlloc {
  RegAlloc {
    assignments: HashMap::default(),
    fp_assignments: HashMap::default(),
    insn_gp: vec![HashMap::default(); n],
    insn_fp: vec![HashMap::default(); n],
    spill_ops: Vec::new(),
    value_ids: vec![None; n],
    function_info: HashMap::default(),
    struct_return_fns: HashMap::default(),
    enum_payload_struct_fields: HashMap::default(),
  }
}

const INT_TY: TyId = TyId(10);
const VOID_TY: TyId = TyId(1);

fn fundef(
  interner: &mut Interner,
  name: &str,
  params: &[&str],
  body_start: u32,
) -> Insn {
  let sym = interner.intern(name);
  let ps: Vec<_> = params
    .iter()
    .map(|p| (interner.intern(p), INT_TY))
    .collect();

  Insn::FunDef {
    name: sym,
    params: ps,
    return_ty: INT_TY,
    body_start,
    kind: FunctionKind::UserDefined,
    pubness: Pubness::No,
    self_kind: SelfKind::None,
    link_name: None,
    owning_pack: None,
    span: Span::ZERO,
    is_test: false,
  }
}

/// Pre-call snapshot must contain arg values.
///
/// Regression: the allocator used to take the Call
/// snapshot AFTER `clear_all`, which wiped all register
/// state. The codegen's overflow-arg staging loop reads
/// `alloc_reg(arg)` at the Call's snapshot index — if
/// the arg isn't there, it falls through to a stale
/// fallback or returns None (wrong register / X0 default).
#[test]
fn call_snapshot_contains_args() {
  let mut interner = Interner::new();

  let callee_sym = interner.intern("callee");

  // SIR: fun caller(a) { callee(a); }
  //   [0] FunDef caller(a)
  //   [1] Load a from Param(0)
  //   [2] Call callee(a) -> dst
  //   [3] Return void
  let insns = vec![
    fundef(&mut interner, "caller", &["a"], 1),
    Insn::Load {
      dst: ValueId(0),
      src: zo_sir::LoadSource::Param(0),
      ty_id: INT_TY,
    },
    Insn::Call {
      dst: ValueId(1),
      name: callee_sym,
      callee_pack: None,
      args: vec![ValueId(0)],
      ty_id: INT_TY,
    },
    Insn::Return {
      value: None,
      ty_id: VOID_TY,
    },
  ];

  let value_ids = compute_value_ids(&insns);
  let n = insns.len();
  let mut result = empty_result(n);
  result.value_ids = value_ids.clone();

  let struct_return_fns = HashMap::default();
  let vec_elem_tys = std::collections::HashMap::new();

  let ctx = AllocCtx {
    insns: &insns,
    start: 0,
    end: n,
    value_ids: &value_ids,
    num_values: 2,
    interner: &interner,
    struct_return_fns: &struct_return_fns,
    vec_elem_tys: &vec_elem_tys,
    type_view: None,
  };

  allocate_function(&ctx, &mut result);

  // The snapshot at the Call instruction (index 2) must
  // contain the arg ValueId(0) — the codegen reads it
  // during overflow-arg staging and register moves.
  let call_snapshot = &result.insn_gp[2];

  assert!(
    call_snapshot.contains_key(&0),
    "Call snapshot must contain arg vid=0; got {:?}",
    call_snapshot,
  );
}

/// General-case snapshot must contain reloaded uses.
///
/// After a Call spills and reloads values, the next
/// instruction's snapshot must include those reloaded
/// values — the codegen needs them for operand lookups.
#[test]
fn post_call_snapshot_contains_reloaded_values() {
  let mut interner = Interner::new();

  let callee_sym = interner.intern("callee");

  // SIR: fun f(a) { imu b = callee(a); b + 1; }
  //   [0] FunDef f(a)
  //   [1] Load a from Param(0)
  //   [2] Call callee(a) -> b
  //   [3] ConstInt 1 -> c
  //   [4] BinOp b + c -> d
  //   [5] Return d
  let insns = vec![
    fundef(&mut interner, "f", &["a"], 1),
    Insn::Load {
      dst: ValueId(0),
      src: zo_sir::LoadSource::Param(0),
      ty_id: INT_TY,
    },
    Insn::Call {
      dst: ValueId(1),
      name: callee_sym,
      callee_pack: None,
      args: vec![ValueId(0)],
      ty_id: INT_TY,
    },
    Insn::ConstInt {
      dst: ValueId(2),
      value: 1,
      ty_id: INT_TY,
    },
    Insn::BinOp {
      dst: ValueId(3),
      lhs: ValueId(1),
      rhs: ValueId(2),
      op: zo_sir::BinOp::Add,
      ty_id: INT_TY,
    },
    Insn::Return {
      value: Some(ValueId(3)),
      ty_id: INT_TY,
    },
  ];

  let value_ids = compute_value_ids(&insns);
  let n = insns.len();
  let mut result = empty_result(n);
  result.value_ids = value_ids.clone();

  let struct_return_fns = HashMap::default();
  let vec_elem_tys = std::collections::HashMap::new();

  let ctx = AllocCtx {
    insns: &insns,
    start: 0,
    end: n,
    value_ids: &value_ids,
    num_values: 4,
    interner: &interner,
    struct_return_fns: &struct_return_fns,
    vec_elem_tys: &vec_elem_tys,
    type_view: None,
  };

  allocate_function(&ctx, &mut result);

  // The Call result (vid=1) must be in the snapshot at
  // instruction 4 (BinOp) — it's a use of that insn.
  let binop_snapshot = &result.insn_gp[4];

  assert!(
    binop_snapshot.contains_key(&1),
    "BinOp snapshot must contain Call result vid=1; got {:?}",
    binop_snapshot,
  );
}

/// Result allocation must be visible in the snapshot at
/// the defining instruction. Without `snapshot_result`,
/// `alloc_reg(dst)` would return None for the instruction
/// that just allocated the register.
#[test]
fn result_visible_in_own_snapshot() {
  let mut interner = Interner::new();

  // SIR: fun f() { 42; }
  //   [0] FunDef f()
  //   [1] ConstInt 42 -> vid=0
  //   [2] Return void
  let insns = vec![
    fundef(&mut interner, "f", &[], 1),
    Insn::ConstInt {
      dst: ValueId(0),
      value: 42,
      ty_id: INT_TY,
    },
    Insn::Return {
      value: None,
      ty_id: VOID_TY,
    },
  ];

  let value_ids = compute_value_ids(&insns);
  let n = insns.len();
  let mut result = empty_result(n);
  result.value_ids = value_ids.clone();

  let struct_return_fns = HashMap::default();
  let vec_elem_tys = std::collections::HashMap::new();

  let ctx = AllocCtx {
    insns: &insns,
    start: 0,
    end: n,
    value_ids: &value_ids,
    num_values: 1,
    interner: &interner,
    struct_return_fns: &struct_return_fns,
    vec_elem_tys: &vec_elem_tys,
    type_view: None,
  };

  allocate_function(&ctx, &mut result);

  let const_snapshot = &result.insn_gp[1];

  assert!(
    const_snapshot.contains_key(&0),
    "ConstInt snapshot must contain its own result vid=0; got {:?}",
    const_snapshot,
  );
}

/// Regression: a value defined before a loop whose only
/// remaining use sits in the loop's EXIT block must stay live
/// through the loop body — the backedge makes every in-loop
/// point reach that use. The inliner's return-slot shape
/// (`store slot, %v` in the exit block, `%v` defined before
/// the loop) exposed a clobber here: the increment's load
/// received the same register as `%v`.
#[test]
fn preloop_value_live_through_loop_body() {
  let mut interner = Interner::new();
  let i_sym = interner.intern("i");
  let r_sym = interner.intern("r");

  let insns = vec![
    fundef(&mut interner, "f", &[], 1),
    Insn::ConstInt {
      dst: ValueId(0),
      value: 15,
      ty_id: INT_TY,
    },
    Insn::VarDef {
      name: r_sym,
      ty_id: INT_TY,
      init: None,
      mutability: zo_ty::Mutability::Yes,
      pubness: Pubness::No,
    },
    Insn::ConstInt {
      dst: ValueId(1),
      value: 2,
      ty_id: INT_TY,
    },
    Insn::VarDef {
      name: i_sym,
      ty_id: INT_TY,
      init: Some(ValueId(1)),
      mutability: zo_ty::Mutability::Yes,
      pubness: Pubness::No,
    },
    Insn::Store {
      name: i_sym,
      value: ValueId(1),
      ty_id: INT_TY,
    },
    Insn::Label { id: 0 },
    Insn::Load {
      dst: ValueId(2),
      src: zo_sir::LoadSource::Local(i_sym),
      ty_id: INT_TY,
    },
    Insn::BinOp {
      dst: ValueId(3),
      op: zo_sir::BinOp::Lt,
      lhs: ValueId(2),
      rhs: ValueId(0),
      ty_id: INT_TY,
    },
    Insn::BranchIfNot {
      cond: ValueId(3),
      target: 1,
    },
    Insn::Load {
      dst: ValueId(4),
      src: zo_sir::LoadSource::Local(i_sym),
      ty_id: INT_TY,
    },
    Insn::ConstInt {
      dst: ValueId(5),
      value: 1,
      ty_id: INT_TY,
    },
    Insn::BinOp {
      dst: ValueId(6),
      op: zo_sir::BinOp::Add,
      lhs: ValueId(4),
      rhs: ValueId(5),
      ty_id: INT_TY,
    },
    Insn::Store {
      name: i_sym,
      value: ValueId(6),
      ty_id: INT_TY,
    },
    Insn::Jump { target: 0 },
    Insn::Label { id: 1 },
    Insn::Store {
      name: r_sym,
      value: ValueId(0),
      ty_id: INT_TY,
    },
    Insn::Load {
      dst: ValueId(7),
      src: zo_sir::LoadSource::Local(r_sym),
      ty_id: INT_TY,
    },
    Insn::Return {
      value: Some(ValueId(7)),
      ty_id: INT_TY,
    },
  ];

  let value_ids = compute_value_ids(&insns);
  let n = insns.len();

  // Layer 1 — liveness: %0 must be live-out at the increment
  // load (index 10); the exit-block store reads it.
  let liveness = zo_liveness::analyze(&insns, 0, n, &value_ids, 8);

  assert!(
    liveness.is_live_out_raw(10, 0),
    "vid 0 must be live through the loop body",
  );

  // Layer 2 — allocation: the increment load must not share
  // %0's register.
  let mut result = empty_result(n);
  result.value_ids = value_ids.clone();

  let struct_return_fns = HashMap::default();
  let vec_elem_tys = std::collections::HashMap::new();

  let ctx = AllocCtx {
    insns: &insns,
    start: 0,
    end: n,
    value_ids: &value_ids,
    num_values: 8,
    interner: &interner,
    struct_return_fns: &struct_return_fns,
    vec_elem_tys: &vec_elem_tys,
    type_view: None,
  };

  allocate_function(&ctx, &mut result);

  let const_reg = result.assignments.get(&(0, 0)).copied();
  let increment_reg = result.assignments.get(&(0, 4)).copied();

  assert!(
    const_reg.is_some() && increment_reg.is_some(),
    "both values must be register-assigned",
  );
  assert_ne!(
    const_reg, increment_reg,
    "pre-loop value clobbered by in-loop load",
  );
}

/// Faithful replica of the inlined `loop_while_early_return`
/// main (loop + early-exit jump to a shared merge + trailing
/// calls) — the shape that shipped a clobber: the increment's
/// load received %15's register while %15 was still live in
/// the loop's exit block.
#[test]
fn inlined_early_return_loop_no_clobber() {
  let mut interner = Interner::new();
  let slot = interner.intern("__inline_ret_16__");
  let i_sym = interner.intern("__inl16_i__");
  let result_sym = interner.intern("result");
  let check_sym = interner.intern("assert::check");
  let show_sym = interner.intern("io::show");
  let showln_sym = interner.intern("io::showln");
  let msg = interner.intern("find_first_div: ");
  let done = interner.intern("DONE");
  let vd = |name, init| Insn::VarDef {
    name,
    ty_id: INT_TY,
    init,
    mutability: zo_ty::Mutability::Yes,
    pubness: Pubness::No,
  };
  let ld = |dst, sym| Insn::Load {
    dst: ValueId(dst),
    src: zo_sir::LoadSource::Local(sym),
    ty_id: INT_TY,
  };
  let store = |sym, value| Insn::Store {
    name: sym,
    value: ValueId(value),
    ty_id: INT_TY,
  };
  let bin = |dst, op, lhs, rhs| Insn::BinOp {
    dst: ValueId(dst),
    op,
    lhs: ValueId(lhs),
    rhs: ValueId(rhs),
    ty_id: INT_TY,
  };
  let call = |dst, name, args: Vec<u32>| Insn::Call {
    dst: ValueId(dst),
    name,
    callee_pack: None,
    args: args.into_iter().map(ValueId).collect(),
    ty_id: INT_TY,
  };

  let insns = vec![
    fundef(&mut interner, "main", &[], 1),
    Insn::ConstInt {
      dst: ValueId(15),
      value: 15,
      ty_id: INT_TY,
    },
    vd(slot, None),
    Insn::ConstInt {
      dst: ValueId(1191),
      value: 2,
      ty_id: INT_TY,
    },
    vd(i_sym, Some(ValueId(1191))),
    store(i_sym, 1191),
    Insn::Label { id: 171 },
    ld(1192, i_sym),
    bin(1194, zo_sir::BinOp::Lt, 1192, 15),
    Insn::BranchIfNot {
      cond: ValueId(1194),
      target: 172,
    },
    ld(1196, i_sym),
    bin(1197, zo_sir::BinOp::Rem, 15, 1196),
    Insn::ConstInt {
      dst: ValueId(1198),
      value: 0,
      ty_id: INT_TY,
    },
    bin(1199, zo_sir::BinOp::Eq, 1197, 1198),
    Insn::BranchIfNot {
      cond: ValueId(1199),
      target: 174,
    },
    ld(1200, i_sym),
    store(slot, 1200),
    Insn::Jump { target: 175 },
    Insn::Label { id: 174 },
    Insn::Label { id: 173 },
    Insn::ConstInt {
      dst: ValueId(1202),
      value: 1,
      ty_id: INT_TY,
    },
    ld(1203, i_sym),
    bin(1204, zo_sir::BinOp::Add, 1203, 1202),
    store(i_sym, 1204),
    Insn::Jump { target: 171 },
    Insn::Label { id: 172 },
    store(slot, 15),
    Insn::Jump { target: 175 },
    Insn::Label { id: 175 },
    ld(16, slot),
    vd(result_sym, Some(ValueId(16))),
    store(result_sym, 16),
    ld(17, result_sym),
    Insn::ConstInt {
      dst: ValueId(18),
      value: 3,
      ty_id: INT_TY,
    },
    bin(19, zo_sir::BinOp::Eq, 17, 18),
    call(20, check_sym, vec![19]),
    Insn::ConstString {
      dst: ValueId(21),
      symbol: msg,
      ty_id: INT_TY,
    },
    ld(22, result_sym),
    Insn::ToStr {
      dst: ValueId(23),
      src: ValueId(22),
      src_ty: INT_TY,
    },
    Insn::StringFormat {
      dst: ValueId(24),
      segments: vec![ValueId(21), ValueId(23)],
      ty_id: INT_TY,
    },
    Insn::ConstString {
      dst: ValueId(25),
      symbol: msg,
      ty_id: INT_TY,
    },
    call(26, show_sym, vec![25]),
    ld(27, result_sym),
    call(28, showln_sym, vec![27]),
    Insn::ConstString {
      dst: ValueId(29),
      symbol: done,
      ty_id: INT_TY,
    },
    call(30, showln_sym, vec![29]),
    Insn::Return {
      value: None,
      ty_id: VOID_TY,
    },
  ];

  let value_ids = compute_value_ids(&insns);
  let n = insns.len();

  // The increment load sits right after `const 1` (%1202).
  let increment_idx = insns
    .iter()
    .position(|insn| matches!(insn, Insn::Load { dst, .. } if dst.0 == 1203))
    .unwrap();

  let liveness = zo_liveness::analyze(&insns, 0, n, &value_ids, 2000);

  assert!(
    liveness.is_live_out_raw(increment_idx, 15),
    "vid 15 must be live through the loop body",
  );

  let mut result = empty_result(n);
  result.value_ids = value_ids.clone();

  let struct_return_fns = HashMap::default();
  let vec_elem_tys = std::collections::HashMap::new();

  let ctx = AllocCtx {
    insns: &insns,
    start: 0,
    end: n,
    value_ids: &value_ids,
    num_values: 2000,
    interner: &interner,
    struct_return_fns: &struct_return_fns,
    vec_elem_tys: &vec_elem_tys,
    type_view: None,
  };

  allocate_function(&ctx, &mut result);

  let const_reg = result.assignments.get(&(0, 15)).copied();
  let increment_reg = result.assignments.get(&(0, 1203)).copied();

  assert!(
    const_reg.is_some() && increment_reg.is_some(),
    "both values must be register-assigned",
  );
  assert_ne!(
    const_reg, increment_reg,
    "pre-loop %15 clobbered by the in-loop increment load",
  );
}
