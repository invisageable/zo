use crate::RegAlloc;
use crate::allocator::{AllocCtx, allocate_function};
use crate::copies::{OperandCopy, STORE_OPERAND};
use crate::layout::{
  CopyStep, RUN_MIN_WORDS, VariantSteps, aggregate_layout, aggregate_words,
  enum_block_words, enum_construct_words,
};

use zo_interner::Interner;
use zo_liveness::compute_value_ids;
use zo_sir::Insn;
use zo_span::Span;
use zo_ty::{SelfKind, Ty, TyId, TyTable};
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
    stack_operands: HashMap::default(),
    operand_copies: HashMap::default(),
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

/// One function's instructions and the tables the allocator
/// reads beside them.
struct Program<'a> {
  /// The function, from its `FunDef` to its last instruction.
  insns: &'a [Insn],
  /// Number of values the instructions define.
  num_values: u32,
  /// Names of the callees.
  interner: &'a Interner,
  /// Type tables, when the test sizes a typed block.
  type_view: Option<(&'a [Ty], &'a TyTable)>,
}

/// Runs the allocator over one function's instructions.
fn allocate(insns: &[Insn], num_values: u32, interner: &Interner) -> RegAlloc {
  allocate_program(&Program {
    insns,
    num_values,
    interner,
    type_view: None,
  })
}

/// Runs the allocator over one function with its type tables.
fn allocate_program(program: &Program<'_>) -> RegAlloc {
  let value_ids = compute_value_ids(program.insns);
  let n = program.insns.len();
  let mut result = empty_result(n);

  result.value_ids = value_ids.clone();

  let struct_return_fns = HashMap::default();
  let vec_elem_tys = std::collections::HashMap::new();

  let ctx = AllocCtx {
    insns: program.insns,
    start: 0,
    end: n,
    value_ids: &value_ids,
    num_values: program.num_values,
    interner: program.interner,
    struct_return_fns: &struct_return_fns,
    vec_elem_tys: &vec_elem_tys,
    type_view: program.type_view,
  };

  allocate_function(&ctx, &mut result);

  result
}

/// Every operand of a call has exactly one place: a register
/// no other operand shares, or a declared stack slot.
///
/// Regression: `fun forward(a..h) { sink(a..h) }`. Parameters
/// hold x0..x7 until the first call, which leaves seven
/// registers for eight loads. The eighth evicted the first, the
/// call branch never reloaded it, and codegen read the evicted
/// value from the register that had since been given away.
#[test]
fn call_operands_have_a_register_or_a_declared_slot() {
  const PARAMS: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

  let mut interner = Interner::new();
  let sink = interner.intern("sink");
  let mut insns = vec![fundef(&mut interner, "forward", &PARAMS, 1)];

  for i in 0..PARAMS.len() as u32 {
    insns.push(Insn::Load {
      dst: ValueId(i),
      src: zo_sir::LoadSource::Param(i),
      ty_id: INT_TY,
    });
  }

  let call_idx = insns.len();

  insns.push(Insn::Call {
    dst: ValueId(8),
    name: sink,
    callee_pack: None,
    args: (0..8).map(ValueId).collect(),
    ty_id: INT_TY,
  });
  insns.push(Insn::Return {
    value: Some(ValueId(8)),
    ty_id: INT_TY,
  });

  let result = allocate(&insns, 9, &interner);
  let mut taken = Vec::new();
  let mut on_stack = 0;

  for arg in (0..8).map(ValueId) {
    match (
      result.get_at(call_idx, arg),
      result.stack_operand_at(call_idx, arg),
    ) {
      (Some(reg), None) => {
        assert!(!taken.contains(&reg), "x{reg} holds two operands");

        taken.push(reg);
      }
      (None, Some(_)) => on_stack += 1,
      placed => panic!("operand {arg:?} is placed as {placed:?}"),
    }
  }

  assert_eq!(on_stack, 1, "seven registers for eight operands");
}

