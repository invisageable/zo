pub mod allocator;
pub mod copies;
pub mod layout;

#[cfg(test)]
mod tests;

pub use layout::aggregate_words;

use copies::OperandCopies;
use layout::{fixed_array_len, is_block_ty, return_layout};

use zo_interner::{Interner, Symbol};
use zo_sir::{Insn, LoadSource};
use zo_ty::{Ty, TyId, TyTable};
use zo_value::{FunctionKind, ValueId};

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

// Re-export liveness utilities so existing consumers
// don't need to add zo-liveness directly.
pub use zo_liveness::{compute_value_ids, visit_uses};

/// A function's identity for per-function codegen maps:
/// its name plus the pack that owns it. Mirrors the
/// codegen's `(name, owning_pack)` BL-target key so two
/// same-named functions in different packs — `io::copy`
/// (returns `Result`) and `mem::copy` (returns void) —
/// never collide. Keying these maps by the bare name
/// alone leaked one function's struct-return shape onto
/// the other's call sites.
pub type FnKey = (Symbol, Option<Symbol>);

/// Frame slots one `spawn` with arguments reserves: the argument
/// block the runtime copies, with one slot per parameter
/// position. Mirrors `zo_runtime::task::SPAWN_REGISTER_ARGS`.
pub const SPAWN_ARGS_SLOTS: u32 = 8;

/// The `TyId` index of `str`.
const STR_TYPE_ID: u32 = 4;

/// Whether the backend lowers `insn` to a call into the runtime or
/// libc, though it is not a `Call` in the SIR.
///
/// Such a call overwrites the link register and the caller-saved
/// registers. The enclosing function needs a frame record and a
/// caller-save area, so the allocator and the backend both decide
/// from this one list.
pub fn lowers_to_runtime_call(insn: &Insn) -> bool {
  match insn {
    Insn::ArrayLiteral { .. }
    | Insn::ArrayPush { .. }
    | Insn::ArrayRemove { .. }
    | Insn::MakeClosure { .. }
    | Insn::ChannelCreate { .. }
    | Insn::ChannelSend { .. }
    | Insn::ChannelRecv { .. }
    | Insn::ChannelClose { .. }
    | Insn::TaskSpawn { .. }
    | Insn::TaskAwait { .. }
    | Insn::TaskCancelled { .. }
    | Insn::TaskCancel { .. }
    | Insn::NurseryEnd { .. }
    | Insn::SelectWait { .. }
    | Insn::SelectRecv { .. }
    | Insn::StrSlice { .. }
    | Insn::ToStr { .. }
    | Insn::StringFormat { .. }
    | Insn::CoerceToDyn { .. }
    | Insn::DynDispatch { .. }
    | Insn::TestBegin { .. }
    | Insn::TestRun { .. }
    | Insn::TestSummary => true,
    Insn::BinOp { ty_id, op, .. } => {
      ty_id.0 == STR_TYPE_ID
        && matches!(
          op,
          zo_sir::BinOp::Eq | zo_sir::BinOp::Neq | zo_sir::BinOp::Concat
        )
    }
    _ => false,
  }
}

/// Slots reserved per IO Result frame
/// (`Result tag + heap ptr + scratch`).
pub const IO_RESULT_FRAME_SLOTS: u32 = 3;

/// Slots reserved for the shared IO read buffer in any
/// function that calls `read_file` / `readln` / `read`.
/// Sized for the codegen's 4096-byte buffer plus an
/// 8-byte null/alignment slack — must match
/// `zo_codegen_arm::IO_SHARED_BUF_SLOTS`.
pub const IO_SHARED_BUF_SLOTS: u32 = 513;

/// Caller-saved GP register indices, preferred order.
/// Temps (X9-X15) first, then args (X1-X7). X0 is
/// RESERVED for call-result values — the Call handler
/// at line 334 hard-codes the callee's return as `reg=0`,
/// and the reload-after-call path reallocates any live
/// value that happened to be in X0 into a fresh register
/// (x0 now holds the call result). That reallocation
/// rewrites `assignments[vid]`, so the original def (e.g.
/// `ConstInt` emitted BEFORE the call) ends up targeting
/// the new register — while the already-emitted spill
/// store still references x0. Result: the spill reads
/// the callee's stale result instead of the real value.
/// Removing x0 from the pool keeps regular values out of
/// x0 entirely, so the reload path never needs to
/// reallocate. Bug surfaced by `3 + five() / 2` appearing
/// twice in a row (CL15).
pub const ALLOCATABLE_GP: [u8; 14] =
  [9, 10, 11, 12, 13, 14, 15, 1, 2, 3, 4, 5, 6, 7];