/// A value that finds no register after a call stays spilled.
///
/// Regression: fourteen pool values and one in x0, all live
/// across a call. The fourteen reclaim their registers after
/// it, and the reload of the fifteenth used to abort with "out
/// of GP regs for reload".
#[test]
fn more_live_values_than_registers_across_a_call() {
  const LIVE: u32 = 16;

  let mut interner = Interner::new();
  let one = interner.intern("one");
  let mut insns = vec![fundef(&mut interner, "many", &[], 1)];

  // v0 = one(); v1..=v16 = constants; v17 = one(); then every
  // value is read after the second call.
  insns.push(Insn::Call {
    dst: ValueId(0),
    name: one,
    callee_pack: None,
    args: Vec::new(),
    ty_id: INT_TY,
  });

  for i in 1..=LIVE {
    insns.push(Insn::ConstInt {
      dst: ValueId(i),
      value: i as u64,
      ty_id: INT_TY,
    });
  }

  insns.push(Insn::Call {
    dst: ValueId(LIVE + 1),
    name: one,
    callee_pack: None,
    args: Vec::new(),
    ty_id: INT_TY,
  });

  let mut sum = ValueId(LIVE + 1);
  let mut next = LIVE + 2;

  for i in 0..=LIVE {
    insns.push(Insn::BinOp {
      dst: ValueId(next),
      op: zo_sir::BinOp::Add,
      lhs: sum,
      rhs: ValueId(i),
      ty_id: INT_TY,
    });

    sum = ValueId(next);
    next += 1;
  }

  insns.push(Insn::Return {
    value: Some(sum),
    ty_id: INT_TY,
  });

  let result = allocate(&insns, next, &interner);

  // Looks an operand up the way codegen does: the instruction's
  // snapshot first, then the flat map. An operand that dies at
  // the instruction leaves the snapshot when the result takes
  // over its register, and is found through the flat map.
  let register_of = |idx: usize, vid: ValueId| {
    result.get_at(idx, vid).or_else(|| result.get(0, vid))
  };

  // Every operand of every add has a register when the add is
  // emitted: the reload pass brought back whatever was spilled.
  for (idx, insn) in insns.iter().enumerate() {
    if let Insn::BinOp { lhs, rhs, .. } = insn {
      let lhs_reg = register_of(idx, *lhs);
      let rhs_reg = register_of(idx, *rhs);

      assert!(lhs_reg.is_some(), "lhs of insn {idx}");
      assert!(rhs_reg.is_some(), "rhs of insn {idx}");
      assert_ne!(lhs_reg, rhs_reg, "operands of insn {idx} share a register");
    }
  }
}

/// A struct `{ flag, pair: (bool, bool), last }` keeps its own
/// three words first and the tuple's block after them, and the
/// frame budget asks for the same size.
#[test]
fn layout_puts_a_nested_block_after_the_words_of_its_owner() {
  let mut interner = Interner::new();
  let mut ty_table = TyTable::new();

  let bool_ty = TyId(0);
  let pair_ty = TyId(1);
  let owner_ty = TyId(2);

  let pair = ty_table.intern_tuple(vec![bool_ty, bool_ty]);
  let owner = ty_table.intern_struct(
    interner.intern("Owner"),
    &[
      (interner.intern("flag"), bool_ty, false),
      (interner.intern("pair"), pair_ty, false),
      (interner.intern("last"), bool_ty, false),
    ],
  );

  let tys = [Ty::Bool, Ty::Tuple(pair), Ty::Struct(owner)];
  let layout = aggregate_layout(owner_ty, &tys, &ty_table);

  assert_eq!(layout.words, 5);
  assert_eq!(aggregate_words(owner_ty, &tys, &ty_table), Some(5));
  assert_eq!(
    layout.steps,
    vec![
      CopyStep::Leaf {
        path: vec![0],
        dst_word: 0,
      },
      CopyStep::Nested {
        field_word: 1,
        block_word: 3,
      },
      CopyStep::Leaf {
        path: vec![1, 0],
        dst_word: 3,
      },
      CopyStep::Leaf {
        path: vec![1, 1],
        dst_word: 4,
      },
      CopyStep::Leaf {
        path: vec![2],
        dst_word: 2,
      },
    ],
  );

  assert_eq!(aggregate_layout(bool_ty, &tys, &ty_table).words, 1);
}

/// A unit variant gets a block as wide as the largest variant
/// of its enum: one word for the tag and two for the payload of
/// `Pair(int, int)`.
///
/// A copy of an enum value reads that many words whatever the
/// variant, so a narrower block would have it read the words of
/// its neighbour.
#[test]
fn enum_block_is_as_wide_as_the_largest_variant() {
  const SHAPE_TY: TyId = TyId(11);

  let mut interner = Interner::new();
  let mut ty_table = TyTable::new();

  let shape_name = interner.intern("Shape");
  let shape = ty_table.intern_enum(
    shape_name,
    &[
      (interner.intern("Empty"), 0, Vec::new()),
      (interner.intern("Pair"), 1, vec![INT_TY, INT_TY]),
    ],
  );

  let mut tys = vec![Ty::Bool; SHAPE_TY.0 as usize];

  tys.push(Ty::Enum(shape));

  let insns = vec![
    fundef(&mut interner, "make", &[], 1),
    Insn::EnumConstruct {
      dst: ValueId(0),
      enum_name: shape_name,
      variant: 0,
      fields: Vec::new(),
      ty_id: SHAPE_TY,
    },
    Insn::Return {
      value: Some(ValueId(0)),
      ty_id: SHAPE_TY,
    },
  ];

  let result = allocate_program(&Program {
    insns: &insns,
    num_values: 1,
    interner: &interner,
    type_view: Some((&tys, &ty_table)),
  });

  assert_eq!(enum_block_words(SHAPE_TY, &tys, &ty_table), Some(3));
  assert_eq!(result.function_info[&0].struct_size, 32);
}

/// An enum field gets its own block after the words of the
/// struct, then room for the block of the variant that holds one.
/// The copy of that block sits behind a test of the tag, and a
/// construct of the enum reserves the same room.
#[test]
fn layout_copies_the_block_of_the_live_variant() {
  let mut interner = Interner::new();
  let mut ty_table = TyTable::new();

  let int_ty = TyId(0);
  let inner_ty = TyId(1);
  let shape_ty = TyId(2);
  let holder_ty = TyId(3);

  let inner = ty_table.intern_struct(
    interner.intern("Inner"),
    &[
      (interner.intern("x"), int_ty, false),
      (interner.intern("y"), int_ty, false),
    ],
  );

  let shape = ty_table.intern_enum(
    interner.intern("Shape"),
    &[
      (interner.intern("Empty"), 0, Vec::new()),
      (interner.intern("Dot"), 1, vec![inner_ty]),
      (interner.intern("Wide"), 2, vec![int_ty, int_ty]),
    ],
  );

  let holder = ty_table.intern_struct(
    interner.intern("Holder"),
    &[
      (interner.intern("shape"), shape_ty, false),
      (interner.intern("last"), int_ty, false),
    ],
  );

  let tys = [
    Ty::Bool,
    Ty::Struct(inner),
    Ty::Enum(shape),
    Ty::Struct(holder),
  ];

  let layout = aggregate_layout(holder_ty, &tys, &ty_table);

  // Two words of `Holder`, three of the enum, two of `Inner`.
  assert_eq!(layout.words, 7);
  assert_eq!(aggregate_words(holder_ty, &tys, &ty_table), Some(7));
  assert_eq!(aggregate_words(shape_ty, &tys, &ty_table), Some(5));
  assert_eq!(
    enum_construct_words(shape_ty, 0, Some((&tys, &ty_table))),
    5,
  );

  assert_eq!(
    layout.steps,
    vec![
      CopyStep::Nested {
        field_word: 0,
        block_word: 2,
      },
      CopyStep::Leaf {
        path: vec![0, 0],
        dst_word: 2,
      },
      CopyStep::Leaf {
        path: vec![0, 1],
        dst_word: 3,
      },
      CopyStep::Leaf {
        path: vec![0, 2],
        dst_word: 4,
      },
      CopyStep::Variants {
        tag_path: vec![0, 0],
        tag_word: 2,
        cases: vec![VariantSteps {
          discriminant: 1,
          steps: vec![
            CopyStep::Nested {
              field_word: 3,
              block_word: 5,
            },
            CopyStep::Leaf {
              path: vec![0, 1, 0],
              dst_word: 5,
            },
            CopyStep::Leaf {
              path: vec![0, 1, 1],
              dst_word: 6,
            },
          ],
        }],
      },
      CopyStep::Leaf {
        path: vec![1],
        dst_word: 1,
      },
    ],
  );
}