/// Caller-saved FP register indices, preferred order.
/// Temps (D16-D31) first, then args (D1-D7). D0 is
/// RESERVED for call-result values for the same reason
/// as X0 above.
pub const ALLOCATABLE_FP: [u8; 23] = [
  16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 1, 2, 3, 4,
  5, 6, 7,
];

/// GP vs FP register classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisterClass {
  GP,
  FP,
}

/// When to emit a spill operation relative to an
/// instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmitTiming {
  Before,
  After,
}

/// Per-function metadata produced by the allocator.
pub struct FunctionInfo {
  /// Whether the function contains any Call instructions.
  pub has_calls: bool,
  /// Number of spill slots used.
  pub spill_count: u32,
  /// Stack space for spills, aligned to 16.
  pub spill_size: u32,
  /// Total stack bytes for struct allocations in this
  /// function (sum of all StructConstruct field counts
  /// * 8, aligned to 16).
  pub struct_size: u32,
  /// Stack space for mutable variable slots: unique
  /// Store targets × 8, aligned to 16.
  pub mutable_size: u32,
  /// Scratch stack space for channel primitives —
  /// `ChannelSend` stores the value there before
  /// `zo_chan_send(chan, src)` reads it through its
  /// `src` pointer; `ChannelRecv` reserves the same
  /// slot for its output buffer. 16 bytes when the
  /// function contains any channel op, 0 otherwise.
  pub chan_scratch_size: u32,
  /// Scratch stack space for `SelectWait` — holds the
  /// on-stack `*const *mut ZoChan` array plus the
  /// `elem_sz`-byte output buffer that the runtime
  /// writes into. Sized at `max(nchans * 8 + elem_sz)`
  /// across every `SelectWait` in the function, aligned
  /// to 16. Zero when the function has no select.
  pub select_scratch_size: u32,
  /// Scratch stack space for `StringFormat` — holds the
  /// on-stack pointer array passed to `_zo_str_multi_concat`.
  /// Sized at `max(segments.len()) * 8` across every
  /// `StringFormat` in the function, aligned to 16.
  pub string_format_scratch_size: u32,
}

/// A spill operation to emit during codegen.
pub struct SpillOp {
  /// SIR instruction index this is associated with.
  pub insn_idx: usize,
  /// Emit before or after the instruction.
  pub timing: EmitTiming,
  /// The load or store to emit.
  pub kind: SpillKind,
}

/// Spill operation kind.
#[derive(Clone)]
pub enum SpillKind {
  /// STR reg, [SP, #slot*8]
  Store {
    reg: u8,
    slot: u32,
    class: RegisterClass,
  },
  /// LDR reg, [SP, #slot*8]
  Load {
    reg: u8,
    slot: u32,
    class: RegisterClass,
    vid: u32,
  },
}

/// The result of register allocation over the entire SIR.
pub struct RegAlloc {
  /// Flat GP map — fallback for values that the per-insn
  /// snapshot misses (liveness gaps, codegen-side lookups
  /// at non-standard instruction indices).
  pub assignments: HashMap<(u32, u32), u8>,
  /// Flat FP map (same role as `assignments`).
  pub fp_assignments: HashMap<(u32, u32), u8>,
  /// Per-instruction GP register state.
  /// `insn_gp[global_insn_idx]` maps `ValueId.0 → GP
  /// register` — the physical register holding that value
  /// when the codegen begins emitting instruction
  /// `global_insn_idx`. Primary authority for GP lookups.
  pub insn_gp: Vec<HashMap<u32, u8>>,
  /// Per-instruction FP register state (same semantics).
  pub insn_fp: Vec<HashMap<u32, u8>>,
  /// Spill operations emitted by the allocator.
  pub spill_ops: Vec<SpillOp>,
  /// ValueId produced by each instruction (parallel array).
  pub value_ids: Vec<Option<ValueId>>,
  /// Per-function info, keyed by function start index.
  pub function_info: HashMap<usize, FunctionInfo>,
  /// `(name, owning_pack)` → deep flat-slot count for every
  /// struct-returning function. Exposed so the codegen
  /// can reuse the map for its call-site deep-copy loop
  /// instead of re-scanning the SIR a second time.
  pub struct_return_fns: HashMap<FnKey, u32>,
  /// Function name → per-variant substituted struct
  /// payload field info, for enum-returning functions.
  /// Each entry's outer `Vec` is indexed by variant
  /// discriminant (0..N); each inner `Vec` lists
  /// `(field_index, struct_ty_id)` pairs for variant
  /// payload fields whose substituted type resolves to
  /// a struct. Codegen consumes this in the enum-deep-
  /// copy path because the enum type itself still carries
  /// unsubstituted generic placeholders (zo doesn't
  /// intern monomorphized enum TyIds).
  pub enum_payload_struct_fields: EnumPayloadFields,
  /// Operands that have no register at their instruction:
  /// `(global_insn_idx, ValueId.0)` → spill slot. A call or an
  /// aggregate literal can read more values than a class has
  /// registers, so the allocator leaves the excess in their
  /// spill slots and codegen loads each one from there.
  pub stack_operands: HashMap<(usize, u32), u32>,
  /// Operands a binding or a construct copies before it takes
  /// them. Codegen emits each copy and the frame budget counts
  /// its block.
  pub operand_copies: OperandCopies,
}

/// `(field_index, substituted_ty_id)` for one variant
/// payload field whose concrete type is a block: a struct,
/// a tuple, a fixed array or an enum.
pub type EnumVariantStructFields = Vec<(u32, TyId)>;

/// `(name, owning_pack)` → list of [`EnumVariantStructFields`],
/// indexed by variant discriminant. See
/// [`RegAlloc::enum_payload_struct_fields`] for the why.
pub type EnumPayloadFields = HashMap<FnKey, Vec<EnumVariantStructFields>>;

/// Inputs to [`RegAlloc::allocate`], bundled so the entry
/// point takes one argument rather than a long borrow list.
pub struct AllocInput<'a> {
  /// Whole-program SIR instruction stream.
  pub insns: &'a [Insn],
  /// Total `ValueId` count — sizes liveness bitsets.
  pub next_value_id: u32,
  /// Interner for resolving `Call` / runtime symbol names.
  pub interner: &'a Interner,
  /// Type tables, when available (ARM path). Drives
  /// nested-struct-return budgeting and struct-element
  /// collection scratch sizing.
  pub type_view: Option<(&'a [Ty], &'a TyTable)>,
  /// Concrete element type of struct-element collection
  /// reads/writes, keyed by the `Call`'s destination
  /// `ValueId` (`Sir::vec_elem_tys`).
  pub vec_elem_tys: &'a std::collections::HashMap<u32, TyId>,
}

impl RegAlloc {
  /// Run register allocation on the SIR instruction stream.
  ///
  /// `type_view = Some((tys, ty_table))` enables the deep
  /// struct-return slot accounting that nested-struct
  /// returns rely on: a function returning `Order { qty:
  /// int, shipping: Shipping }` must reserve slots for the
  /// inner Shipping copy too, not just the outer pointer
  /// slot. With `None` the accounting falls back to flat
  /// field count — safe for any program that doesn't
  /// return nested-struct shapes.
  pub fn allocate(input: AllocInput<'_>) -> Self {
    let AllocInput {
      insns,
      next_value_id,
      interner,
      type_view,
      vec_elem_tys,
    } = input;

    let value_ids = compute_value_ids(insns);
    let n = insns.len();
    let mut result = Self {
      assignments: HashMap::default(),
      fp_assignments: HashMap::default(),
      insn_gp: vec![HashMap::default(); n],
      insn_fp: vec![HashMap::default(); n],
      spill_ops: Vec::new(),
      value_ids,
      function_info: HashMap::default(),
      struct_return_fns: HashMap::default(),
      enum_payload_struct_fields: HashMap::default(),
      stack_operands: HashMap::default(),
      operand_copies: HashMap::default(),
    };

    let functions = find_functions(insns);

    // Clone value_ids to avoid borrow conflict.
    let vids = result.value_ids.clone();

    // Pre-compute the struct-return slot count per
    // user function name in a single linear pass over
    // the whole SIR. Without this, `allocate_function`'s
    // catch-all per-Call branch re-scans the entire
    // instruction stream for every unmatched call —
    // O(calls × insns) overall, which dominated codegen
    // time on programs with many small calls. With
    // `type_view` the count is the *deep* slot count
    // (recursively summed over nested-struct fields) so
    // the call-site deep-copy at codegen has matching
    // stack budget. The map is also exposed on the result
    // (`result.struct_return_fns`) so the codegen's call-
    // site copy loop can reuse it instead of re-scanning
    // the SIR a second time.
    let (struct_return_fns, enum_payload_struct_fields) =
      build_struct_return_map(insns, type_view);

    for (start, end) in functions {
      let ctx = allocator::AllocCtx {
        insns,
        start,
        end,
        value_ids: &vids,
        num_values: next_value_id,
        interner,
        struct_return_fns: &struct_return_fns,
        vec_elem_tys,
        type_view,
      };

      allocator::allocate_function(&ctx, &mut result);
    }

    result.struct_return_fns = struct_return_fns;
    result.enum_payload_struct_fields = enum_payload_struct_fields;

    // Sort `spill_ops` by `insn_idx` so the codegen can
    // index into them in O(1) per insn via a parallel
    // offsets array. `Before` precedes `After` within
    // one insn — the codegen relies on emitting Before
    // first.
    result.spill_ops.sort_by_key(|op| {
      let timing_bit = match op.timing {
        EmitTiming::Before => 0u32,
        EmitTiming::After => 1u32,
      };

      (op.insn_idx as u64) << 1 | timing_bit as u64
    });

    result
  }