/// A fixed-array field gets its own block after the words of the
/// struct. A short one is copied word by word, header included,
/// and a long one is a single run.
#[test]
fn layout_copies_a_long_fixed_array_as_one_run() {
  let mut interner = Interner::new();
  let mut ty_table = TyTable::new();

  let int_ty = TyId(0);
  let short_ty = TyId(1);
  let long_ty = TyId(2);
  let owner_ty = TyId(3);

  let short = ty_table.intern_array(int_ty, Some(1));
  let long = ty_table.intern_array(int_ty, Some(RUN_MIN_WORDS));
  let owner = ty_table.intern_struct(
    interner.intern("Owner"),
    &[
      (interner.intern("short"), short_ty, false),
      (interner.intern("long"), long_ty, false),
    ],
  );

  let tys = [
    Ty::Bool,
    Ty::Array(short),
    Ty::Array(long),
    Ty::Struct(owner),
  ];
  let layout = aggregate_layout(owner_ty, &tys, &ty_table);
  let long_words = 2 + RUN_MIN_WORDS;

  assert_eq!(layout.words, 2 + 3 + long_words);
  assert_eq!(
    aggregate_words(owner_ty, &tys, &ty_table),
    Some(layout.words)
  );
  assert_eq!(
    layout.steps,
    vec![
      CopyStep::Nested {
        field_word: 0,
        block_word: 2,
      },
      CopyStep::Leaf {
        path: vec![0, 0],
        dst_word: 2,
      },
      CopyStep::Leaf {
        path: vec![0, 1],
        dst_word: 3,
      },
      CopyStep::Leaf {
        path: vec![0, 2],
        dst_word: 4,
      },
      CopyStep::Nested {
        field_word: 1,
        block_word: 5,
      },
      CopyStep::Run {
        path: vec![1],
        dst_word: 5,
        words: long_words,
      },
    ],
  );
}

/// A struct a construct has just built, and that nothing else
/// reads, is bound without a copy. The same struct read back from
/// a variable has an owner already, so binding it copies it.
#[test]
fn binding_copies_a_struct_that_has_another_owner() {
  const POINT_TY: TyId = TyId(11);

  let mut interner = Interner::new();
  let mut ty_table = TyTable::new();

  let point_name = interner.intern("Point");
  let point = ty_table.intern_struct(
    point_name,
    &[
      (interner.intern("x"), INT_TY, false),
      (interner.intern("y"), INT_TY, false),
    ],
  );

  let mut tys = vec![Ty::Bool; POINT_TY.0 as usize];

  tys.push(Ty::Struct(point));

  let first = interner.intern("first");
  let second = interner.intern("second");

  let insns = vec![
    fundef(&mut interner, "bind", &[], 1),
    Insn::ConstInt {
      dst: ValueId(0),
      value: 1,
      ty_id: INT_TY,
    },
    Insn::StructConstruct {
      dst: ValueId(1),
      struct_name: point_name,
      fields: vec![ValueId(0), ValueId(0)],
      ty_id: POINT_TY,
    },
    Insn::Store {
      name: first,
      value: ValueId(1),
      ty_id: POINT_TY,
    },
    Insn::Load {
      dst: ValueId(2),
      src: zo_sir::LoadSource::Local(first),
      ty_id: POINT_TY,
    },
    Insn::Store {
      name: second,
      value: ValueId(2),
      ty_id: POINT_TY,
    },
    Insn::Return {
      value: None,
      ty_id: VOID_TY,
    },
  ];

  let result = allocate_program(&Program {
    insns: &insns,
    num_values: 3,
    interner: &interner,
    type_view: Some((&tys, &ty_table)),
  });

  assert_eq!(result.operand_copies.get(&(3, STORE_OPERAND)), None);
  assert_eq!(
    result.operand_copies.get(&(5, STORE_OPERAND)),
    Some(&OperandCopy {
      ty_id: POINT_TY,
      staged: false,
      in_frame: true,
    }),
  );

  // Two words for the construct, then one parking word and two
  // words for the copy, rounded to 16 bytes.
  assert_eq!(result.function_info[&0].struct_size, 48);
}