  /// Look up the GP register for a ValueId at a specific
  /// instruction index. Falls back to the legacy flat map
  /// when per-instruction data is absent.
  #[inline]
  pub fn get_at(&self, insn_idx: usize, vid: ValueId) -> Option<u8> {
    self
      .insn_gp
      .get(insn_idx)
      .and_then(|m| m.get(&vid.0).copied())
  }

  /// Look up the FP register for a ValueId at a specific
  /// instruction index.
  #[inline]
  pub fn get_fp_at(&self, insn_idx: usize, vid: ValueId) -> Option<u8> {
    self
      .insn_fp
      .get(insn_idx)
      .and_then(|m| m.get(&vid.0).copied())
  }

  /// The spill slot of `vid` when the instruction at `insn_idx`
  /// has to read it from the stack. `None` for an operand that
  /// sits in a register.
  #[inline]
  pub fn stack_operand_at(&self, insn_idx: usize, vid: ValueId) -> Option<u32> {
    self.stack_operands.get(&(insn_idx, vid.0)).copied()
  }

  /// Flat GP fallback — covers values the per-insn
  /// snapshot misses (liveness/visit_uses gaps).
  #[inline]
  pub fn get(&self, fn_start: u32, vid: ValueId) -> Option<u8> {
    self.assignments.get(&(fn_start, vid.0)).copied()
  }

  /// Flat FP fallback.
  #[inline]
  pub fn get_fp(&self, fn_start: u32, vid: ValueId) -> Option<u8> {
    self.fp_assignments.get(&(fn_start, vid.0)).copied()
  }

  /// Look up the ValueId produced at instruction index.
  #[inline]
  pub fn value_id_at(&self, idx: usize) -> Option<ValueId> {
    self.value_ids.get(idx).copied().flatten()
  }
}

/// Build a map from function name to its struct-return
/// field count, in a single linear pass over the SIR.
/// Only functions whose body emits `StructConstruct` and
/// then `Return Some` are recorded.
///
/// Used by `allocate_function`'s `Insn::Call` budgeting:
/// callers of struct-returning functions reserve space
/// for the struct copy in their own frame. The previous
/// per-call full-SIR scan was O(calls × insns).
fn build_struct_return_map(
  insns: &[Insn],
  type_view: Option<(&[Ty], &TyTable)>,
) -> (HashMap<FnKey, u32>, EnumPayloadFields) {
  let mut map = HashMap::default();
  let mut payloads = ReturnedPayloads::default();
  let mut scan = FunctionScan::default();
  let mut cur_fn: Option<FnKey> = None;
  let mut cur_fn_return_ty: Option<TyId> = None;
  let mut return_tys: Vec<(FnKey, TyId)> = Vec::new();
  let mut last_ty: Option<TyId> = None;
  let mut last_fields: Option<u32> = None;

  // Value-id → producing-instruction ty_id, scoped to the
  // currently-walked function. ValueId counters reset
  // across FunDef boundaries, so the map clears on every
  // FunDef — without that scoping, vid=N in one function
  // would alias vid=N in the next and the EnumConstruct
  // lookup below would pick up a stale TyId from a
  // previously-walked function body.
  let mut value_ty: HashMap<u32, TyId> = HashMap::default();

  for insn in insns {
    // Record this insn's `(dst, ty)` so a later
    // `EnumConstruct` whose payload field references `dst`
    // can recover the substituted struct type.
    record_value_ty(insn, &mut value_ty);

    match insn {
      Insn::FunDef {
        name,
        owning_pack,
        return_ty,
        ..
      } => {
        if let Some(function) = cur_fn {
          payloads.absorb(function, &mut scan);
        }

        // Only an enum return has payloads to hand its caller,
        // so every other function skips the bookkeeping.
        scan.return_enum = type_view
          .map(|(tys, _)| resolve_ty(tys, *return_ty))
          .filter(|ty| matches!(ty, Ty::Enum(_)));

        cur_fn = Some((*name, *owning_pack));
        cur_fn_return_ty = Some(*return_ty);
        return_tys.push(((*name, *owning_pack), *return_ty));
        last_ty = None;
        last_fields = None;
        value_ty.clear();

        // Every fn whose declared return is a struct claims
        // a slot, even when the body's tail position is a
        // call (not a `StructConstruct`). FFI composite
        // returns share this path via the AAPCS lift.
        if let Some(slots) = struct_return_slots(*return_ty, type_view) {
          map.insert((*name, *owning_pack), slots);
        }
      }
      Insn::StructConstruct { fields, ty_id, .. } => {
        last_fields = Some(fields.len() as u32);
        last_ty = Some(*ty_id);
      }
      Insn::EnumConstruct {
        dst,
        fields,
        variant,
        ty_id,
        ..
      } => {
        // Slot budget: 1 (discriminant) + payload fields +
        // each struct-typed payload's recursive cost. The
        // enum's own variant_field_tys are unsubstituted
        // generic placeholders here (zo doesn't intern
        // monomorphized enum TyIds), so we recover the
        // concrete type from each payload value's source
        // insn via the value_ty pre-pass above.
        let mut total = 1 + fields.len() as u32;

        let mut variant_struct_fields: Vec<(u32, TyId)> = Vec::new();

        if let Some((tys, tt)) = type_view {
          for (i, field_vid) in fields.iter().enumerate() {
            if let Some(&fty) = value_ty.get(&field_vid.0)
              && is_block_ty(fty, tys, tt)
            {
              total += aggregate_words(fty, tys, tt).unwrap_or(1);
              variant_struct_fields.push((i as u32, fty));
            }
          }
        }

        // The caller copies the payloads of the enum this
        // function returns. An enum of another type built on the
        // way says nothing about them.
        let builds_the_return = type_view.is_some_and(|(tys, _)| {
          scan.return_enum == Some(resolve_ty(tys, *ty_id))
        });

        if builds_the_return {
          scan.built.push(BuiltEnum {
            value: dst.0,
            variant: *variant,
            payloads: variant_struct_fields,
          });
        }

        // Different variants of the same enum SHARE the
        // payload region — only one is alive at a time —
        // so the function's slot budget is the MAX across
        // all variants, not the last one's count.
        last_fields = Some(match last_fields {
          Some(prev) => prev.max(total),
          None => total,
        });
        last_ty = None;
      }
      Insn::Call {
        dst,
        name,
        callee_pack,
        args,
        ..
      } if scan.return_enum.is_some() => {
        scan.called.push(CalledFunction {
          value: dst.0,
          callee: (*name, *callee_pack),
          arguments: args.iter().map(|argument| argument.0).collect(),
        });
      }
      Insn::VarDef { name, .. } if scan.return_enum.is_some() => {
        *scan.bindings.entry(*name).or_default() += 1;
      }
      Insn::Load { dst, src, .. } if scan.return_enum.is_some() => {
        let source = match src {
          LoadSource::Local(name) => {
            Some(ValueSource::Variable(scan.binding(*name)))
          }
          LoadSource::Param(index) => Some(ValueSource::Parameter(*index)),
          LoadSource::Capture(_) => None,
        };

        if let Some(source) = source {
          scan.loads.insert(dst.0, source);
        }
      }
      Insn::Store { name, value, .. } if scan.return_enum.is_some() => {
        scan.stores.push((scan.binding(*name), value.0));
      }
      Insn::Return {
        value: Some(returned),
        ..
      } => {
        if scan.return_enum.is_some() {
          scan.returned.push(returned.0);
        }

        let return_is_composite = cur_fn_return_ty
          .and_then(|rty| struct_return_slots(rty, type_view))
          .is_some();

        if let (Some(fname), Some(n)) = (cur_fn, last_fields)
          && return_is_composite
        {
          // Deep slot count includes the inline copies of
          // any nested-struct fields. With no `type_view`,
          // fall back to the flat field count — preserves
          // the pre-fix budget for any consumer (tests)
          // that hasn't wired a real type table through.
          //
          // When `last_ty` is None (set by the
          // `EnumConstruct` arm above), `n` already
          // includes the enum's 1-slot discriminant +
          // payload + struct deep-copy budget, so we use
          // it directly.
          let deep = match (type_view, last_ty) {
            (Some((tys, tt)), Some(t)) => {
              aggregate_words(t, tys, tt).unwrap_or(n)
            }
            _ => n,
          };

          // Take the max of the FunDef-derived count
          // (declared return type, e.g. `Result<Self,
          // int>` → 3) and the Return-derived count
          // (last tail `StructConstruct`, e.g. inner
          // `Self {…}` → 1). The latter alone can
          // downgrade the budget; the former alone can
          // miss tail-call shapes.
          map
            .entry(fname)
            .and_modify(|existing| *existing = (*existing).max(deep))
            .or_insert(deep);
        }
      }
      _ => {}
    }
  }

  if let Some(function) = cur_fn {
    payloads.absorb(function, &mut scan);
  }

  let payload_map = payloads.resolve(&return_tys, type_view);

  // A caller copies an enum from the layout below, which knows
  // the payloads a generic enum is built with only once the pass
  // above has handed each forwarding function the payloads of its
  // callees. The budget comes from the same layout, so the copy
  // fits the room.
  if let Some((tys, ty_table)) = type_view {
    for (function, return_ty) in return_tys {
      if !matches!(resolve_ty(tys, return_ty), Ty::Enum(_)) {
        continue;
      }

      let payloads = payload_map.get(&function).map(Vec::as_slice);
      let words = return_layout(return_ty, payloads, tys, ty_table).words;

      map
        .entry(function)
        .and_modify(|existing| *existing = (*existing).max(words))
        .or_insert(words);
    }
  }

  (map, payload_map)
}

/// An enum a function builds with the type it returns.
struct BuiltEnum {
  /// The value the construct produces.
  value: u32,
  /// Tag of the variant built.
  variant: u32,
  /// Payload words built with a block type.
  payloads: EnumVariantStructFields,
}

/// A call inside a function that returns an enum.
struct CalledFunction {
  /// The value the call produces.
  value: u32,
  /// The function called.
  callee: FnKey,
  /// The values passed, by position.
  arguments: Vec<u32>,
}

/// One binding of a variable: its name, and how many definitions
/// of that name the function had seen when it was made. Two
/// variables of one name in sibling blocks are two bindings.
type Binding = (Symbol, u32);

/// Where a `Load` reads its value from.
#[derive(Clone, Copy)]
enum ValueSource {
  /// A variable of the function.
  Variable(Binding),
  /// A parameter, by position.
  Parameter(u32),
}

/// What reaches the `Return`s of a function.
#[derive(Default)]
struct Returned {
  /// Values of the function: the ones returned, and the ones a
  /// returned value is read or forwarded from.
  values: Vec<u32>,
  /// Parameters the function returns as they are.
  parameters: Vec<u32>,
}

/// What one function shows about the enum it returns.
#[derive(Default)]
struct FunctionScan {
  /// The enum type the function returns. `None` for any other
  /// return type: nothing below is recorded then.
  return_enum: Option<Ty>,
  /// Every construct of that enum.
  built: Vec<BuiltEnum>,
  /// Every call.
  called: Vec<CalledFunction>,
  /// Definitions seen so far, by variable name.
  bindings: HashMap<Symbol, u32>,
  /// Source of each `Load`, by the value it produces.
  loads: HashMap<u32, ValueSource>,
  /// Each `Store`: the binding it writes and the value written.
  stores: Vec<(Binding, u32)>,
  /// Values given to a `Return`.
  returned: Vec<u32>,
}

impl FunctionScan {
  /// The binding the name `name` refers to at this point of the
  /// function.
  fn binding(&self, name: Symbol) -> Binding {
    (name, self.bindings.get(&name).copied().unwrap_or(0))
  }

  /// Everything that reaches a `Return`.
  ///
  /// A returned value read from a variable leads to what is
  /// stored there: a `match` or a `when` in return position joins
  /// its arms through such a variable. The result of a call to a
  /// function that returns one of its parameters leads to the
  /// argument passed for it; `forwarded` lists those parameters
  /// by function.
  fn returned(&self, forwarded: &HashMap<FnKey, Vec<u32>>) -> Returned {
    let mut reached = Returned {
      values: self.returned.clone(),
      parameters: Vec::new(),
    };

    let mut followed: Vec<Binding> = Vec::new();
    let mut next = 0;

    while let Some(&value) = reached.values.get(next) {
      next += 1;

      let mut leads_to: Vec<u32> = Vec::new();

      match self.loads.get(&value) {
        Some(ValueSource::Variable(binding)) => {
          if !followed.contains(binding) {
            followed.push(*binding);

            leads_to.extend(
              self
                .stores
                .iter()
                .filter(|(written, _)| written == binding)
                .map(|&(_, stored)| stored),
            );
          }
        }
        Some(ValueSource::Parameter(index))
          if !reached.parameters.contains(index) =>
        {
          reached.parameters.push(*index);
        }
        Some(ValueSource::Parameter(_)) | None => {}
      }

      let call = self.called.iter().find(|call| call.value == value);

      if let Some(call) = call
        && let Some(parameters) = forwarded.get(&call.callee)
      {
        leads_to.extend(
          parameters
            .iter()
            .filter_map(|&index| call.arguments.get(index as usize)),
        );
      }

      for value in leads_to {
        if !reached.values.contains(&value) {
          reached.values.push(value);
        }
      }
    }

    reached
  }
}

/// The block payloads each function returns in an enum, while the
/// program is scanned.
///
/// A function builds an enum, calls another that returns one, and
/// may return neither. Only what reaches its `Return` says what
/// its caller receives: `Option<Kind>` and `Option<int>` are one
/// enum type, so a construct or a call that stays inside the
/// function would hand the caller a payload type it never gets.
#[derive(Default)]
struct ReturnedPayloads {
  /// What each function that returns an enum showed.
  scans: Vec<(FnKey, FunctionScan)>,
}

impl ReturnedPayloads {
  /// Keep what `scan` saw of `function`, and clear `scan` for the
  /// next one.
  fn absorb(&mut self, function: FnKey, scan: &mut FunctionScan) {
    let scan = std::mem::take(scan);

    if scan.return_enum.is_some() {
      self.scans.push((function, scan));
    }
  }

  /// The parameters each function returns as they are, its own or
  /// through a function it forwards. A chain of forwards settles
  /// one link a turn.
  fn forwarded_parameters(&self) -> HashMap<FnKey, Vec<u32>> {
    let mut forwarded: HashMap<FnKey, Vec<u32>> = HashMap::default();
    let mut changed = true;

    while changed {
      changed = false;

      for (function, scan) in &self.scans {
        let parameters = scan.returned(&forwarded).parameters;

        if parameters.is_empty() {
          continue;
        }

        let known = forwarded.entry(*function).or_default();

        if known.len() < parameters.len() {
          *known = parameters;
          changed = true;
        }
      }
    }

    forwarded
  }

  /// The payloads each function returns, by tag: the ones of the
  /// constructs that reach its `Return`, then, for the variants
  /// it does not build itself, the ones of the callees whose
  /// result it returns.
  fn resolve(
    self,
    return_tys: &[(FnKey, TyId)],
    type_view: Option<(&[Ty], &TyTable)>,
  ) -> EnumPayloadFields {
    let mut map: EnumPayloadFields = HashMap::default();

    let Some((tys, _)) = type_view else {
      return map;
    };

    let forwarded = self.forwarded_parameters();
    let mut built_here: HashSet<(FnKey, u32)> = HashSet::default();
    let mut forwards: Vec<(FnKey, FnKey)> = Vec::new();

    for (function, scan) in self.scans {
      let returned = scan.returned(&forwarded).values;

      for built in scan.built {
        if !returned.contains(&built.value) {
          continue;
        }

        let entry = map.entry(function).or_default();
        let tag = built.variant as usize;

        if entry.len() <= tag {
          entry.resize(tag + 1, Vec::new());
        }

        entry[tag] = built.payloads;
        built_here.insert((function, built.variant));
      }

      for call in &scan.called {
        let forward = (function, call.callee);

        if returned.contains(&call.value) && !forwards.contains(&forward) {
          forwards.push(forward);
        }
      }
    }

    let return_enums: HashMap<FnKey, Ty> = return_tys
      .iter()
      .map(|&(function, ty_id)| (function, resolve_ty(tys, ty_id)))
      .collect();

    let mut changed = true;

    while changed {
      changed = false;

      for &(caller, callee) in &forwards {
        if return_enums.get(&caller) != return_enums.get(&callee) {
          continue;
        }

        let Some(callee_entry) = map.get(&callee).cloned() else {
          continue;
        };

        let caller_entry = map.entry(caller).or_default();

        if caller_entry.len() < callee_entry.len() {
          caller_entry.resize(callee_entry.len(), Vec::new());
        }

        for (tag, payloads) in callee_entry.into_iter().enumerate() {
          let fills = !payloads.is_empty()
            && caller_entry[tag].is_empty()
            && !built_here.contains(&(caller, tag as u32));

          if fills {
            caller_entry[tag] = payloads;
            changed = true;
          }
        }
      }
    }

    map
  }
}

/// Record `insn.dst → insn.ty` in `value_ty` when the
/// insn is a value-producing one. Used by
/// [`build_struct_return_map`]'s `EnumConstruct` arm to
/// recover the substituted type of each payload field
/// from its source ValueId.
fn record_value_ty(insn: &Insn, value_ty: &mut HashMap<u32, TyId>) {
  use Insn::*;
  match insn {
    ConstInt { dst, ty_id, .. }
    | ConstFloat { dst, ty_id, .. }
    | ConstBool { dst, ty_id, .. }
    | ConstString { dst, ty_id, .. }
    | Load { dst, ty_id, .. }
    | Call { dst, ty_id, .. }
    | BinOp { dst, ty_id, .. }
    | UnOp { dst, ty_id, .. }
    | StructConstruct { dst, ty_id, .. }
    | EnumConstruct { dst, ty_id, .. }
    | TupleLiteral { dst, ty_id, .. }
    | TupleIndex { dst, ty_id, .. }
    | ArrayLiteral { dst, ty_id, .. }
    | ArrayPop { dst, ty_id, .. }
    | ArrayIndex { dst, ty_id, .. } => {
      value_ty.insert(dst.0, *ty_id);
    }
    Cast { dst, to_ty, .. } => {
      value_ty.insert(dst.0, *to_ty);
    }
    _ => {}
  }
}

/// Slots a fn that returns a block claims in its caller's frame.
///
/// @note — `None` when `return_ty` is one word, a `[]T` included
/// (its buffer is on the heap), or when the type-view is absent /
/// the type id is missing.
/// Drives `build_struct_return_map`'s registration filter.
fn struct_return_slots(
  return_ty: TyId,
  type_view: Option<(&[Ty], &TyTable)>,
) -> Option<u32> {
  let (tys, tt) = type_view?;

  match resolve_ty(tys, return_ty) {
    Ty::Struct(_) | Ty::Tuple(_) | Ty::Enum(_) => {
      aggregate_words(return_ty, tys, tt)
    }
    Ty::Array(_) => {
      fixed_array_len(return_ty, tys, tt)?;

      aggregate_words(return_ty, tys, tt)
    }
    _ => None,
  }
}

/// Look up `Ty` for `id` in the `tys` slice, falling back
/// to `Ty::Error` when the index is out of bounds. The
/// fallback keeps callers crash-free against type tables
/// that haven't seen the interned id yet (cross-module
/// translation edges, error recovery).
#[inline]
pub fn resolve_ty(tys: &[Ty], id: TyId) -> Ty {
  tys.get(id.0 as usize).copied().unwrap_or(Ty::Error)
}

/// Identify non-intrinsic function bodies as (start, end)
/// ranges into the instruction stream.
fn find_functions(insns: &[Insn]) -> Vec<(usize, usize)> {
  // Collect all FunDef positions.
  let positions = insns
    .iter()
    .enumerate()
    .filter_map(|(i, insn)| match insn {
      Insn::FunDef { kind, .. } => Some((i, *kind)),
      _ => None,
    })
    .collect::<Vec<_>>();

  let mut result = Vec::new();

  for (j, &(start, kind)) in positions.iter().enumerate() {
    if kind == FunctionKind::Intrinsic {
      continue;
    }

    let end = if j + 1 < positions.len() {
      positions[j + 1].0
    } else {
      insns.len()
    };

    result.push((start, end));
  }

  result
}
