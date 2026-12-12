pub(crate) mod template;

use crate::low_word::{Body, LowWords};
use crate::magic::{signed_magic, unsigned_magic};
use crate::promotion::{
  ConstCandidate, FieldPtrCandidate, LocalKind, Promotion,
};

use zo_buffer::Buffer;
use zo_codegen_backend::{Artifact, MachoLinkObject, Webviewing};
use zo_emitter_arm::{
  ADDRESS_PLACEHOLDER_SIZE, TextAddress, patch_page_address,
};
use zo_emitter_arm::{
  ARM64Emitter, COND_CC, COND_CS, COND_EQ, COND_GE, COND_GT, COND_HI, COND_LE,
  COND_LS, COND_LT, COND_NE, COND_VC, COND_VS, D0, D1, D16, FmaOperands,
  FpRegister, PatchSite, Register, SP, X0, X1, X2, X3, X4, X5, X6, X7, X9, X10,
  X11, X12, X13, X14, X15, X16, X17, X29, X30, XZR,
};
use zo_interner::{DenseMap, Interner, Sentinel, Symbol};
use zo_module_resolver::{AbstractDef, AbstractImpl};
use zo_register_allocation::copies::{
  OperandCopy, PUSH_OPERAND, SEND_OPERAND, STORE_OPERAND,
};
use zo_register_allocation::layout::{
  AggregateLayout, CopyStep, VariantSteps, aggregate_layout,
  enum_construct_words, is_block_ty, return_layout,
};
use zo_register_allocation::{
  AllocInput, EmitTiming, EnumPayloadFields, FnKey, IO_RESULT_FRAME_SLOTS,
  IO_SHARED_BUF_SLOTS, RegAlloc, RegisterClass, SPAWN_ARGS_SLOTS, SpillKind,
  aggregate_words, lowers_to_runtime_call, resolve_ty,
};
use zo_sir::{BinOp, Insn, ListItemCmd, LoadSource, Sir, SpawnKind, UnOp};
use zo_token::Base;
use zo_ty::{Ty, TyId, TyTable, struct_leaf_words};
use zo_ui_protocol::closure_box;
use zo_ui_protocol::codec;
use zo_ui_protocol::{Attr, LIST_ITEM_SENTINEL, SlotKind, UiCommand};
use zo_value::{FunctionKind, ValueId};
use zo_writer_macho::{
  CODE_OFFSET, DebugFrameEntry, MachO, TEXT_SECTION_BASE, TEXT_START_IN_PAGE,
};

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

// --- macOS ARM64 System Calls ---
const SYS_EXIT: u16 = 1;
const SYS_READ: u16 = 3;
const SYS_WRITE: u16 = 4;
const SYS_OPEN: u16 = 5;
const SYS_CLOSE: u16 = 6;
const SYS_UNLINK: u16 = 10;
const SYS_ACCESS: u16 = 33;
const FD_STDOUT: u16 = 1;
const FD_STDERR: u16 = 2;
const O_READ_ONLY: u16 = 0;
const O_WRITE_ONLY_CREATE_TRUNCATE: u16 = 0x601;
const O_WRITE_ONLY_CREATE_APPEND: u16 = 0x209;
const FILE_MODE_644: u16 = 0o644;
const READ_FILE_BUF_SIZE: u16 = 4096;

// `IO_RESULT_FRAME_SLOTS` (3) and `IO_SHARED_BUF_SLOTS`
// (513) are imported from `zo-register-allocation` so the
// regalloc's `struct_slots` budget and the codegen's
// `next_struct_slot` bumps stay aligned. Per-IO-call
// frame layout: tag (8), heap str ptr or errno (8),
// saved bytes_read scratch (8). The shared buffer is
// `READ_FILE_BUF_SIZE` data bytes + one slot for null
// padding / alignment.

// --- ASCII Constants ---
const ASCII_NEWLINE: u16 = 10;
const ASCII_ZERO: u16 = 48;
/// Digit value where hex formatting switches from `0-9` to
/// `a-f`: a remainder `< 10` is a numeric digit, `>= 10` is a
/// letter.
const HEX_DIGIT_SPLIT: u16 = 10;
/// ASCII bias for lowercase hex letters: digit 10 must map to
/// `'a'` (97), so the offset is `97 - 10 = 87`.
const HEX_ALPHA_BIAS: u16 = 87;

// --- Stack Frame Layout ---
const STACK_SLOT_SIZE: u32 = 8;
const FP_LR_SAVE_OFFSET: i16 = -16;
const FP_LR_LOAD_OFFSET: i16 = 16;
/// Bytes the pre-indexed `stp x29, x30, [sp, #-16]!` frame
/// record adds to the prologue's SP drop. Only non-leaf
/// functions push it (`has_calls`), so a callee's incoming
/// stack args sit `frame + FRAME_RECORD_SIZE` above its
/// working SP for non-leaf callees, and `frame` above it for
/// leaf callees with no record.
const FRAME_RECORD_SIZE: u32 = 16;
// 15 caller-saved temp regs (X1-X15) * 8 bytes each.
// Includes X1..X8 because the register allocator may
// place live values there — element ConstInt slots in
// `ArrayLiteral` with > 7 elements, multi-arg call
// receivers, etc. Pre-bump from X9..X15 didn't cover
// this and `bl _malloc` silently clobbered the
// extras. X0 is excluded because it's the BL's first
// argument slot, set by the caller right before
// `emit_extern_call`. X16/X17 are intra-procedure
// scratch (the AAPCS allows any callee to use them
// without saving), so the caller never expects them
// preserved — saving is unnecessary.
const CALLER_SAVE_RESERVE: u32 = 144;
/// 2 GP slots reserved per function past `select_scratch` for
/// `Insn::ArrayPush`'s realloc + struct-element heap-clone
/// saves. Sized for the larger of the two paths (both save 2
/// regs across one BL); the paths run sequentially within a
/// single push and reuse the same slots. Lives ABOVE struct
/// memory so a saved `val_reg` pointing into a struct can't
/// stomp the struct it points at.
const ARRAY_PUSH_SCRATCH_SIZE: u32 = 16;
const CALLER_SAVE_COUNT: usize = 15;
const CALLER_SAVE_START: u8 = 1;
/// Largest immediate a single `MOVZ` materializes —
/// `emit_mov_imm_64`'s one-instruction path. Anything above
/// costs a `movk` chain and qualifies for constant promotion.
const WIDE_IMM_MAX: u64 = 65535;
const FRAME_ALIGN_MASK: u32 = 15;
const MAX_REG_ARGS: usize = 8;

// --- Buffer Sizes ---
const ITOA_BUFFER_SIZE: u16 = 32;
const ITOA_BUFFER_END: u16 = 31;
const NEWLINE_BUFFER_OFFSET: u16 = 16;

// --- Array Layout ---
const ARRAY_ELEMENT_SHIFT: u8 = 3;
const ARRAY_HEADER_SIZE: u16 = 16; // [len:8][cap:8]
// --- Type Detection ---
// These TyIds must match TyChecker::new() registration
// order. If that order ever changes, these break silently.
// str=4 is hardcoded inline in is_string_value/emit_field_write.
const BOOL_TYPE_ID: u32 = 2; // TyChecker: Bool @ index 2
const BYTES_TYPE_ID: u32 = 5; // TyChecker: Bytes @ index 5
const CHAR_TYPE_ID: u32 = 3; // TyChecker: Char @ index 3
const STR_TYPE_ID: u32 = 4; // TyChecker: Str @ index 4
/// How the integer printer reads the top bit of a 64-bit value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IntSign {
  /// The top bit is the sign.
  Signed,
  /// The top bit is part of the magnitude: `u64`. Narrower
  /// unsigned types sit zero-extended in the register, so either
  /// reading prints them right.
  Unsigned,
}

impl IntSign {
  /// The reading for a value of type `ty_id`.
  fn of(ty_id: TyId) -> Self {
    if ty_id.0 == U64_TYPE_ID {
      Self::Unsigned
    } else {
      Self::Signed
    }
  }
}

/// Which way `emit_sp_adjust` moves the stack pointer.
#[derive(Clone, Copy)]
enum SpAdjust {
  /// Grow the stack: lower the stack pointer.
  Reserve,
  /// Give the space back: raise the stack pointer.
  Release,
}

/// Bytes a far conditional branch skips: itself and the
/// unconditional branch behind it.
const FAR_BRANCH_SKIP: i32 = 8;

/// Largest immediate a compare encodes.
const MAX_COMPARE_IMMEDIATE: u32 = 4095;
/// Largest offset a 64-bit load or store encodes: a 12-bit field
/// counted in 8-byte units.
const MAX_SCALED_STORE_OFFSET: u32 = 4095 * 8;

/// Bytes between two reads of a stack probe. No page is smaller
/// than 4096 bytes, so a read every 4080, the largest multiple of
/// the stack alignment one subtract encodes, lands in every page.
const STACK_PROBE_STRIDE: u32 = 4080;
/// First integer `TyId`: `s8`. The integers run to
/// [`INT_TYPE_ID_MAX`] in the `TyChecker::new` registration
/// order, signed then unsigned.
const INT_TYPE_ID_MIN: u32 = 6;
/// Last integer `TyId`: `u64`.
const INT_TYPE_ID_MAX: u32 = 14;
/// Largest constant an add, a subtract or a compare encodes in
/// its 12-bit immediate field.
const IMM12_MAX: u32 = 0xFFF;
const FLOAT_TYPE_ID_MIN: u32 = 15; // TyChecker: F32  @ index 15
const F64_TYPE_ID: u32 = 16; //         TyChecker: F64  @ index 16
const FLOAT_TYPE_ID_MAX: u32 = 17; // TyChecker: Arch @ index 17 (range upper bound)

/// How one function body's codegen uses x19..x28. See
/// `ARM64Gen::scan_callee_saved_use`.
#[derive(Clone, Copy)]
struct CalleeSavedUse {
  /// Some instruction uses x19..x28 as scratch: nothing may be
  /// promoted into them.
  clobbers_promotion_regs: bool,
  /// Some instruction runs the aggregate pretty-printer: the
  /// function has to preserve x19..x22 for its caller.
  prints_aggregate: bool,
}

/// The callee-saved registers the aggregate pretty-printer keeps
/// its cursor in: x19..x22.
const PRINTER_REGS: [Register; 4] = [
  Register::new(19),
  Register::new(20),
  Register::new(21),
  Register::new(22),
];

/// Where the value of a call operand sits when the call is
/// emitted.
#[derive(Clone, Copy)]
enum OperandLoc {
  /// A general-purpose register.
  Gp(Register),
  /// A floating-point register.
  Fp(FpRegister),
  /// A spill slot, as a frame offset from the resting SP. The
  /// call reads more values than its class has registers.
  Slot(u32),
}

/// One `spawn callee(args)` site that carries arguments.
struct SpawnSite<'a> {
  /// Green task or OS thread.
  kind: SpawnKind,
  /// The callee's name and owning pack: the key of its address
  /// fixup.
  callee: (Symbol, Option<Symbol>),
  /// The arguments, in parameter order.
  args: &'a [ValueId],
  /// The instruction stream, to re-emit an argument that never
  /// reached a register.
  all_insns: &'a [Insn],
}

/// TyChecker: U8, U16, U32, U64 @ indices 11..=14.
const UNSIGNED_TYPE_IDS: std::ops::RangeInclusive<u32> = 11..=14;
/// Width of the W view of a general-purpose register.
const W_REGISTER_BITS: u8 = 32;
/// Width of a byte in bits.
const BYTE_BITS: u8 = 8;
/// `TyChecker` id of `u64`.
const U64_TYPE_ID: u32 = 14;

/// Where an aggregate value is when it is copied or stored.
#[derive(Clone, Copy)]
enum StructSource {
  /// Its address is in a register.
  Register(Register),
  /// Its block is at this offset of the frame, where a value with
  /// no register is kept: a call result or a literal.
  Frame(u32),
  /// Its address is in the frame word at this offset: the value
  /// had no register left at the instruction that reads it.
  Spilled(u32),
}

/// One operand of a construct: its value, and the frame offset of
/// its copy when the construct owns one.
#[derive(Clone, Copy)]
struct ConstructOperand {
  /// The operand.
  value: ValueId,
  /// Offset of the block the operand was copied into.
  copy: Option<u32>,
}

/// A block of plain words copied into the frame.
#[derive(Clone, Copy)]
struct FrameRun {
  /// Frame offset of the first word written.
  destination: u32,
  /// Number of words in the block.
  words: u32,
}

/// The block of the operand at `position`, among the copies a
/// construct made of its operands.
fn copy_of(copies: &[(u32, u32)], position: usize) -> Option<u32> {
  copies
    .iter()
    .find(|(copied, _)| *copied as usize == position)
    .map(|&(_, block)| block)
}

/// An aggregate value about to be copied: the register that holds
/// its address, and its type.
#[derive(Clone, Copy)]
struct AggregateSource {
  /// Register holding the address of the value's words.
  reg: Register,
  /// Type of the value.
  ty_id: TyId,
}

/// A word of a block: the register that holds the block's address
/// and the byte offset of the word.
#[derive(Clone, Copy)]
struct WordAddress {
  /// Register holding the address of the block.
  base: Register,
  /// Offset of the word in bytes.
  offset: u32,
}

/// A copy of a block of words that runs as a loop. `X16` carries
/// each word.
#[derive(Clone, Copy)]
struct WordRun {
  /// Register holding the address of the first word to read.
  source: Register,
  /// Register holding the address of the first word to write.
  destination: Register,
  /// Register the loop counts the remaining words in.
  counter: Register,
  /// Number of words to copy, at least one.
  words: u32,
}

/// A block of plain words inside a value assigned to a field.
#[derive(Clone, Copy)]
struct FieldRun<'a> {
  /// Register holding the address of the value.
  source: Register,
  /// Word offsets that lead from the value to the block.
  path: &'a [u32],
  /// Number of words in the block.
  words: u32,
  /// Where the words go in the aggregate that receives them.
  destination: StoredWord<'a>,
}

/// A word of the aggregate an in-place store writes: the block
/// that holds it and its position there.
#[derive(Clone, Copy)]
struct StoredWord<'a> {
  /// Word offsets that lead from the aggregate to the block.
  block: &'a [u32],
  /// Position of the word in the block.
  word: u32,
}

/// The enum an in-place store is copying the blocks of.
///
/// A struct that receives a value keeps the blocks its own fields
/// point to. An enum cannot: the variant it held may have no block
/// where the new one has one. Its block is followed by room for
/// the blocks of any variant, laid out as the copy plans them, so
/// every step under the enum writes at an offset from its block.
#[derive(Clone, Copy)]
struct EnumRoom<'a> {
  /// Word offsets that lead from the receiving aggregate to the
  /// enum's block.
  block: &'a [u32],
  /// Word of the layout the enum's block starts at.
  word: u32,
}

impl<'a> EnumRoom<'a> {
  /// The word of the receiving aggregate that the layout calls
  /// `dst_word`.
  fn stored(self, dst_word: u32) -> StoredWord<'a> {
    StoredWord {
      block: self.block,
      word: dst_word - self.word,
    }
  }
}

/// An in-place store: the slot that points to the aggregate
/// written, the value read, and the enum being copied when the
/// steps are those of one of its variants.
#[derive(Clone, Copy)]
struct BlockStore<'a> {
  /// The word that holds the address of the aggregate written.
  slot: BlockSlot,
  /// Register holding the address of the value read.
  source: Register,
  /// The enum whose variant the steps copy, when under one.
  room: Option<EnumRoom<'a>>,
}

/// Registers a copy borrows for a [`WordRun`]. It needs two, and
/// a store into an array element already reads three: the array,
/// the index and the value. Two of these five are always free.
const FIELD_STORE_RUN_REGISTERS: [Register; 5] = [X9, X10, X11, X12, X13];

/// The word that holds the address of the block a store copies
/// into.
#[derive(Clone, Copy)]
enum BlockSlot {
  /// Field `index` of the struct whose address is in `base`.
  Field {
    /// Register holding the address of the struct.
    base: Register,
    /// Position of the field.
    index: u32,
  },
  /// Element `index` of the array whose address is in `array`.
  Element {
    /// Register holding the address of the array.
    array: Register,
    /// Register holding the position of the element.
    index: Register,
  },
}

impl BlockSlot {
  /// Whether the slot reads `register` to find its word.
  fn reads(self, register: Register) -> bool {
    match self {
      Self::Field { base, .. } => base == register,
      Self::Element { array, index } => array == register || index == register,
    }
  }
}

/// An integer type narrower than a 64-bit register. A value of
/// such a type lives in a full register, extended by its own
/// signedness.
pub(crate) struct NarrowInt {
  /// Width of the type in bits.
  bits: u8,
  /// Whether the type sign-extends into the register.
  is_signed: bool,
}

impl NarrowInt {
  /// The narrow integer behind a `TyId`, or `None` for a type
  /// that fills the register (`s64`, `u64`) or is not an
  /// integer. `int` is `s32`. `char` is an unsigned 32-bit
  /// scalar. Ids follow the `TyChecker::new` registration order.
  fn of(ty_id: u32) -> Option<Self> {
    let (bits, is_signed) = match ty_id {
      6 => (8, true),
      7 => (16, true),
      8 => (W_REGISTER_BITS, true),
      11 => (8, false),
      12 => (16, false),
      13 | CHAR_TYPE_ID => (W_REGISTER_BITS, false),
      _ => return None,
    };

    Some(Self { bits, is_signed })
  }

  /// Whether `ty_id` is an integer type as wide as the W view of
  /// a register: `int`, `u32` or `char`.
  pub(crate) fn is_word(ty_id: u32) -> bool {
    Self::of(ty_id).is_some_and(|narrow| narrow.bits == W_REGISTER_BITS)
  }

  /// The narrow integer a value of type `ty_id` is when it sits
  /// in memory at its `size_of_ty` width, as a channel element
  /// does. That adds `bool`, which memory holds in one byte.
  fn in_memory(ty_id: u32) -> Option<Self> {
    match ty_id {
      BOOL_TYPE_ID => Some(Self {
        bits: BYTE_BITS,
        is_signed: false,
      }),
      _ => Self::of(ty_id),
    }
  }
}

// --- Mach-O Layout ---
// `TEXT_SECTION_BASE` (vmaddr where `__text` begins) and
// `CODE_OFFSET` (file offset of the entry point) are owned
// by `zo-writer-macho` and re-exported here via the `use`
// at the top of the file. Defining local copies once led to
// a layout drift — the writer placed `__text` at file 0x800
// but a stale local `CODE_OFFSET = 0x400` was still fed to
// `add_main`, so `LC_MAIN.entryoff` pointed inside the
// load-command region and the kernel SIGILL'd on launch.
// Single source of truth fixes this for good.
pub(super) const UI_ENTRY_SYMBOL: u32 = 0xFFFF;
pub const TEMPLATE_SYMBOL_OFFSET: u32 = 0x1000;

/// AAPCS general-purpose argument registers in order.
/// Args 0..=7 land in X0..X7; beyond that they spill to
/// the stack.
const AAPCS_ARG_REGS: [Register; 8] = [X0, X1, X2, X3, X4, X5, X6, X7];

/// The variable-size areas of a function's stack frame, in
/// the fixed order the prologue lays them out. The prologue
/// and epilogue both feed this to `aligned_frame_size` so the
/// two `sub sp` / `add sp` amounts can never drift apart.
#[derive(Clone, Copy)]
struct FrameAreas {
  /// Register-spill slots (`FunctionInfo::spill_size`).
  spill_size: u32,
  /// `mut` variable slots (`FunctionInfo::mutable_size`).
  mut_size: u32,
  /// One word per parameter for the home-slot stores.
  param_reserve: u32,
  /// Blanket caller-save + overflow-arg staging — dynamic
  /// per `compute_caller_save_reserve`.
  caller_save: u32,
  /// Struct / enum / array literal scratch.
  struct_size: u32,
  /// Channel-op scratch (`FunctionInfo::chan_scratch_size`).
  chan_scratch_size: u32,
  /// `SelectWait` scratch (`FunctionInfo::select_scratch_size`).
  select_scratch_size: u32,
  /// `StringFormat` pointer-array scratch.
  string_format_scratch_size: u32,
  /// Save area for promoted callee-saved registers (x19..x28
  /// claimed by register promotion). One 8-byte slot per
  /// register, padded to keep the frame 16-aligned. Lives at
  /// the top of the frame so no other area's base offset
  /// shifts when promotion is active.
  promo_save_size: u32,
  /// Save area for promoted callee-saved FP registers (d8..d15).
  /// Same shape as `promo_save_size`, laid directly above it.
  promo_save_fp_size: u32,
}

/// Most instructions a loop test may hold and still be emitted a
/// second time at the bottom of its loop. A longer test costs
/// more in code size than the jump it saves.
const LOOP_TEST_MAX_INSNS: usize = 6;
/// Farthest a conditional branch reaches, in bytes, either way.
const BCOND_REACH: u32 = 1 << 20;

/// The test at the top of a loop: the instructions between the
/// loop's label and the conditional branch that leaves it.
#[derive(Clone, Copy)]
struct LoopTest {
  /// Index of the first instruction after the label.
  first: usize,
  /// Index of the `BranchIfNot` that ends the test.
  branch: usize,
  /// Label the branch leaves the loop to.
  exit: u32,
  /// Code offset of the first instruction of the body, right
  /// after the branch.
  body_offset: u32,
}

/// An integer multiply deferred to the subtract that follows it:
/// `n - a * b` is one `MSUB`.
#[derive(Clone, Copy)]
struct PendingMsub {
  /// The product value id: the right operand of the subtract
  /// that follows.
  product: u32,
  /// Register of the left factor, read at the multiply. No
  /// instruction stands between the multiply and the subtract,
  /// so it still holds the factor there.
  lhs: Register,
  /// The right factor.
  rhs: MsubFactor,
}

/// The right factor of a deferred integer multiply.
#[derive(Clone, Copy)]
enum MsubFactor {
  /// A value in a register.
  Register(Register),
  /// A constant, which the subtract loads into a scratch
  /// register: no general register has to hold it.
  Constant(u64),
}

/// A float multiply whose `FMUL` was deferred because the
/// next instruction fuses it into an `FMADD`-family op. The
/// multiply's product is single-use and consumed by the
/// immediately-following float add/sub, so emitting the bare
/// `FMUL` would be redundant work the fused instruction folds
/// into one rounding step. Carried from the multiply to the
/// next instruction in a single linear pass.
#[derive(Clone, Copy)]
struct PendingFma {
  /// Instruction index of the deferred multiply. The fuse only
  /// fires at `mul_idx + 1`; any other index drops the pending
  /// state and emits the multiply as a fallback.
  mul_idx: usize,
  /// The product value id — must match an operand of the next
  /// add/sub for the fuse to apply.
  product: u32,
  /// The multiply's destination value id. Registers are
  /// re-resolved through `alloc_fp_reg` at emit time (not
  /// cached) so an intervening spill / reload that remaps a
  /// value to a different physical register is honored.
  dst: ValueId,
  /// Left multiplicand value id `Dn`.
  mul_lhs: ValueId,
  /// Right multiplicand value id `Dm`.
  mul_rhs: ValueId,
}

/// A divide / remainder by a compile-time-constant divisor,
/// lowered to a shift or magic-number multiply instead of a
/// hardware divide. Groups the four inputs the lowering needs
/// (past the bare-argument limit).
#[derive(Clone, Copy)]
/// A comparison's boolean destination, handed to
/// `finish_compare` after the flags-setting instruction emits.
struct BoolDest {
  /// The comparison's dst ValueId (raw).
  dst: u32,
  /// The dst's allocated register, written only when the
  /// boolean materializes.
  reg: Register,
  /// Condition code the comparison selects on.
  cond: u8,
  /// The comparison's instruction index (the fusion peek looks
  /// at `idx + 1`).
  idx: usize,
}

struct ConstDivide {
  /// Register that receives the quotient.
  quo: Register,
  /// Register holding the dividend — must sit outside the
  /// X16/X17 scratch pair the sequence clobbers.
  dividend: Register,
  /// The non-zero constant divisor.
  divisor: u64,
  /// Whether the operands are an unsigned integer type.
  is_unsigned: bool,
}

/// Per-slot vtable patch — `slot_offset` is the byte
/// offset INSIDE the vtable blob identified by
/// `vtable_sym`; `method_key` is the (name, owning_pack)
/// pair `self.functions` keys by.
#[derive(Clone, Copy)]
struct VtableSlotFixup {
  vtable_sym: Symbol,
  slot_offset: u32,
  method_key: (Symbol, Option<Symbol>),
}

// Runtime dylib symbols: every `#render` program emits calls
// into the UI surface of `libzo_runtime.dylib`. Names match
// the `#[no_mangle]` exports of `zo-runtime-native::ffi`
// (the crate the runtime's `ui` feature re-exports;
// Mach-O leading-underscore convention).
//
// These symbols route to the same staged runtime dylib as
// every other `_zo_*` import (`@executable_path/` rewrites
// to `@loader_path/deps/libzo_runtime.dylib` in the
// linker). Folding them into the one runtime entry — rather
// than a parallel absolute-path `libzo_runtime_native`
// reference — lets the compiler stage a single relocatable
// dylib and makes the lean-vs-full choice authoritative:
// importing any of these is exactly what flips the linker
// to `RuntimeKind::Full`.
const RUNTIME_DYLIB_FILE: &str = "@executable_path/libzo_runtime.dylib";
const SYM_RUN: &str = "_zo_run_native";
// The webview entry: same ABI as `_zo_run_native`, but drives the wry
// webview instead of eframe. Selected over `SYM_RUN` when the program
// is built for the webview target.
const SYM_RUN_WEB: &str = "_zo_run_web";
const SYM_STATE_INIT: &str = "_zo_state_init";
const SYM_STATE_GET: &str = "_zo_state_get";
const SYM_STATE_SET: &str = "_zo_state_set";
// Str-typed reactive slots route through a separate
// `Vec<Vec<u8>>` (length-prefixed copies) — the i64 STATE
// can't hold a string value.
const SYM_STATE_GET_STR: &str = "_zo_state_get_str";
const SYM_STATE_SET_STR: &str = "_zo_state_set_str";
// Reactive `[]str` arrays (a list binding's `items_var`) live in
// the runtime's `ARR_STATE`; `arr.push(x)` lowers to this.
const SYM_STATE_ARR_PUSH: &str = "_zo_state_arr_push";
const SYM_STATE_ARR_SET: &str = "_zo_state_arr_set";
// Drop an element from a reactive `[]str` slot — `xs.remove(i)`.
const SYM_STATE_ARR_REMOVE: &str = "_zo_state_arr_remove";
// Reactive `[]Struct` lists (struct rows) — `arr.push(Struct{…})`
// lowers to a `row_begin` / per-field `row_field` / `row_end`
// sequence into the runtime's `ARR_ROWS_STATE`.
const SYM_STATE_ARR_ROW_BEGIN: &str = "_zo_state_arr_row_begin";
const SYM_STATE_ARR_ROW_FIELD: &str = "_zo_state_arr_row_field";
const SYM_STATE_ARR_ROW_FIELD_INT: &str = "_zo_state_arr_row_field_int";
const SYM_STATE_ARR_ROW_FIELD_BOOL: &str = "_zo_state_arr_row_field_bool";
const SYM_STATE_ARR_ROW_FIELD_FLOAT: &str = "_zo_state_arr_row_field_float";
const SYM_STATE_ARR_ROW_FIELD_CHAR: &str = "_zo_state_arr_row_field_char";
const SYM_STATE_ARR_ROW_END: &str = "_zo_state_arr_row_end";
// `todos[i].field` read/write on a reactive `[]Struct` cell, via the
// runtime row store (the element has no heap home).
const SYM_STATE_ARR_ROW_FIELD_GET: &str = "_zo_state_arr_row_field_get";
const SYM_STATE_ARR_ROW_FIELD_SET_INT: &str = "_zo_state_arr_row_field_set_int";
const SYM_STATE_ARR_ROW_FIELD_SET_BOOL: &str =
  "_zo_state_arr_row_field_set_bool";
const SYM_STATE_ARR_ROW_FIELD_SET_FLOAT: &str =
  "_zo_state_arr_row_field_set_float";
const SYM_STATE_ARR_ROW_FIELD_SET_CHAR: &str =
  "_zo_state_arr_row_field_set_char";
const SYM_STATE_ARR_ROW_FIELD_SET_STR: &str = "_zo_state_arr_row_field_set_str";
// Drop a row from a reactive `[]Struct` slot — `todos.remove(i)`.
const SYM_STATE_ARR_ROW_REMOVE: &str = "_zo_state_arr_row_remove";
// Row count of a reactive `[]Struct` slot — `todos.len` in a handler.
const SYM_STATE_ARR_ROWS_LEN: &str = "_zo_state_arr_rows_len";
// Element count of a reactive `[]str` slot — `xs.len` in a handler.
const SYM_STATE_ARR_LEN: &str = "_zo_state_arr_len";

/// The runtime store backing a reactive list slot. `[]Struct` rows
/// live in `ARR_ROWS_STATE`, `[]str` items in `ARR_STATE`, and every
/// list-op FFI comes as a per-store pair. Symbol selection lives here
/// so each op dispatches through one decision point — an op picking
/// its symbol ad hoc can read the wrong (empty) store and silently
/// no-op.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReactiveStore {
  /// `ARR_ROWS_STATE` — serialized `[]Struct` rows.
  Rows,
  /// `ARR_STATE` — plain `[]str` items.
  Strs,
}

impl ReactiveStore {
  /// The count-items FFI for this store.
  fn len_sym(self) -> &'static str {
    match self {
      Self::Rows => SYM_STATE_ARR_ROWS_LEN,
      Self::Strs => SYM_STATE_ARR_LEN,
    }
  }

  /// The remove-at-index FFI for this store.
  fn remove_sym(self) -> &'static str {
    match self {
      Self::Rows => SYM_STATE_ARR_ROW_REMOVE,
      Self::Strs => SYM_STATE_ARR_REMOVE,
    }
  }
}
// Struct-typed reactive slots (`mut S` mutated via a `mut self`
// method) live in `STRUCT_STATE`. The get returns the slot's address
// (the method's receiver); the set seeds the bytes from a by-value
// (<= 8 byte) struct register.
const SYM_STATE_GET_STRUCT: &str = "_zo_state_get_struct";
const SYM_STATE_SET_STRUCT: &str = "_zo_state_set_struct";
const SYM_STATE_STAGE_STRUCT: &str = "_zo_state_stage_struct";
// The list row currently dispatching — read by a per-row handler's
// captured map index (`fn(t, i) => … todos[i] …`); `-1` outside a
// per-row event. The platform sets it from the firing widget id.
const SYM_EVENT_ROW: &str = "_zo_event_row";

/// Synthetic-symbol base for per-list item-recipe blobs embedded
/// in `template_data`. Sits below the enum-synthetic base
/// (`0xE000_0000`) and above any interned / template symbol, so a
/// recipe symbol never collides. Each list binding mints the next
/// id via `next_recipe_blob`.
const RECIPE_BLOB_SYM_BASE: u32 = 0xD000_0000;

/// One tier-2 conditional region, ready to emit into the
/// `ZoRuntimeContext`'s `ConditionalBindingAbi` array. `payload_sym`
/// keys the postcard `ConditionalPayload` blob in `template_data`.
struct ConditionalBindingEntry {
  /// Region start of the inline (initially-active) branch.
  cmd_idx: u32,
  /// Inline branch length.
  len: u32,
  /// Reactive `bool` slot the condition reads.
  slot: u32,
  /// Symbol of the embedded payload blob.
  payload_sym: Symbol,
  /// Byte length of the payload blob.
  payload_len: u32,
}

/// One reactive list binding, ready to emit into the
/// `ZoRuntimeContext`'s `ListBindingAbi` array. `recipe_sym` keys the
/// postcard item recipe in `template_data`.
struct ListBindingEntry {
  /// Index of the placeholder `Text` command the rendered list
  /// items replace.
  cmd_idx: u32,
  /// Reactive array slot whose elements drive the list.
  items_slot: u32,
  /// Symbol of the embedded item-recipe blob.
  recipe_sym: Symbol,
  /// Byte length of the recipe blob.
  recipe_len: u32,
}

/// One reactive computed `{expr}` binding, ready to emit into the
/// `ZoRuntimeContext`'s `ComputedBindingAbi` array. `closure` is the
/// `__interp_N` recompute function (ADR target); `deps_sym` keys the
/// postcard `Vec<u32>` dep-slots blob in `template_data`.
struct ComputedBindingEntry {
  /// Index of the placeholder `Text` command the result fills.
  cmd_idx: u32,
  /// Symbol of the `__interp_N` recompute closure.
  closure: Symbol,
  /// Symbol of the embedded dep-slots blob.
  deps_sym: Symbol,
  /// Byte length of the dep-slots blob.
  deps_len: u32,
}

/// A virtual reactive `[]Struct` element — the codegen-side handle a
/// `todos[i]` on a reactive list produces in place of a heap address.
/// The following `TupleIndex` / `FieldStore` reads / writes a field
/// through the row-field FFIs using the slot and the spilled row index.
#[derive(Clone, Copy)]
struct ReactiveElem {
  /// The reactive list's runtime slot.
  slot: u32,
  /// Frame offset (from `sp`) of the spilled row index — spilled
  /// because the field-access FFI clobbers the caller-saved bank.
  row_off: u32,
}

/// Lower a list binding's per-item recipe to a `UiCommand`
/// sub-stream the runtime walks once per array element. The item
/// value placeholder (`TextFromItem`) becomes a sentinel `Text`
/// the runtime substitutes; everything else maps one-to-one.
fn convert_list_recipe(recipe: &[ListItemCmd]) -> Vec<UiCommand> {
  recipe
    .iter()
    .map(|step| match step {
      ListItemCmd::Element { tag, attrs } => UiCommand::Element {
        tag: tag.clone(),
        attrs: attrs.clone(),
        self_closing: false,
      },
      ListItemCmd::EndElement => UiCommand::EndElement,
      ListItemCmd::Text(text) => UiCommand::Text(text.clone()),
      ListItemCmd::TextFromItem => {
        UiCommand::Text(LIST_ITEM_SENTINEL.to_string())
      }
      ListItemCmd::TextFromItemField { field } => {
        UiCommand::Text(zo_ui_protocol::list_item_field_sentinel(*field))
      }
      // The base widget id is per-row-unique-ized by `render_list`.
      ListItemCmd::Event {
        event_kind,
        handler,
      } => UiCommand::Event {
        widget_id: handler.clone(),
        event_kind: *event_kind,
        handler: handler.clone(),
      },
    })
    .collect()
}

/// Synthetic-symbol base for the per-template event
/// dispatcher (`_zo_dispatch_N`). Paired 1:1 with
/// `TEMPLATE_SYMBOL_OFFSET` — given template
/// `ValueId(id)`, its dispatcher's `Symbol` is
/// `Symbol(id + TEMPLATE_DISPATCHER_SYMBOL_OFFSET)`.
pub(super) const TEMPLATE_DISPATCHER_SYMBOL_OFFSET: u32 = 0x2000;

// --- Branch Fixup Masks ---
const BL_OPCODE: u32 = 0x94000000;
const B_FIXUP_MASK: u32 = 0xFC000000;
const B_FIXUP_OPCODE: u32 = 0x14000000;
const CBZ_FIXUP_MASK: u32 = 0x7E000000;
const CBZ_FIXUP_OPCODE: u32 = 0x34000000;
/// B.cond: 0101_0100 imm19 0 cond. Bit 4 and bit 24's opcode
/// block distinguish it from CBZ/B in the fixup resolver.
const BCOND_FIXUP_MASK: u32 = 0xFF000010;
const BCOND_FIXUP_OPCODE: u32 = 0x54000000;
const INSN_COND_MASK: u32 = 0xF;
const INSN_RD_MASK: u32 = 0x1F;
const FIXUP_IMM26_MASK: u32 = 0x3FFFFFF;
const FIXUP_IMM19_MASK: u32 = 0x7FFFF;
/// Reach of a conditional branch, in instructions either way.
const IMM19_REACH: i32 = 1 << 18;
/// Reach of an unconditional branch, in instructions either way.
const IMM26_REACH: i32 = 1 << 25;

/// Fill the address placeholder at `site` with the address of the
/// byte `target` of the code blob. Both are offsets in the blob,
/// which starts `TEXT_START_IN_PAGE` bytes into a page.
fn patch_text_address(code: &mut [u8], site: u32, target: u32) {
  patch_page_address(
    code,
    TextAddress {
      offset: site,
      page_offset: TEXT_START_IN_PAGE,
    },
    TextAddress {
      offset: target,
      page_offset: TEXT_START_IN_PAGE,
    },
  );
}

// --- Hello World ---
const HELLO_STR_OFFSET: i32 = 0x18;
const HELLO_STR_LEN: u16 = 14;
const CFA_FP_REG: u8 = 31;

// Mach-O constants (`PAGE_MASK`, dylib ordinals,
// `ZO_RUNTIME_SYMBOL_PREFIX`, `DATA_SEGMENT_INDEX`,
// `TEXT_SECTION_BASE`, `CODE_OFFSET`) live in
// `zo-writer-macho` — both this crate and `zo-linker`
// share them.

// --- Libm Functions ---

/// Maps a zo function name to its C library symbol.
/// Resolve a `pub ffi` zo name to its C symbol for the
/// linker. `link_name` from a `%% link_name = "X".`
/// attribute wins; otherwise the zo name takes the
/// platform leading underscore. Emitted verbatim into
/// `BL <c_sym>`.
fn c_sym_for(
  interner: &Interner,
  zo_name: Symbol,
  link_name: Option<Symbol>,
) -> String {
  match link_name {
    Some(ln) => format!("_{}", interner.get(ln)),
    None => format!("_{}", interner.get(zo_name)),
  }
}

fn libm_c_symbol(name: &str) -> String {
  format!("_{name}")
}

/// Returns the number of float arguments a libm function
/// takes. All return a single f64 in D0.
fn libm_arg_count(name: &str) -> usize {
  match name {
    "pow" => 2,
    _ => 1,
  }
}

/// Whether the `Insn::Call` dispatch lowers `name` as a
/// runtime container operation, overriding its (empty) SIR
/// body. These `::`-mangled std methods (`Vec::push`,
/// `HashMap::insert`, `arr_int::sort`, …) are declared as
/// user `fun`s with placeholder bodies, so codegen must keep
/// replacing them by name even though they are UserDefined.
/// A plain user function never carries a `::`-mangled name,
/// so it can never be mistaken for one of these.
fn is_runtime_dispatched_name(name: &str) -> bool {
  name.starts_with("Vec::")
    || name.starts_with("HashMap::")
    || name.starts_with("HashSet::")
    || name.starts_with("arr_int::")
}

/// Index newtype: position in the SIR instruction stream.
/// Reserves `u32::MAX` as the absent sentinel so a
/// `DenseMap<ValueId, InsnIdx>` can store it directly with
/// no `Option` overhead.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct InsnIdx(u32);

impl Sentinel for InsnIdx {
  const ABSENT: InsnIdx = InsnIdx(u32::MAX);
}

/// Represents the [`ARM64Gen`] code generation instance.
pub struct ARM64Gen<'a> {
  /// The [`ARM64Emitter`].
  pub(super) emitter: ARM64Emitter,
  /// String interner for resolving symbols.
  interner: &'a Interner,
  /// Function labels (name -> code offset).
  pub(super) functions: HashMap<(Symbol, Option<Symbol>), u32>,
  /// String data to emit at end. Iteration is in
  /// registration order — the linker depends on this for
  /// stable string-table layout.
  string_data: Vec<(Symbol, Vec<u8>)>,
  /// Membership shadow of `string_data` for O(1) "is this
  /// symbol already registered?" checks. Replaces the
  /// `string_data.iter().any(|(s, _)| *s == sym)` linear
  /// scan that recurred at every enum/bool/runtime-msg
  /// registration site.
  ///
  /// `HashSet`, NOT `DenseSet` — the codegen mints
  /// synthetic symbols from `ENUM_SYNTHETIC_SYM_BASE`
  /// (`0xE000_0000`) so the symbol space is sparse, not
  /// dense. A `DenseSet` would grow its bitset to ~58M
  /// words (~462 MB) on the first synthetic insert.
  string_data_seen: HashSet<Symbol>,
  /// Current function context.
  current_function: Option<Symbol>,
  /// Fixups for string references (position in code -> symbol).
  pub(super) string_fixups: Vec<(u32, Symbol)>,
  /// ADR fixups that load the address of a user
  /// function — used by `TaskSpawn` to pass the
  /// callee's function pointer to the runtime's
  /// `_zo_task_spawn(callee)` ABI. Resolved in the
  /// same post-pass as string fixups, indexing
  /// `self.functions` for the callee's code offset.
  function_addr_fixups: Vec<(u32, (Symbol, Option<Symbol>))>,
  /// Per-vtable raw bytes; populated by `emit_vtables`
  /// after every FunDef has been laid out.
  vtable_data: Vec<(Symbol, Vec<u8>)>,
  /// Per-slot patches — finalize writes each slot with
  /// `method_addr − vtable_addr`.
  vtable_fixups: Vec<VtableSlotFixup>,
  /// Code-side ADR loaders for vtable addresses,
  /// resolved at link time.
  vtable_addr_fixups: Vec<(u32, Symbol)>,
  /// Abstract definitions threaded from the executor.
  abstract_defs: HashMap<Symbol, AbstractDef>,
  /// `(Abstract, ConcreteType) → AbstractImpl` threaded
  /// from the executor.
  abstract_impls: HashMap<(Symbol, Symbol), AbstractImpl>,
  /// Template data sections (symbol -> data).
  pub(super) template_data: Vec<(Symbol, Vec<u8>)>,
  /// Per-template list of event-handler function names
  /// (e.g. `"__closure_0"`), in declaration order. Stored
  /// as strings — the interner is held immutably so we
  /// can't intern fresh symbols at template-handling time.
  /// `generate_template_dispatchers` resolves each string
  /// to a `Symbol` by scanning `self.functions`, whose
  /// keys were interned by the executor. The position of
  /// a handler in this list IS the `u32` widget-handler
  /// ID that the runtime passes to
  /// `ctx.handle_event(idx, kind)`.
  pub(super) template_handlers: HashMap<ValueId, Vec<String>>,
  /// Reactive state assignment: each `mut` symbol that
  /// appears in any `Template.bindings.text` gets a unique
  /// `u32` slot id. Closures load/store reactive variables
  /// through `zo_state_get(slot)` / `zo_state_set(slot,
  /// value)` calls into the runtime dylib instead of
  /// reading/writing stack frames — that way the runtime
  /// owns the state buffer and the renderer can refresh
  /// `Text` bindings after every event dispatch without
  /// crossing the ABI.
  reactive_slots: HashMap<Symbol, u32>,
  /// Per-template list of `(cmd_idx, slot_id, slot_kind)`
  /// triples to pass into the `text_bindings` array of
  /// the `ZoRuntimeContext` at `#render` time. The [`SlotKind`]
  /// tells the runtime how to format the cell (int / str /
  /// float bits). Built by the same pre-pass that populates
  /// `reactive_slots`.
  template_text_bindings: HashMap<ValueId, Vec<(u32, u32, SlotKind)>>,
  /// Reactive `[]str` array slots — a list binding's `items_var`.
  /// `arr.push` on these lowers to `_zo_state_arr_push` (into the
  /// runtime's `ARR_STATE`) instead of the local realloc path,
  /// and scalar-state Load/Store skip them.
  reactive_arr_slots: HashSet<Symbol>,
  /// The subset of `reactive_arr_slots` whose elements are structs,
  /// so their rows live in `ARR_ROWS_STATE`. `remove` / `len` on
  /// these route to the row-store FFIs (`_zo_state_arr_row_remove`
  /// / `_zo_state_arr_rows_len`); the rest use the string-store ones.
  reactive_row_slots: HashSet<Symbol>,
  /// Virtual reactive `[]Struct` elements, keyed by the `ArrayIndex`
  /// `dst` value id. A `todos[i]` on a reactive list has no heap
  /// element — the row lives in the runtime store — so its
  /// `ArrayIndex` records the slot + the stack offset holding the
  /// spilled row index, and the following `TupleIndex` / `FieldStore`
  /// read / write a field through the row-field FFIs. Cleared per
  /// function.
  reactive_elem: HashMap<u32, ReactiveElem>,
  /// Element count of each `Insn::ArrayLiteral`, keyed by its `dst`
  /// value id. Lets a reactive list's non-empty initialiser seed the
  /// runtime cell by unrolling one push per element at the store.
  array_literal_lens: HashMap<u32, u32>,
  /// Per-template list bindings to emit into the
  /// `ZoRuntimeContext`'s `ListBindingAbi` array at `#render`.
  /// Built by the same pre-pass that populates `reactive_slots`.
  template_list_bindings: HashMap<ValueId, Vec<ListBindingEntry>>,
  /// Per-template tier-2 conditional regions, emitted into the
  /// `ZoRuntimeContext` at `#render`. Built by the same pre-pass.
  template_conditional_bindings: HashMap<ValueId, Vec<ConditionalBindingEntry>>,
  /// Per-template computed `{expr}` bindings, emitted into the
  /// `ZoRuntimeContext`'s `ComputedBindingAbi` array at `#render`.
  /// Built by the same pre-pass.
  template_computed_bindings: HashMap<ValueId, Vec<ComputedBindingEntry>>,
  /// Per-template attribute bindings — `(cmd_idx, attr_idx,
  /// slot, slot_kind)` — to emit into the `ZoRuntimeContext`'s
  /// `AttrBindingAbi` array. The [`SlotKind`] tells the runtime
  /// how to format the cell (int / str / float bits). The runtime
  /// re-applies each on every event so e.g. `input_val = ""`
  /// clears the input.
  template_attr_bindings: HashMap<ValueId, Vec<(u32, u32, u32, SlotKind)>>,
  /// Monotonic counter minting each item-recipe blob's symbol
  /// (`RECIPE_BLOB_SYM_BASE + n`).
  next_recipe_blob: u32,
  /// Set of `FunDef` indices whose body touches a
  /// reactive `mut`. Codegen inserts `bl _zo_state_get` /
  /// `bl _zo_state_set` (and `bl _zo_state_init` for the
  /// program's `main`) for those operations — but the
  /// allocator's `info.has_calls` is computed from
  /// explicit `Insn::Call`s only, so a function whose
  /// only calls are reactive helpers would otherwise get
  /// a leaf-fn prologue (no FP/LR save, no caller-save
  /// reserve), the inserted `bl` then clobbering `X30`
  /// and spilling into someone else's frame. Pre-pass
  /// promotes those functions to non-leaf so the
  /// prologue/epilogue reserve the right area.
  fns_needing_calls: HashSet<InsnIdx>,
  /// Whether we have templates that need the entry point.
  pub has_templates: bool,
  /// The label offsets: label_id → byte offset in code.
  labels: HashMap<u32, u32>,
  /// The branch fixups: (code_offset, target_label_id).
  branch_fixups: Vec<(u32, u32)>,
  /// The label most recently placed, with its instruction index.
  last_label: Option<(u32, usize)>,
  /// The test of each loop of the current function that can be
  /// emitted again at the bottom, by the loop's label.
  loop_tests: HashMap<u32, LoopTest>,
  /// Emit each conditional branch to a label as its inverse
  /// skipping an unconditional branch, which reaches 128 MiB
  /// where the conditional one reaches 1 MiB.
  far_branches: bool,
  /// Set by `generate` when a conditional branch could not reach
  /// its label: the output is unusable and the program has to be
  /// generated again with `far_branches`.
  needs_far_branches: bool,
  /// Register allocation result.
  reg_alloc: Option<RegAlloc>,
  /// Per-insn offset into `reg_alloc.spill_ops` (sorted
  /// by `insn_idx`). `spill_offsets[i]` is the index of
  /// the first spill_op whose `insn_idx == i`;
  /// `spill_offsets[i+1] - spill_offsets[i]` is the
  /// per-insn bucket size. Length = `num_insns + 1`.
  /// Built once in `generate()` after the regalloc
  /// runs. Replaces a per-insn linear filter over the
  /// whole spill-ops Vec — O(insns × spills) became
  /// O(insns + spills).
  spill_offsets: Vec<u32>,
  /// Flat-map fallback for GP register lookups.
  reload_overrides: HashMap<(u32, u32), u8>,
  /// Flat-map fallback for FP register lookups.
  fp_reload_overrides: HashMap<(u32, u32), u8>,
  /// Current function's start index into SIR instructions.
  current_fn_start: Option<usize>,
  /// Current instruction index during emission — drives
  /// per-instruction register lookups.
  current_emit_idx: usize,
  /// Operand use-count per value id for the current function:
  /// how many instructions read a value as an operand (the
  /// definition itself is not counted). Drives the FMA fuse's
  /// single-use test — a float product folded into an
  /// `FMADD`-family op must be dead after the consuming add /
  /// sub. Rebuilt per function in `enter_function`.
  fma_operand_uses: HashMap<u32, u32>,
  /// A deferred float multiply awaiting its fusing add / sub.
  /// `Some` only between the multiply and the next instruction.
  pending_fma: Option<PendingFma>,
  /// A deferred integer multiply awaiting the subtract that
  /// reads its product. `Some` only between the two.
  pending_msub: Option<PendingMsub>,
  /// Mutable variable stack slots: name → offset from SP.
  mutable_slots: HashMap<u32, u32>,
  /// Register-promotion plan for the current function:
  /// scalar locals lifted from stack slots into dedicated
  /// callee-saved registers (x19..x28). Rebuilt per FunDef
  /// in `enter_function`. Consulted at every `Insn::Store`
  /// and `Insn::Load { LoadSource::Local }` so a promoted
  /// local's read/write is a register move instead of stack
  /// memory traffic. See `promotion.rs`.
  promotion: Promotion,
  /// Whether this function prints an aggregate. The printer
  /// keeps its cursor in x19..x22, which the caller owns, so
  /// such a function saves them on entry and restores them on
  /// return. Rebuilt per FunDef in `enter_function`.
  prints_aggregate: bool,
  /// SSA values whose register IS a promotion register: a
  /// `Load { LoadSource::Local(promoted) }` binds its `dst`
  /// here instead of emitting a memory load, so downstream
  /// `BinOp` / `Call` operands read the callee-saved register
  /// directly. Cleared per FunDef. Keyed by `ValueId.0`.
  promo_value_reg: HashMap<u32, Register>,
  /// Parameter index → promotion register, for `mut`
  /// parameters whose symbol was promoted. The executor
  /// lowers a parameter read as either `LoadSource::Local`
  /// (handled via `promotion`) or `LoadSource::Param(idx)`,
  /// and BOTH forms appear for a `mut` param that is also
  /// reassigned (`while n > 1 { n = n / 2 }`). Without this,
  /// the `Param(idx)` reads would still come from the stale
  /// home slot while the `Store` writes the register — the
  /// loop would never see the update and spin forever.
  /// Cleared per FunDef.
  param_promo_reg: HashMap<u32, Register>,
  /// FP analogue of `promo_value_reg`: SSA values bound to a
  /// promoted `float` local's callee-saved d-register, read by
  /// `alloc_fp_reg`. Cleared per FunDef. Keyed by `ValueId.0`.
  promo_value_fp_reg: HashMap<u32, FpRegister>,
  /// FP analogue of `param_promo_reg`: parameter index → the
  /// d-register a promoted `mut` float parameter lives in.
  /// Cleared per FunDef.
  param_promo_fp_reg: HashMap<u32, FpRegister>,
  /// Armed by a comparison whose SOLE consumer is the next
  /// `BranchIfNot`: `(cond ValueId, condition code)`. The flags
  /// are still set when the branch emits (nothing between them
  /// touches NZCV — spill LDR/STRs don't), so the branch takes
  /// the INVERTED code directly and the 0/1 materialization
  /// never emits.
  fused_branch_cond: Option<(u32, u8)>,
  /// Per-function use count per ValueId — the single-use test
  /// behind compare/branch fusion. Rebuilt by `enter_function`.
  value_use_counts: HashMap<u32, u32>,
  /// Integer constants whose every use is an operand an
  /// instruction encodes as an immediate. No register ever holds
  /// one, so its `mov` is not emitted. Rebuilt by
  /// `enter_function`.
  immediate_consts: HashSet<u32>,
  /// Which 32-bit results skip their extension, and which loads
  /// of a local extend in their place. Rebuilt by
  /// `enter_function`.
  low_words: LowWords,
  /// ValueIds produced by `Load { Param(k) }` → k. Lets the
  /// `TupleIndex` arm recognize a parameter-rooted field read
  /// and alias it to its promoted field-pointer register.
  param_root_vids: HashMap<u32, u32>,
  /// Inline-storage `[N]T` variables: name → SP-relative
  /// offset of the array block's first byte. The block
  /// holds `[len:8][cap:8][e0:8]...[eN:8]`. `Insn::Store`
  /// memcopies into the block; `Insn::Load` returns the
  /// block's address. Without this, fixed-array
  /// reassignment (`row = next` for `[N]T`) was a pointer
  /// alias — both names ended up referring to the same
  /// underlying literal block, so writes through one
  /// were visible through the other.
  array_var_blocks: HashMap<u32, u32>,
  /// Parameter spill slots: param_index → offset from SP.
  param_slots: HashMap<u32, u32>,
  /// Parameter spill slots keyed by the parameter's symbol.
  /// Mirrors `param_slots` but indexed by the name the SIR
  /// uses in `Insn::Load { src: LoadSource::Local(sym) }`.
  /// Required because the executor sometimes lowers an
  /// immutable parameter read as `LoadSource::Local(sym)`
  /// (rather than `LoadSource::Param(idx)`) — without this
  /// map the codegen would emit no LDR at all, leaving the
  /// destination register holding whatever the caller left
  /// behind (e.g. a stale arg from a previous call).
  param_sym_slots: HashMap<u32, (u32, bool)>,
  /// Base offset for caller-save spill area.
  caller_save_base: u32,
  /// Bytes reserved in the current frame for blanket
  /// caller-save spills and overflow-arg staging. Computed
  /// once per function in `enter_function`. Zero for leaf-ish
  /// functions whose only calls are pure zo→zo user calls
  /// (those rely on the register allocator's precise per-call
  /// spill, so the flat X1..X15 blanket is pure waste). See
  /// `compute_caller_save_reserve`.
  caller_save_reserve: u32,
  /// Next mutable variable slot.
  next_mut_slot: u32,
  /// Base offset for struct allocations in the frame.
  struct_base: u32,
  /// Offset from SP of the 16-byte channel-op scratch
  /// slot. `ChannelSend` stores the value here before
  /// the call reads it by pointer; `ChannelRecv`
  /// reserves it for the runtime's output write which
  /// is then loaded into the destination register.
  chan_scratch_base: u32,
  /// Scratch slots `Insn::ArrayPush` saves into around its
  /// realloc / heap-clone BLs. Lives past every struct slot
  /// so a saved `val_reg` pointing into a struct can't alias
  /// the struct's bytes.
  array_push_scratch_base: u32,
  string_format_scratch_base: u32,
  /// Offset from SP of the promoted-register save area —
  /// the top-of-frame region holding the caller's x19..x28
  /// while this function uses them for promoted locals. The
  /// prologue stores each claimed register here; every
  /// return path restores from here before the `add sp`.
  promo_save_base: u32,
  /// Offset from SP of the promoted-FP-register save area,
  /// holding the caller's d8..d15 while this function uses them
  /// for promoted `float` locals. Laid directly above
  /// `promo_save_base`; the prologue stores each claimed
  /// d-register here and every return path restores it.
  promo_save_fp_base: u32,
  /// Offset from SP of the select-wait scratch area.
  /// Layout: `nchans * 8` bytes of `*mut ZoChan`
  /// pointers immediately followed by an `elem_sz`
  /// output buffer that `_zo_select_wait` writes the
  /// received value into. Sized at allocation time
  /// via `FunctionInfo::select_scratch_size`.
  select_scratch_base: u32,
  /// Next struct slot offset (relative to struct_base).
  next_struct_slot: u32,
  /// Offset (relative to SP) of the shared IO read
  /// buffer for the current function. `None` until the
  /// first `read_file` / `readln` / `read` allocates it;
  /// reused by every subsequent IO read in the function.
  /// Reset at each `FunDef`.
  io_shared_buf_offset: Option<u32>,
  /// Functions that return structs:
  /// `(name, owning_pack) -> field count`.
  struct_return_fns: HashMap<FnKey, u32>,
  /// Per-variant substituted struct payload fields, for
  /// enum-returning functions. Indexed by discriminant.
  /// Read in the enum-deep-copy block to override the
  /// (still-generic) enum-type variant fields with the
  /// actual struct payload types at this call site.
  enum_payload_struct_fields: EnumPayloadFields,
  /// `(name, owning_pack)` of every `FunctionKind::UserDefined`
  /// function. A user function whose bare name matches a core
  /// intrinsic (a user `check` shadowing `assert::check`) must
  /// call its own body, not the intrinsic — so the `Insn::Call`
  /// dispatch consults this by the authoritative pack-qualified
  /// identity before the name-only intrinsic arms.
  user_fn_keys: HashSet<FnKey>,
  /// Set when the last emitted instruction was a math
  /// intrinsic (FSQRT, FRINT*). Result is in D0.
  last_was_math_intrinsic: bool,
  /// External C functions used (ordered, no duplicates).
  /// Each entry is the C symbol name (e.g. "_pow", "_malloc").
  /// Iteration order is preserved — the GOT layout depends
  /// on it.
  extern_used: Vec<String>,
  /// Membership shadow of `extern_used` for O(1) "did we
  /// already register this stub?" checks. C symbol names
  /// are interned `&'static str` (or owned heap strings),
  /// not dense u32 ids — so we use a hash set, not a
  /// `DenseSet`. This is the one place where the small
  /// HashSet really is the right call.
  extern_used_set: HashSet<String>,
  /// Code offsets of stubs for each external function.
  /// Populated after all user code is emitted.
  extern_stub_offsets: HashMap<String, u32>,
  /// BL fixups: (code_offset, c_symbol_name).
  /// Patched in assemble() to point at stubs.
  extern_fixups: Vec<(u32, String)>,
  /// Forward-reference call fixups: (code_offset, func_name).
  /// Used when a Call references a function (e.g., closure)
  /// that appears later in the SIR stream. Patched after
  /// all instructions are translated.
  call_fixups: Vec<(u32, (Symbol, Option<Symbol>))>,
  /// Enum metadata keyed by `TyId.0`, populated on each
  /// `Insn::EnumDef`. Drives the pretty-printer in
  /// `emit_enum_write` so `show(Loot::Gold(50))` can produce
  /// `Loot::Gold(...)` instead of leaking a raw pointer.
  enum_metas: HashMap<u32, EnumMeta>,
  /// Counter for synthetic string symbols used by the enum
  /// pretty-printer. Starts at `ENUM_SYNTHETIC_SYM_BASE` to
  /// stay out of the interner's dynamic symbol range. Same
  /// pattern `emit_bool_and_write` already uses.
  next_enum_sym: u32,
  /// ValueId → TyId for O(1) type detection in showln.
  /// Populated during translate_insn for every value-producing
  /// instruction. Replaces the fragile find_producing_insn
  /// backward search.
  value_types: HashMap<u32, TyId>,
  /// Struct element type of a `Vec` access, keyed by the
  /// call's `ValueId`. Cloned from `Sir::vec_elem_tys`; see
  /// it for why the side channel exists.
  vec_elem_tys: HashMap<u32, TyId>,
  /// Display base of an int literal, keyed by the literal's
  /// `ValueId.0`. Cloned from `Sir::int_bases`. SPARSE: only
  /// non-decimal `b#`/`o#`/`x#` literals get an entry; absence
  /// means `Base::Decimal`. Drives the radix and digit→ASCII
  /// mapping in `emit_itoa_and_write` so `showln(x#76)` prints
  /// `4c` while the stored value stays decimal `76`.
  int_bases: HashMap<u32, Base>,
  /// Per-array metadata keyed by the array's `TyId.0`.
  /// Populated by the pre-pass in `generate` from
  /// `Insn::ArrayTyDef`. Drives `emit_array_write` (uses
  /// `elem_ty`) and `Insn::ArrayLiteral`'s stack-vs-heap
  /// branch (uses `size`). Type-checker rewrites a
  /// literal's `ty_id` from `[N]T` to `[]T` when the
  /// binding annotation is dynamic, so a `size = Some(_)`
  /// hit here really does mean the literal won't be
  /// `push`ed.
  array_metas: HashMap<u32, ArrayMeta>,
  /// HashMap type → `(key_fmt, val_fmt)` `MapFmt`
  /// discriminants, keyed by the map's `TyId.0`.
  /// Populated by the same pre-pass that fills
  /// `array_metas`, but reading `Insn::MapTyDef`. Drives
  /// `emit_map_write` so `showln(m)` calls
  /// `_zo_map_show` with the right per-side scalar
  /// kinds — without it the receiver pointer falls
  /// through to `itoa` and prints as a raw address.
  map_metas: HashMap<u32, (u32, u32)>,
  /// `Vec<$T>` type → element `MapFmt` discriminant,
  /// keyed by the vec's `TyId.0`. Populated by the same
  /// pre-pass that fills `array_metas`, reading
  /// `Insn::VecTyDef`. Drives `emit_vec_write` so
  /// `showln(v)` calls `_zo_vec_show` with the right
  /// element kind — without it the receiver struct
  /// pointer routes through the generic struct printer
  /// and prints `Vec { ptr: <int> }`.
  vec_metas: HashMap<u32, u32>,
  /// `HashSet<$K>` type → key `MapFmt` discriminant,
  /// keyed by the set's `TyId.0`. Same role as
  /// `vec_metas`, reading `Insn::SetTyDef`.
  set_metas: HashMap<u32, u32>,
  /// Per-construction concrete payload types, keyed by the
  /// `EnumConstruct.dst` ValueId. Each entry pins down the
  /// variant index and the concrete `TyId` of every payload
  /// slot at that construction site. The generic `enum_metas`
  /// only sees the enum template's `Ty::Infer($T)` field
  /// types, so without this override `showln(Maybe<str>::Some)`
  /// would dispatch through `emit_itoa_and_write` and leak the
  /// str header pointer. Propagated through `Store`/`Load` via
  /// `local_enum_field_tys` so a `showln(m2)` later in the
  /// function still sees the construction-site types.
  value_enum_field_tys: HashMap<u32, (u32, Vec<TyId>)>,
  /// SP-relative offset of every `EnumConstruct` /
  /// `StructConstruct` payload, keyed by its `dst` value-id.
  /// `Insn::Return` falls back to this when the register
  /// allocator didn't assign a GP register to the composite
  /// value; without the fallback X0 holds stale data and
  /// the caller's deep-copy reads garbage.
  composite_value_slots: HashMap<ValueId, u32>,
  /// Mirror of `value_enum_field_tys` keyed by local-variable
  /// `Symbol.as_u32()`. Populated whenever an `Insn::Store`
  /// writes a value that has a `value_enum_field_tys` entry,
  /// consumed by `Insn::Load { src: LoadSource::Local(_) }`
  /// to copy the override onto the loaded SSA destination.
  local_enum_field_tys: HashMap<u32, (u32, Vec<TyId>)>,
  /// Per-construction tuple element types keyed by the
  /// `Insn::TupleLiteral.dst` SSA value-id. Tuples carry
  /// their element types only on `Ty::Tuple(TupleTyId)` in
  /// `zo-ty`, which the codegen has no handle to — so the
  /// pretty-printer pulls them out of the construction site
  /// instead. Propagated through `Store`/`Load` via
  /// `local_tuple_elem_tys`.
  value_tuple_elem_tys: HashMap<u32, Vec<TyId>>,
  /// Mirror of `value_tuple_elem_tys` keyed by local-variable
  /// `Symbol.as_u32()`. Same Store-then-Load forwarding shape
  /// as `local_enum_field_tys`.
  local_tuple_elem_tys: HashMap<u32, Vec<TyId>>,
  /// Struct metadata keyed by `TyId.0`, populated on each
  /// `Insn::StructDef`. Drives the pretty-printer in
  /// `emit_struct_write` so `showln(p)` emits
  /// `Point { x: 10, y: 20 }` instead of leaking the pointer
  /// through `itoa`.
  struct_metas: HashMap<u32, StructMeta>,
  /// Scratch buffer reused by `emit_enum_walk_from_x19`
  /// for per-variant `B` (jump-to-end) fixups. Owned by
  /// the codegen so capacity is retained across enum
  /// walks instead of reallocating a fresh `Vec` per
  /// `showln(enum)` site.
  enum_walk_done_fixups: Vec<usize>,
  /// `ValueId` → defining `InsnIdx` lookup, populated once
  /// per generate() call before instruction emission.
  /// Replaces the `for i in (0..idx).rev()` linear scan
  /// in `materialize_value_into_x16` (called per element
  /// of every aggregate literal — `[N]T`, `(t1, t2, ...)`,
  /// `Point { x, y, ... }`, `Loot::Gold(50)`). Without
  /// this, large literals were O(N²) on the SIR stream.
  /// Direct `Vec<InsnIdx>` load — no hashing.
  value_def_idx: DenseMap<ValueId, InsnIdx>,
  /// Keys inserted into `value_def_idx` since the last
  /// reset. `enter_function` resets the map per function;
  /// resetting only these keys keeps that O(entries) instead
  /// of O(max global ValueId) — `DenseMap::clear` walks its
  /// whole backing `Vec`, which the global pre-pass grows to
  /// the program's max ValueId (~2.4M slots on a 500K-line
  /// file), making a per-function full clear O(functions ×
  /// values) = O(n²).
  value_def_dirty: Vec<ValueId>,
  /// FFI signatures by symbol — populated in the pre-pass
  /// by scanning every `Insn::FunDef` whose `kind` is
  /// `FunctionKind::Intrinsic`. The `_` arm of
  /// `Insn::Call`'s dispatch looks here before falling
  /// through to the user-function path: a hit triggers
  /// the generic AAPCS path (`abi::classify` +
  /// `emit_ffi_call`).
  ffi_sigs: HashMap<Symbol, FfiSig>,
  /// `link_name` attribute payload per `pub ffi` —
  /// populated in the same pre-pass that builds
  /// `ffi_sigs`. The call-site dispatch reads it to pick
  /// the right C symbol for `BL <c_sym>`.
  ffi_link_names: HashMap<Symbol, Symbol>,
  /// Per-FFI host-resolved dylib path (`#link { macos: ...,
  /// linux: ..., windows: ... }` from the declaring pack).
  /// Built in the pre-pass; consumed by `into_link_object`
  /// so the linker can route `LC_LOAD_DYLIB` + bind
  /// ordinals from per-pack metadata instead of hardcoded
  /// symbol-name predicates.
  extern_dylib_paths: HashMap<String, String>,
  /// Read-only view of the type system needed by the
  /// classifier (struct field walks for HFA, etc.).
  /// `None` when the orchestrator didn't supply a
  /// `TyChecker` — the generic FFI fallback stays off in
  /// that case and per-symbol arms remain authoritative.
  type_view: Option<TypeViewStored<'a>>,
  /// Whether `#render` emits a call to `_zo_run_web` (wry) instead of
  /// `_zo_run_native` (eframe). The SIR is identical either way; only
  /// the runtime entry symbol differs.
  webviewing: Webviewing,
}

/// Slice-only mirror of `abi::TypeQuery`, owned by the
/// ARM64Gen so the lifetime is tied to the codegen
/// instance instead of a transient call.
#[derive(Clone, Copy)]
struct TypeViewStored<'a> {
  tys: &'a [Ty],
  ty_table: &'a TyTable,
}

/// Per-FFI signature derived from `Insn::FunDef`'s
/// `params` + `return_ty`. Kept as bare `TyId` lists so
/// the classifier can be called per call-site without
/// re-walking the SIR.
struct FfiSig {
  params: Vec<TyId>,
  return_ty: TyId,
}

/// Base for synthetic string symbols owned by the enum
/// pretty-printer. Far above `Symbol::FIRST_DYNAMIC` and the
/// interner's observed symbol ids, so it cannot collide with
/// anything the executor emits.
const ENUM_SYNTHETIC_SYM_BASE: u32 = 0xE000_0000;

/// Per-enum pretty-printer metadata. One entry per `EnumDef`
/// seen by the codegen.
struct EnumMeta {
  variants: Vec<VariantMeta>,
}

/// Per-variant pretty-printer metadata. `display_sym` owns the
/// pre-baked `"EnumName::Variant"` string in `string_data`.
/// `field_tys` carries the type of each payload field so
/// `emit_enum_write` can print actual values.
struct VariantMeta {
  discriminant: u32,
  field_tys: Vec<TyId>,
  display_sym: Symbol,
}

impl EnumMeta {
  /// Snapshot variants into the owned shape consumed by the
  /// pretty-printer walker. Owned because the walker mutates
  /// `self` while iterating, which would conflict with a live
  /// `&self.enum_metas` borrow. Callers that need to override
  /// per-construction-site payload types (generic enums) mutate
  /// the returned `Vec` before passing it to the walker.
  fn variants_view(&self) -> Vec<(u32, Symbol, Vec<TyId>)> {
    self
      .variants
      .iter()
      .map(|v| (v.discriminant, v.display_sym, v.field_tys.clone()))
      .collect()
  }
}

/// Enum payload layout: `[disc:u64][f0:u64][f1:u64]...`. Field
/// `i` lives at slot `i + ENUM_PAYLOAD_BASE_SLOT` from the
/// pointer in X19, so byte offset is
/// `(i + 1) * STACK_SLOT_SIZE`.
const ENUM_PAYLOAD_BASE_SLOT: u32 = 1;

const ENUM_OPEN_PAREN_SYM: Symbol = Symbol(0xE000_FFFC);
const ENUM_COMMA_SPACE_SYM: Symbol = Symbol(0xE000_FFFD);
const ENUM_CLOSE_PAREN_SYM: Symbol = Symbol(0xE000_FFFE);

const ARRAY_OPEN_BRACKET_SYM: Symbol = Symbol(0xE000_FFF8);
const ARRAY_CLOSE_BRACKET_SYM: Symbol = Symbol(0xE000_FFF9);

const STR_DQUOTE_SYM: Symbol = Symbol(0xE000_FFF7);

const TUPLE_OPEN_PAREN_SYM: Symbol = Symbol(0xE000_FFF6);
const TUPLE_CLOSE_PAREN_SYM: Symbol = Symbol(0xE000_FFF5);

/// `" }"` — close marker for the struct pretty-printer. Shared
/// across every struct because the trailing space + brace is
/// identical regardless of struct name.
const STRUCT_CLOSE_BRACE_SYM: Symbol = Symbol(0xE000_FFF4);

/// Per-struct pretty-printer metadata. One entry per `StructDef`
/// seen by the codegen. `header_sym` owns the pre-baked
/// `"StructName { "` string in `string_data`; each entry in
/// `fields` owns a `"field_name = "` label and the field's type
/// so `emit_struct_write` can dispatch through the field-type's
/// writer.
struct StructMeta {
  header_sym: Symbol,
  fields: Vec<StructFieldMeta>,
}

struct StructFieldMeta {
  label_sym: Symbol,
  ty_id: TyId,
}

/// Per-array metadata stored in `ARM64Gen::array_metas`.
#[derive(Clone, Copy)]
struct ArrayMeta {
  elem_ty: TyId,
  /// `Some(N)` for `[N]T` (stack-allocatable in
  /// `Insn::ArrayLiteral`), `None` for `[]T` (heap).
  size: Option<u32>,
}

impl<'a> ARM64Gen<'a> {
  /// Borrow the list of external symbols referenced by
  /// emitted `BL` placeholders — used by the Mach-O writer
  /// to register relocations and by tests to assert that
  /// concurrency insns (`ChannelCreate` → `_zo_chan_new`,
  /// etc.) lowered through the runtime-call path.
  pub fn extern_used(&self) -> &[String] {
    &self.extern_used
  }

  /// Creates a new [`ARM64Gen`] instance.
  pub fn new(interner: &'a Interner) -> Self {
    Self {
      emitter: ARM64Emitter::new(),
      interner,
      functions: HashMap::default(),
      string_data: Vec::new(),
      string_data_seen: HashSet::default(),
      current_function: None,
      string_fixups: Vec::new(),
      function_addr_fixups: Vec::new(),
      vtable_data: Vec::new(),
      vtable_fixups: Vec::new(),
      vtable_addr_fixups: Vec::new(),
      abstract_defs: HashMap::default(),
      abstract_impls: HashMap::default(),
      template_data: Vec::new(),
      template_handlers: HashMap::default(),
      reactive_slots: HashMap::default(),
      template_text_bindings: HashMap::default(),
      reactive_arr_slots: HashSet::default(),
      reactive_row_slots: HashSet::default(),
      reactive_elem: HashMap::default(),
      array_literal_lens: HashMap::default(),
      template_list_bindings: HashMap::default(),
      template_conditional_bindings: HashMap::default(),
      template_computed_bindings: HashMap::default(),
      template_attr_bindings: HashMap::default(),
      next_recipe_blob: 0,
      fns_needing_calls: HashSet::default(),
      has_templates: false,
      labels: HashMap::default(),
      branch_fixups: Vec::new(),
      last_label: None,
      loop_tests: HashMap::default(),
      far_branches: false,
      needs_far_branches: false,
      reg_alloc: None,
      spill_offsets: Vec::new(),
      reload_overrides: HashMap::default(),
      fp_reload_overrides: HashMap::default(),
      current_fn_start: None,
      current_emit_idx: 0,
      fma_operand_uses: HashMap::default(),
      pending_fma: None,
      pending_msub: None,
      mutable_slots: HashMap::default(),
      promotion: Promotion::default(),
      prints_aggregate: false,
      promo_value_reg: HashMap::default(),
      param_promo_reg: HashMap::default(),
      promo_value_fp_reg: HashMap::default(),
      param_promo_fp_reg: HashMap::default(),
      fused_branch_cond: None,
      value_use_counts: HashMap::default(),
      immediate_consts: HashSet::default(),
      low_words: LowWords::default(),
      param_root_vids: HashMap::default(),
      array_var_blocks: HashMap::default(),
      param_slots: HashMap::default(),
      param_sym_slots: HashMap::default(),
      caller_save_base: 0,
      caller_save_reserve: 0,
      next_mut_slot: 0,
      struct_base: 0,
      chan_scratch_base: 0,
      select_scratch_base: 0,
      array_push_scratch_base: 0,
      string_format_scratch_base: 0,
      promo_save_base: 0,
      promo_save_fp_base: 0,
      next_struct_slot: 0,
      io_shared_buf_offset: None,
      struct_return_fns: HashMap::default(),
      enum_payload_struct_fields: HashMap::default(),
      user_fn_keys: HashSet::default(),
      last_was_math_intrinsic: false,
      extern_used: Vec::new(),
      extern_used_set: HashSet::default(),
      extern_stub_offsets: HashMap::default(),
      extern_fixups: Vec::new(),
      call_fixups: Vec::new(),
      enum_metas: HashMap::default(),
      next_enum_sym: ENUM_SYNTHETIC_SYM_BASE,
      value_types: HashMap::default(),
      vec_elem_tys: HashMap::default(),
      int_bases: HashMap::default(),
      array_metas: HashMap::default(),
      map_metas: HashMap::default(),
      vec_metas: HashMap::default(),
      set_metas: HashMap::default(),
      value_enum_field_tys: HashMap::default(),
      composite_value_slots: HashMap::default(),
      local_enum_field_tys: HashMap::default(),
      value_tuple_elem_tys: HashMap::default(),
      local_tuple_elem_tys: HashMap::default(),
      struct_metas: HashMap::default(),
      enum_walk_done_fixups: Vec::new(),
      value_def_idx: DenseMap::new(),
      value_def_dirty: Vec::new(),
      ffi_sigs: HashMap::default(),
      ffi_link_names: HashMap::default(),
      extern_dylib_paths: HashMap::default(),
      type_view: None,
      webviewing: Webviewing::No,
    }
  }

  /// Select the webview runtime entry (`_zo_run_web`) for `#render`
  /// instead of the native one. Set by the orchestrator for a
  /// `--target webview` build.
  pub fn with_webviewing(mut self, webviewing: Webviewing) -> Self {
    self.webviewing = webviewing;
    self
  }

  /// The interner this generator resolves names with.
  pub fn interner(&self) -> &'a Interner {
    self.interner
  }

  /// Emit conditional branches in their far form. For a program
  /// in which `needs_far_branches` reported one out of reach.
  pub fn with_far_branches(mut self) -> Self {
    self.far_branches = true;
    self
  }

  /// Whether the last `generate` left a conditional branch that
  /// cannot reach its label.
  pub fn needs_far_branches(&self) -> bool {
    self.needs_far_branches
  }

  /// Hand back the abstract tables given to `with_abstract_state`,
  /// for a second code generator over the same program.
  pub fn take_abstract_state(
    &mut self,
  ) -> (
    HashMap<Symbol, AbstractDef>,
    HashMap<(Symbol, Symbol), AbstractImpl>,
  ) {
    (
      std::mem::take(&mut self.abstract_defs),
      std::mem::take(&mut self.abstract_impls),
    )
  }

  /// Attach the type-system view needed by the generic
  /// AAPCS FFI path (struct field walks for HFA, etc.).
  /// When set, the `_` arm of `Insn::Call`'s dispatch
  /// falls back to `abi::classify` + `emit_ffi_call` for
  /// any symbol that resolves to a `FunctionKind::Intrinsic`
  /// `Insn::FunDef`. Without this, the FFI fallback stays
  /// off and per-symbol arms remain authoritative.
  pub fn with_type_view(
    mut self,
    tys: &'a [Ty],
    ty_table: &'a TyTable,
  ) -> Self {
    self.type_view = Some(TypeViewStored { tys, ty_table });
    self
  }

  /// Threads the executor's abstract registry into
  /// codegen so `emit_vtables` and `Insn::CoerceToDyn`
  /// lowering can resolve `(Abstract, ConcreteType)`
  /// pairs.
  pub fn with_abstract_state(
    mut self,
    abstract_defs: HashMap<Symbol, AbstractDef>,
    abstract_impls: HashMap<(Symbol, Symbol), AbstractImpl>,
  ) -> Self {
    self.abstract_defs = abstract_defs;
    self.abstract_impls = abstract_impls;
    self
  }

  // --- Register allocation helpers ---

  /// Look up the allocated register for a ValueId.
  fn alloc_reg(&self, vid: ValueId) -> Option<Register> {
    // A value loaded from a promoted local lives in its
    // callee-saved register — return it directly so consumers
    // read the register with no intervening memory load.
    if let Some(&reg) = self.promo_value_reg.get(&vid.0) {
      return Some(reg);
    }

    self
      .reg_alloc
      .as_ref()
      .and_then(|a| a.get_at(self.current_emit_idx, vid))
      .map(Register::new)
      .or_else(|| {
        // A declared stack operand has no register here. The
        // flat map below would name the one it held earlier,
        // which by now carries another value.
        if self.stack_slot_of(vid).is_some() {
          return None;
        }

        let fn_start = self.current_fn_start? as u32;
        let key = (fn_start, vid.0);

        if let Some(&reg) = self.reload_overrides.get(&key) {
          return Some(Register::new(reg));
        }

        self
          .reg_alloc
          .as_ref()
          .and_then(|a| a.get(fn_start, vid))
          .map(Register::new)
      })
  }

  /// Look up the allocated GP register for the value
  /// defined at instruction `idx`.
  fn reg_for_insn(&self, idx: usize) -> Option<Register> {
    self
      .reg_alloc
      .as_ref()
      .and_then(|a| a.value_id_at(idx))
      .and_then(|vid| self.alloc_reg(vid))
  }

  /// Frame offset, from the resting SP, of the spill slot the
  /// allocator left `vid` in for the call being emitted. `None`
  /// when the value has a register, or was never an operand the
  /// allocator had to leave on the stack.
  fn stack_slot_of(&self, vid: ValueId) -> Option<u32> {
    // A promoted value lives in a callee-saved register for the
    // whole function and is never left in a slot.
    if self.promo_value_reg.contains_key(&vid.0)
      || self.promo_value_fp_reg.contains_key(&vid.0)
    {
      return None;
    }

    self
      .reg_alloc
      .as_ref()
      .and_then(|a| a.stack_operand_at(self.current_emit_idx, vid))
      .map(|slot| slot * STACK_SLOT_SIZE)
  }

  /// Where a call operand is right now: a register of either
  /// file, or a spill slot.
  fn operand_loc(&self, vid: ValueId) -> Option<OperandLoc> {
    if let Some(fp) = self.alloc_fp_reg(vid) {
      return Some(OperandLoc::Fp(fp));
    }

    if let Some(reg) = self.alloc_reg(vid) {
      return Some(OperandLoc::Gp(reg));
    }

    self.stack_slot_of(vid).map(OperandLoc::Slot)
  }

  /// Look up the allocated FP register for a ValueId.
  fn alloc_fp_reg(&self, vid: ValueId) -> Option<FpRegister> {
    // A value loaded from a promoted `float` local lives in its
    // callee-saved d-register — return it directly so consumers
    // read the register with no intervening memory load.
    if let Some(&reg) = self.promo_value_fp_reg.get(&vid.0) {
      return Some(reg);
    }

    self
      .reg_alloc
      .as_ref()
      .and_then(|a| a.get_fp_at(self.current_emit_idx, vid))
      .map(FpRegister::new)
      .or_else(|| {
        if self.stack_slot_of(vid).is_some() {
          return None;
        }

        let fn_start = self.current_fn_start? as u32;
        let key = (fn_start, vid.0);

        if let Some(&reg) = self.fp_reload_overrides.get(&key) {
          return Some(FpRegister::new(reg));
        }

        self
          .reg_alloc
          .as_ref()
          .and_then(|a| a.get_fp(fn_start, vid))
          .map(FpRegister::new)
      })
  }

  /// Bind per-function state at the start of every FunDef:
  /// records the current function context, then resets every
  /// frame-local map / counter so leftovers from the
  /// previous function can't alias. Pairs with the
  /// per-function rebuild of `value_def_idx` over the
  /// function's SIR range (ValueId counters reset per
  /// function, so the flat map would alias vid=N).
  /// Insert into `value_def_idx`, tracking the key so the
  /// next `reset_value_def_idx` resets only touched slots.
  fn value_def_insert(&mut self, key: ValueId, idx: InsnIdx) {
    self.value_def_idx.insert(key, idx);
    self.value_def_dirty.push(key);
  }

  /// Reset only the slots touched since the last reset —
  /// O(entries), not O(max global ValueId).
  fn reset_value_def_idx(&mut self) {
    for key in self.value_def_dirty.drain(..) {
      self.value_def_idx.remove(key);
    }
  }

  /// Whether an `Insn::Call` to `name` lowers to a pure
  /// zo→zo user-function `BL` — the only call path that
  /// relies entirely on the register allocator's precise
  /// per-call spill and therefore needs NO blanket caller-
  /// save reserve.
  ///
  /// @note — mirrors the `Insn::Call` dispatch: every builtin
  /// / runtime / libm / FFI arm wraps its `BL` in
  /// `emit_extern_call` (or the libm inline blanket), so those
  /// keep the reserve. `flush` / `exit` and the hardware-math
  /// intrinsics emit no `BL` at all, but classifying them as
  /// "needs reserve = false" is safe (and they never co-exist
  /// with a reason to grow the frame). The conservative
  /// default for an unrecognized name is `false` only when it
  /// is also absent from `ffi_sigs`; an FFI signature forces
  /// the reserve.
  fn call_is_pure_zo(&self, name: Symbol) -> bool {
    if self.ffi_sigs.contains_key(&name) {
      return false;
    }

    match self.interner.get(name) {
      // No-`BL` intrinsics — no caller-save needed.
      "flush" | "exit" | "sqrt" | "floor" | "ceil" | "trunc" | "round"
      | "is_nan" | "is_finite" => true,
      // Everything that wraps a runtime `BL` in
      // `emit_extern_call` keeps the blanket reserve.
      "show" | "showln" | "eshow" | "eshowln" | "check" | "exists"
      | "read_file" | "write_file" | "append_file" | "readln" | "read"
      | "args" | "remove_file" | "read_dir" | "pow" | "sin" | "cos" | "tan"
      | "log" | "log2" | "log10" | "exp" | "zo_str_replace"
      | "arr_int::sort" | "zo_map_len_raw" | "zo_map_free_raw"
      | "zo_vec_len_raw" | "zo_vec_free_raw" | "zo_set_len_raw"
      | "zo_set_free_raw" | "zo_event_row" => false,
      // `Type::method` runtime dispatch (HashMap / Vec /
      // HashSet) and any other `::`-mangled builtin lowers
      // through a marshaling `emit_extern_call`.
      other => !other.contains("::"),
    }
  }

  /// Whether an instruction accesses a reactive `mut` slot and
  /// therefore lowers to a state-helper `BL` (`emit_state_load`
  /// / `emit_state_store`, both via `emit_extern_call`). Like
  /// the explicit runtime instructions, that blanket spill is
  /// load-bearing — without the reserve its `str x1..x15`
  /// overruns the frame into the saved x29/x30 record.
  ///
  /// @note — mirrors the reactive dispatch in `Insn::Load` /
  /// `Insn::Store`: a `LoadSource::Local`/`Store` whose symbol
  /// is in `reactive_slots` routes through the runtime dylib
  /// instead of the stack frame. The plain (non-reactive) form
  /// of either is a register move or `ldr`/`str` with no `BL`.
  fn insn_is_reactive_access(&self, insn: &Insn) -> bool {
    match insn {
      Insn::Load {
        src: LoadSource::Local(sym),
        ..
      } => self.reactive_slots.contains_key(sym),
      Insn::Store { name, .. } => self.reactive_slots.contains_key(name),
      _ => false,
    }
  }

  /// The frame areas of the function that starts at
  /// instruction `fn_start` and takes `param_count`
  /// parameters, and whether it saves a frame record. `None`
  /// for a function the allocator has no record of. The
  /// prologue and the epilogue both read the frame from here.
  fn frame_areas(
    &self,
    fn_start: usize,
    param_count: usize,
  ) -> Option<(bool, FrameAreas)> {
    let info = self.reg_alloc.as_ref()?.function_info.get(&fn_start)?;
    let has_calls = self.promoted_has_calls(fn_start as u32, info.has_calls);

    Some((
      has_calls,
      FrameAreas {
        spill_size: info.spill_size,
        mut_size: info.mutable_size,
        param_reserve: param_count as u32 * STACK_SLOT_SIZE,
        caller_save: self.caller_save_reserve,
        struct_size: info.struct_size,
        chan_scratch_size: info.chan_scratch_size,
        select_scratch_size: info.select_scratch_size,
        string_format_scratch_size: info.string_format_scratch_size,
        promo_save_size: self.promo_save_size(),
        promo_save_fp_size: self.promo_save_fp_size(),
      },
    ))
  }

  /// Total stack frame size in bytes, 16-byte aligned. The
  /// single source of truth shared by the prologue's `sub sp`
  /// and the epilogue's `add sp`.
  fn aligned_frame_size(areas: FrameAreas) -> u32 {
    (areas.spill_size
      + areas.mut_size
      + areas.param_reserve
      + areas.caller_save
      + areas.struct_size
      + areas.chan_scratch_size
      + areas.select_scratch_size
      + ARRAY_PUSH_SCRATCH_SIZE
      + areas.string_format_scratch_size
      + areas.promo_save_size
      + areas.promo_save_fp_size
      + FRAME_ALIGN_MASK)
      & !FRAME_ALIGN_MASK
  }

  /// Bytes the promoted-register save area occupies in the
  /// current frame: one 8-byte slot per claimed callee-saved
  /// register, rounded up to 16 so the frame stays aligned.
  /// Single source of truth for the prologue's save loop and
  /// the epilogue's restore loop.
  fn promo_save_size(&self) -> u32 {
    let n = self.saved_gp_count() as u32;

    (n * STACK_SLOT_SIZE + FRAME_ALIGN_MASK) & !FRAME_ALIGN_MASK
  }

  /// Number of callee-saved general-purpose registers this
  /// function writes and so has to preserve: the ones its
  /// promotion plan claimed, or the aggregate printer's working
  /// set. The two never mix: a body that prints an aggregate is
  /// not promotion-safe, and its plan claims no GP register.
  fn saved_gp_count(&self) -> usize {
    if self.prints_aggregate {
      debug_assert_eq!(self.promotion.used_count(), 0);

      PRINTER_REGS.len()
    } else {
      self.promotion.used_count()
    }
  }

  /// The `i`-th register counted by `saved_gp_count`.
  fn saved_gp_reg_at(&self, i: usize) -> Register {
    if self.prints_aggregate {
      PRINTER_REGS[i]
    } else {
      self.promotion.used_reg_at(i)
    }
  }

  /// Bytes the promoted-FP-register save area occupies: one
  /// 8-byte slot per claimed d8..d15, rounded up to 16.
  fn promo_save_fp_size(&self) -> u32 {
    let n = self.promotion.fp_used_count() as u32;

    (n * STACK_SLOT_SIZE + FRAME_ALIGN_MASK) & !FRAME_ALIGN_MASK
  }

  /// Bytes the current function must reserve for blanket
  /// caller-save spills and overflow-arg staging, replacing
  /// the flat `CALLER_SAVE_RESERVE` that every call-having
  /// function paid regardless of need.
  ///
  /// @note — A function needs the full `CALLER_SAVE_RESERVE`
  /// only when it still emits a blanket spill: any runtime-
  /// lowered non-`Call` instruction, or any builtin / libm /
  /// FFI `Call`. Pure zo→zo user calls are covered by the
  /// allocator's precise spills, so they need zero blanket —
  /// only enough staging for their own >8-arg overflow.
  fn compute_caller_save_reserve(&self, body: &[Insn]) -> u32 {
    let mut needs_blanket = false;
    let mut max_overflow_args: u32 = 0;

    for insn in body {
      if lowers_to_runtime_call(insn) || self.insn_is_reactive_access(insn) {
        needs_blanket = true;
      }

      if let Insn::Call { name, args, .. } = insn {
        if !self.call_is_pure_zo(*name) {
          needs_blanket = true;
        }

        let overflow = args.len().saturating_sub(MAX_REG_ARGS) as u32;

        if overflow > max_overflow_args {
          max_overflow_args = overflow;
        }
      }

      // Indirect calls marshal overflow args through the same
      // staging area, so they must reserve it too. Missing this
      // left the staging slots un-reserved when a frame's only
      // overflow call was indirect.
      if let Insn::CallIndirect { args, .. } = insn {
        let overflow = args.len().saturating_sub(MAX_REG_ARGS) as u32;

        if overflow > max_overflow_args {
          max_overflow_args = overflow;
        }
      }
    }

    // Overflow args stage past the X1..X15 blanket region at
    // `caller_save_base + (CALLER_SAVE_COUNT + 1) * 8`, so the
    // staging reserve always includes that prefix. The offset
    // formula at the call site is unchanged — only the SIZE
    // reserved here adapts.
    let staging = if max_overflow_args > 0 {
      (CALLER_SAVE_COUNT as u32 + 1 + max_overflow_args) * STACK_SLOT_SIZE
    } else {
      0
    };

    if needs_blanket {
      CALLER_SAVE_RESERVE.max(staging)
    } else {
      staging
    }
  }

  fn enter_function(&mut self, name: Symbol, idx: usize, all_insns: &[Insn]) {
    self.current_function = Some(name);
    self.current_fn_start = Some(idx);

    self.value_types.clear();
    self.reactive_elem.clear();
    self.reset_value_def_idx();
    self.reload_overrides.clear();
    self.fp_reload_overrides.clear();
    self.mutable_slots.clear();
    self.promo_value_reg.clear();
    self.param_promo_reg.clear();
    self.promo_value_fp_reg.clear();
    self.param_promo_fp_reg.clear();
    self.fused_branch_cond = None;
    self.value_use_counts.clear();
    self.immediate_consts.clear();
    self.param_root_vids.clear();
    self.array_var_blocks.clear();
    self.next_mut_slot = 0;
    self.next_struct_slot = 0;
    self.io_shared_buf_offset = None;
    self.param_slots.clear();
    self.param_sym_slots.clear();
    self.local_enum_field_tys.clear();
    self.local_tuple_elem_tys.clear();
    self.composite_value_slots.clear();
    self.fma_operand_uses.clear();
    self.pending_fma = None;
    self.pending_msub = None;
    self.last_label = None;
    self.loop_tests.clear();

    let fn_end = all_insns[idx + 1..]
      .iter()
      .position(|ins| matches!(ins, Insn::FunDef { .. }))
      .map(|p| idx + 1 + p)
      .unwrap_or(all_insns.len());

    // Operand use-count for the FMA fuse: SIR is SSA, so each
    // value is defined once. Counting every value-id occurrence
    // and subtracting that single definition yields the number
    // of operand reads. A float product with exactly one read is
    // safe to fold into an `FMADD`-family op (dead afterward).
    //
    // Only a float multiply reads the counts, so a body without
    // one skips them: most bodies have none, and the counts cost
    // one table write for each value an instruction names.
    let has_float_product = all_insns[idx..fn_end].iter().any(|insn| {
      matches!(
        insn,
        Insn::BinOp { op: BinOp::Mul, ty_id, .. }
          if Self::is_float_ty_id(*ty_id)
      )
    });

    if has_float_product {
      for insn in &all_insns[idx..fn_end] {
        insn.visit_value_ids(&mut |vid| {
          *self.fma_operand_uses.entry(vid.0).or_insert(0) += 1;
        });
      }

      for count in self.fma_operand_uses.values_mut() {
        *count = count.saturating_sub(1);
      }
    }

    self.caller_save_reserve =
      self.compute_caller_save_reserve(&all_insns[idx..fn_end]);

    let body = &all_insns[idx..fn_end];
    let callee_saved = self.scan_callee_saved_use(body);

    self.prints_aggregate = callee_saved.prints_aggregate;
    self.promotion = self.build_promotion(body, callee_saved);

    for (offset, ins) in all_insns[idx..fn_end].iter().enumerate() {
      let widx = InsnIdx((idx + offset) as u32);

      zo_liveness::visit_uses(ins, |use_vid| {
        if use_vid.0 != u32::MAX {
          *self.value_use_counts.entry(use_vid.0).or_insert(0) += 1;
        }
      });

      match ins {
        Insn::ConstInt { dst, .. }
        | Insn::ConstFloat { dst, .. }
        | Insn::ConstBool { dst, .. }
        | Insn::Load { dst, .. }
        | Insn::FnAddr { dst, .. }
        | Insn::TupleIndex { dst, .. }
        // A quotient and its product are looked up to tell a
        // remainder, which never leaves its type, from a
        // subtract that can.
        | Insn::BinOp {
          dst,
          op: BinOp::Div | BinOp::Mul,
          ..
        } => {
          self.value_def_insert(*dst, widx);
        }
        _ => {}
      }
    }

    self.collect_immediate_consts(idx..fn_end, all_insns);

    // After the definition index: `extends_result` looks up the
    // quotient behind a subtract or a multiply.
    // The plan keeps its working tables from one function to the
    // next, so it is filled in place.
    let mut low_words = std::mem::take(&mut self.low_words);

    low_words.plan(
      Body {
        insns: body,
        loop_depth: self.promotion.loop_depth(),
      },
      |insn| self.extends_result(insn, all_insns),
      |name| self.reactive_slots.contains_key(&name),
    );

    self.low_words = low_words;
  }

  /// Whether the code generator extends the result of `insn`
  /// back to its type after the operation: an add, a left shift
  /// and a negation always, a subtract and a multiply unless the
  /// result is known to fit. A signed divide extends by its own
  /// rule and is not counted: `LowWords` never lifts it.
  fn extends_result(&self, insn: &Insn, all_insns: &[Insn]) -> bool {
    match insn {
      Insn::BinOp {
        op: BinOp::Add | BinOp::Shl,
        ..
      } => true,
      Insn::BinOp {
        op: BinOp::Sub | BinOp::Mul,
        ..
      } => !self.fits_without_wrap(insn, all_insns),
      Insn::UnOp { op: UnOp::Neg, .. } => true,
      _ => false,
    }
  }

  /// Fills `immediate_consts` for the function at `body`, a range
  /// of `all_insns`. It runs after the use counts and the
  /// definition index are built: a constant qualifies when the
  /// uses that need no register are all of its uses.
  fn collect_immediate_consts(
    &mut self,
    body: std::ops::Range<usize>,
    all_insns: &[Insn],
  ) {
    let mut register_free_uses: HashMap<u32, u32> = HashMap::default();

    for idx in body {
      if let Some(constant) = self.register_free_const(idx, all_insns) {
        *register_free_uses.entry(constant.0).or_insert(0) += 1;
      }
    }

    for (value, uses) in register_free_uses {
      if self.value_use_counts.get(&value) == Some(&uses) {
        self.immediate_consts.insert(value);
      }
    }
  }

  /// The constant right operand of the instruction at `idx` when
  /// that instruction reads it from no register:
  ///
  /// - an add, a subtract or a compare that encodes it;
  /// - an integer divide or remainder by a constant other than
  ///   zero, which multiplies by a reciprocal built from the
  ///   value;
  /// - a multiply folded into the subtract after it, which loads
  ///   the constant into a scratch register.
  fn register_free_const(
    &self,
    idx: usize,
    all_insns: &[Insn],
  ) -> Option<ValueId> {
    let insn = all_insns.get(idx)?;

    let Insn::BinOp {
      op,
      lhs,
      rhs,
      ty_id,
      ..
    } = insn
    else {
      return None;
    };

    if self.immediate_rhs(insn, all_insns).is_some() {
      return Some(*rhs);
    }

    // The same value on both sides still needs its register for
    // the left operand.
    if lhs == rhs || !(INT_TYPE_ID_MIN..=INT_TYPE_ID_MAX).contains(&ty_id.0) {
      return None;
    }

    let constant = self.const_int_of(*rhs, all_insns)?;

    let is_free = match op {
      BinOp::Div | BinOp::Rem => constant != 0,
      BinOp::Mul => self.fuses_into_subtract(idx, all_insns),
      _ => false,
    };

    is_free.then_some(*rhs)
  }

  /// Records the test that ends at the `BranchIfNot` at `branch`
  /// when it is the test of a loop and can be emitted again: it
  /// starts right after a label, it is short, and each of its
  /// instructions only reads locals and computes integers, so a
  /// second copy of it does exactly what the first does.
  fn record_loop_test(&mut self, branch: usize, exit: u32, all_insns: &[Insn]) {
    let Some((label, at)) = self.last_label else {
      return;
    };

    let first = at + 1;

    // A move the allocator placed on the label would run on the
    // way back to it and not in the copy.
    let is_repeatable = branch - first <= LOOP_TEST_MAX_INSNS
      && !self.has_spill_ops(at)
      && !self.has_spill_ops(branch)
      && (first..branch).all(|idx| {
        !self.has_spill_ops(idx)
          && match &all_insns[idx] {
            Insn::ConstInt { .. } => true,
            Insn::Load {
              src: LoadSource::Local(name),
              ..
            } => !self.reactive_slots.contains_key(name),
            Insn::Load {
              src: LoadSource::Param(_),
              ..
            } => true,
            Insn::BinOp { op, ty_id, .. } => {
              (INT_TYPE_ID_MIN..=INT_TYPE_ID_MAX).contains(&ty_id.0)
                && matches!(
                  op,
                  BinOp::Add
                    | BinOp::Sub
                    | BinOp::Lt
                    | BinOp::Lte
                    | BinOp::Gt
                    | BinOp::Gte
                    | BinOp::Eq
                    | BinOp::Neq
                )
            }
            _ => false,
          }
      });

    if is_repeatable {
      self.loop_tests.insert(
        label,
        LoopTest {
          first,
          branch,
          exit,
          body_offset: self.emitter.current_offset(),
        },
      );
    }
  }

  /// Ends a loop with its test, in place of a jump back to the
  /// test at the top: one branch for each pass, where the jump
  /// made two. Returns whether it did.
  ///
  /// `jump` is the index of a `Jump` to `label`. It closes a loop
  /// when `label` has a recorded test and the instruction after
  /// the jump is the label that test leaves to: the fall-through
  /// of the new branch is then the loop's exit.
  fn emit_loop_test_at_bottom(
    &mut self,
    label: u32,
    jump: usize,
    all_insns: &[Insn],
  ) -> bool {
    let Some(&test) = self.loop_tests.get(&label) else {
      return false;
    };

    let leaves_to_exit = matches!(
      all_insns.get(jump + 1),
      Some(Insn::Label { id }) if *id == test.exit
    );

    // The copy of the test adds at most a few instructions per
    // source instruction to the distance the branch covers.
    let distance = self.emitter.current_offset() - test.body_offset;

    if self.far_branches
      || !leaves_to_exit
      // A move the allocator placed after the jump, or before
      // the exit label, would now run on the way out of the loop.
      || self.has_spill_ops(jump)
      || self.has_spill_ops(jump + 1)
      || distance >= BCOND_REACH / 2
    {
      return false;
    }

    for idx in test.first..test.branch {
      // Each instruction finds its operands where they were at
      // the top of the loop.
      self.current_emit_idx = idx;
      self.translate_insn(&all_insns[idx], idx, all_insns);
    }

    self.current_emit_idx = jump;

    let Some((_, code)) = self.fused_branch_cond.take() else {
      // The compare did not arm a branch: the test was only run
      // twice. The jump back is still right.
      return false;
    };

    let offset = test.body_offset as i32 - self.emitter.current_offset() as i32;

    self.emitter.emit_bcond(code, offset);

    true
  }

  /// Whether the allocator moves a value to or from the frame
  /// around the instruction at `idx`.
  fn has_spill_ops(&self, idx: usize) -> bool {
    self.reg_alloc.is_some()
      && self
        .spill_offsets
        .get(idx..=idx + 1)
        .is_some_and(|bounds| bounds[0] != bounds[1])
  }

  /// Whether the integer multiply at `idx` folds into the
  /// subtract after it as one `MSUB`: the subtract is the only
  /// reader of the product, and it reads it as its right
  /// operand.
  ///
  /// The multiply's factors are read at the subtract, one
  /// instruction late. A reload between the two could reuse a
  /// register a factor sat in, so the fold needs that no value
  /// moves around either instruction.
  fn fuses_into_subtract(&self, idx: usize, all_insns: &[Insn]) -> bool {
    let Some(Insn::BinOp {
      dst,
      op: BinOp::Mul,
      ty_id,
      ..
    }) = all_insns.get(idx)
    else {
      return false;
    };

    let Some(Insn::BinOp {
      op: BinOp::Sub,
      lhs,
      rhs,
      ty_id: sub_ty,
      ..
    }) = all_insns.get(idx + 1)
    else {
      return false;
    };

    (INT_TYPE_ID_MIN..=INT_TYPE_ID_MAX).contains(&ty_id.0)
      && sub_ty == ty_id
      && rhs == dst
      && lhs != dst
      && self.value_use_counts.get(&dst.0) == Some(&1)
      && !self.has_spill_ops(idx)
      && !self.has_spill_ops(idx + 1)
  }

  /// The promotion register of the local an add, a subtract or a
  /// multiply is stored to by the next instruction, when that
  /// store is the result's only reader. The result is then
  /// computed in that register and the store moves nothing.
  ///
  /// Each of the three writes its destination after it read its
  /// operands, so an operand that is the local itself,
  /// `sum = sum + x`, is still read first.
  fn stored_at_once(
    &self,
    idx: usize,
    all_insns: &[Insn],
  ) -> Option<(ValueId, Register)> {
    let Insn::BinOp {
      dst,
      op: BinOp::Add | BinOp::Sub | BinOp::Mul,
      ty_id,
      ..
    } = all_insns.get(idx)?
    else {
      return None;
    };

    let Insn::Store { name, value, .. } = all_insns.get(idx + 1)? else {
      return None;
    };

    let is_foldable = (INT_TYPE_ID_MIN..=INT_TYPE_ID_MAX).contains(&ty_id.0)
      && value == dst
      && self.value_use_counts.get(&dst.0) == Some(&1)
      && !self.reactive_slots.contains_key(name)
      // The allocator would spill the register it gave the
      // result, which this fold leaves unwritten.
      && !self.has_spill_ops(idx)
      && !self.has_spill_ops(idx + 1);

    if !is_foldable {
      return None;
    }

    self.promotion.reg_of(*name).map(|reg| (*dst, reg))
  }

  /// The right operand of `insn` as an immediate, when `insn` is
  /// an integer add, subtract or compare by a constant the
  /// 12-bit immediate field holds. The type test names the
  /// integer types only, so a float, a string or an enum
  /// operation, each with its own emission path, never matches.
  fn immediate_rhs(&self, insn: &Insn, all_insns: &[Insn]) -> Option<u16> {
    let Insn::BinOp {
      op,
      lhs,
      rhs,
      ty_id,
      ..
    } = insn
    else {
      return None;
    };

    let encodes_immediate = matches!(
      op,
      BinOp::Add
        | BinOp::Sub
        | BinOp::Lt
        | BinOp::Lte
        | BinOp::Gt
        | BinOp::Gte
        | BinOp::Eq
        | BinOp::Neq
    );

    // The same value on both sides still needs its register for
    // the left operand.
    if !encodes_immediate
      || lhs == rhs
      || !(INT_TYPE_ID_MIN..=INT_TYPE_ID_MAX).contains(&ty_id.0)
    {
      return None;
    }

    self
      .const_int_of(*rhs, all_insns)
      .filter(|&value| value <= u64::from(IMM12_MAX))
      .map(|value| value as u16)
  }

  /// Build the register-promotion plan for the function body
  /// `body`. A scalar local store/load type is promotable
  /// when it resolves to a register-sized GP scalar (`int`,
  /// `s8..s64`, `u8..u64`, `bool`, `char`, or a pointer).
  /// Without a type view the classifier promotes nothing —
  /// correctness over reach. The native build path always
  /// supplies a type view, so promotion is active there.
  ///
  /// Promotion is disabled outright for any function whose
  /// body clobbers x19..x28 (see
  /// `scan_callee_saved_use`).
  fn build_promotion(
    &self,
    body: &[Insn],
    callee_saved: CalleeSavedUse,
  ) -> Promotion {
    let view = self.type_view;
    let regs_safe = !callee_saved.clobbers_promotion_regs;

    Promotion::plan(
      body,
      |ty_id| match view {
        Some(view) => match resolve_ty(view.tys, TyId(ty_id)) {
          Ty::Int { .. } | Ty::Bool | Ty::Char | Ty::Ref(_) => {
            LocalKind::GpScalar
          }
          Ty::Float(_) => LocalKind::Float,
          _ => LocalKind::Other,
        },
        None => LocalKind::Other,
      },
      regs_safe,
      &Self::const_candidates(body),
      &self.field_ptr_candidates(body),
    )
  }

  /// Invariant field-pointer candidates: array-typed fields read
  /// off parameter-rooted structs, provided nothing in the body
  /// can move the buffer or leak the pointer. The analysis is a
  /// whitelist — a field pointer's only blessed consumers are
  /// the array slots of `ArrayIndex` / `ArrayStore` / `ArrayLen`
  /// (element traffic never moves the buffer), and a root's only
  /// blessed consumer is `TupleIndex`. ANY other use — a store
  /// into a local, a call argument, a push that reallocates —
  /// kills the candidate, so aliases the scan can't follow are
  /// impossible by construction.
  fn field_ptr_candidates(&self, body: &[Insn]) -> Vec<FieldPtrCandidate> {
    let Some(view) = self.type_view else {
      return Vec::new();
    };

    let param_syms: Vec<u32> = match body.first() {
      Some(Insn::FunDef { params, .. }) => {
        params.iter().map(|(sym, _)| sym.as_u32()).collect()
      }
      _ => return Vec::new(),
    };

    // vid → root param index / vid → (param, field).
    let mut roots: HashMap<u32, u32> = HashMap::default();
    let mut field_vids: HashMap<u32, (u32, u32)> = HashMap::default();
    let mut candidates: Vec<FieldPtrCandidate> = Vec::new();
    // Killed (param, field) pairs; param u32::MAX in a pair is
    // unused — whole-param kills use `killed_params`.
    let mut killed_fields: HashSet<(u32, u32)> = HashSet::default();
    let mut killed_params: HashSet<u32> = HashSet::default();

    for (index, insn) in body.iter().enumerate() {
      match insn {
        Insn::Load {
          dst,
          src: LoadSource::Param(k),
          ..
        } if (*k as usize) < MAX_REG_ARGS => {
          roots.insert(dst.0, *k);
        }
        Insn::TupleIndex {
          dst,
          tuple,
          index: field,
          ty_id,
        } => {
          if let Some(&param) = roots.get(&tuple.0)
            && matches!(resolve_ty(view.tys, *ty_id), Ty::Array(_))
          {
            let field = *field;

            field_vids.insert(dst.0, (param, field));
            candidates.push(FieldPtrCandidate {
              index,
              param,
              field,
            });
          }
          // A root use inside TupleIndex is blessed by the
          // whitelist sweep below; field-vids used as a tuple
          // base are not, and the sweep kills them.
        }
        // A write to a parameter's field slot changes the very
        // pointer a candidate caches.
        Insn::FieldStore {
          base, index: field, ..
        } => {
          if let Some(&param) = roots.get(&base.0) {
            killed_fields.insert((param, *field));
          }
        }
        // Rebinding the parameter symbol invalidates every
        // field read through it.
        Insn::Store { name, .. } => {
          if let Some(pos) =
            param_syms.iter().position(|sym| *sym == name.as_u32())
          {
            killed_params.insert(pos as u32);
          }
        }
        _ => {}
      }

      // Whitelist sweep: any use of a root outside `TupleIndex`
      // kills the whole parameter; any use of a field pointer
      // outside the array slot of index/store/len kills that
      // field. `ArrayPush`'s array operand is NOT blessed — a
      // push can reallocate and move the buffer.
      let blessed_root_use = matches!(insn, Insn::TupleIndex { .. });
      let blessed_array_vid = match insn {
        Insn::ArrayIndex { array, .. }
        | Insn::ArrayStore { array, .. }
        | Insn::ArrayLen { array, .. } => Some(array.0),
        _ => None,
      };

      zo_liveness::visit_uses(insn, |use_vid| {
        if use_vid.0 == u32::MAX {
          return;
        }

        if let Some(&param) = roots.get(&use_vid.0)
          && !blessed_root_use
        {
          killed_params.insert(param);
        }

        if let Some(&key) = field_vids.get(&use_vid.0)
          && blessed_array_vid != Some(use_vid.0)
        {
          killed_fields.insert(key);
        }
      });
    }

    candidates.retain(|c| {
      !killed_params.contains(&c.param)
        && !killed_fields.contains(&(c.param, c.field))
    });
    candidates
  }

  /// Wide constants in `body` worth a promotion register: the
  /// multi-instruction materializations — every FP literal (a
  /// `mov`+`movk` chain plus an `fmov`), integer literals past
  /// the single-`mov` range, and the magic-division multiplier
  /// a `div`/`rem` by non-power-of-two constant rebuilds at
  /// each site. Guards mirror the `BinOp::Div`/`Rem` emission
  /// arm exactly: `c == 0` keeps the hardware divide, powers of
  /// two lower to shifts — neither uses a multiplier.
  fn const_candidates(body: &[Insn]) -> Vec<ConstCandidate> {
    let mut candidates = Vec::new();
    let mut int_consts: HashMap<u32, u64> = HashMap::default();

    for (index, insn) in body.iter().enumerate() {
      match insn {
        Insn::ConstInt { dst, value, .. } => {
          int_consts.insert(dst.0, *value);

          if *value > WIDE_IMM_MAX {
            candidates.push(ConstCandidate {
              index,
              value: *value,
              kind: LocalKind::GpScalar,
            });
          }
        }
        Insn::ConstFloat { value, .. } => {
          candidates.push(ConstCandidate {
            index,
            value: value.to_bits(),
            kind: LocalKind::Float,
          });
        }
        Insn::BinOp {
          op: BinOp::Div | BinOp::Rem,
          rhs,
          ty_id,
          ..
        } => {
          let Some(&divisor) = int_consts.get(&rhs.0) else {
            continue;
          };

          if divisor == 0 {
            continue;
          }

          // Mirrors the emission arm's signedness test.
          let is_unsigned = ty_id.0 >= 11 && ty_id.0 <= 14;

          let multiplier = if is_unsigned {
            if divisor.is_power_of_two() {
              continue;
            }

            unsigned_magic(divisor).multiplier
          } else {
            let magnitude = (divisor as i64).unsigned_abs();

            if magnitude.is_power_of_two() {
              continue;
            }

            signed_magic(divisor as i64).multiplier as u64
          };

          if multiplier > WIDE_IMM_MAX {
            candidates.push(ConstCandidate {
              index,
              value: multiplier,
              kind: LocalKind::GpScalar,
            });
          }
        }
        _ => {}
      }
    }

    candidates
  }

  /// How the codegen of `body` uses the callee-saved registers
  /// x19..x28, found in one walk.
  ///
  /// `clobbers_promotion_regs`: the body contains an instruction
  /// whose codegen uses x19..x28 as ad-hoc scratch. Those
  /// registers double as the promotion pool, so any such
  /// instruction would stomp a promoted local — the function
  /// must promote nothing.
  ///
  /// This is a WHITELIST: a function is safe only when every
  /// instruction is one we have verified never touches
  /// x19..x28 (scalar arithmetic, control flow, plain calls,
  /// scalar prints). Anything else — arrays, strings, enums,
  /// tuples, structs, channels, tasks, IO, dynamic dispatch —
  /// disqualifies the whole function. Correct-by-
  /// construction: an instruction we don't recognize as safe
  /// is assumed to clobber. The hot kernels this optimization
  /// targets (tight numeric loops) consist entirely of the
  /// safe set, so they still promote; aggregate-heavy code
  /// keeps its memory locals.
  ///
  /// `prints_aggregate`: the body prints an aggregate, which
  /// runs the x19..x22 pretty-printer. See the field of the same
  /// name. It implies `clobbers_promotion_regs`.
  fn scan_callee_saved_use(&self, body: &[Insn]) -> CalleeSavedUse {
    // Value id → producing type, scoped to this body. Lets a
    // `show*` call recover whether its argument is an
    // aggregate; the per-emit `value_types` map isn't
    // populated yet at promotion-analysis time.
    let mut value_ty: HashMap<u32, TyId> = HashMap::default();
    let mut clobbers_promotion_regs = false;

    for insn in body {
      Self::record_value_ty(insn, &mut value_ty);

      if self.insn_prints_aggregate(insn, &value_ty) {
        return CalleeSavedUse {
          clobbers_promotion_regs: true,
          prints_aggregate: true,
        };
      }

      // Once one instruction clobbers, the rest are walked only
      // for an aggregate print.
      clobbers_promotion_regs = clobbers_promotion_regs
        || !self.insn_is_promotion_safe(insn, &value_ty);
    }

    CalleeSavedUse {
      clobbers_promotion_regs,
      prints_aggregate: false,
    }
  }

  /// Note the type of the value `insn` produces, for the body
  /// scans that have to type a `show*` argument before codegen
  /// has built its own value-type map.
  fn record_value_ty(insn: &Insn, value_ty: &mut HashMap<u32, TyId>) {
    match insn {
      Insn::Load { dst, ty_id, .. }
      | Insn::Call { dst, ty_id, .. }
      | Insn::CallIndirect { dst, ty_id, .. }
      | Insn::StructConstruct { dst, ty_id, .. }
      | Insn::EnumConstruct { dst, ty_id, .. }
      | Insn::TupleLiteral { dst, ty_id, .. }
      | Insn::ArrayLiteral { dst, ty_id, .. }
      | Insn::ArrayIndex { dst, ty_id, .. }
      | Insn::ArrayPop { dst, ty_id, .. }
      | Insn::ArrayLen { dst, ty_id, .. }
      | Insn::TupleIndex { dst, ty_id, .. }
      | Insn::BinOp { dst, ty_id, .. }
      | Insn::UnOp { dst, ty_id, .. }
      | Insn::ConstInt { dst, ty_id, .. }
      | Insn::ConstFloat { dst, ty_id, .. }
      | Insn::ConstBool { dst, ty_id, .. }
      | Insn::ConstString { dst, ty_id, .. }
      | Insn::StringFormat { dst, ty_id, .. }
      | Insn::ChannelRecv { dst, ty_id, .. }
      | Insn::TaskAwait { dst, ty_id, .. }
      | Insn::TaskCancelled { dst, ty_id, .. }
      | Insn::SelectRecv { dst, ty_id, .. }
      | Insn::StrSlice { dst, ty_id, .. } => {
        value_ty.insert(dst.0, *ty_id);
      }
      Insn::Cast { dst, to_ty, .. } => {
        value_ty.insert(dst.0, *to_ty);
      }
      Insn::ToStr { dst, .. } => {
        value_ty.insert(dst.0, TyId(STR_TYPE_ID));
      }
      _ => {}
    }
  }

  /// Whether `insn` is a `show*` call that routes into the
  /// aggregate pretty-printer. An argument whose type the scan
  /// could not establish counts as an aggregate: the printer
  /// decides from codegen's own type map, which may know more.
  fn insn_prints_aggregate(
    &self,
    insn: &Insn,
    value_ty: &HashMap<u32, TyId>,
  ) -> bool {
    let Insn::Call { name, args, .. } = insn else {
      return false;
    };

    let is_print = matches!(
      self.interner.get(*name),
      "show" | "showln" | "eshow" | "eshowln"
    );

    is_print
      && args.first().is_some_and(|arg| {
        value_ty
          .get(&arg.0)
          .is_none_or(|ty| self.is_aggregate_print_ty(*ty))
      })
  }

  /// Whether one instruction's codegen is known to leave
  /// x19..x28 untouched. See `scan_callee_saved_use`.
  fn insn_is_promotion_safe(
    &self,
    insn: &Insn,
    value_ty: &HashMap<u32, TyId>,
  ) -> bool {
    match insn {
      // Scalar value production, arithmetic, control flow,
      // and frame markers — all verified to stay clear of
      // x19..x28.
      Insn::FunDef { .. }
      | Insn::ConstInt { .. }
      | Insn::ConstBool { .. }
      | Insn::ConstFloat { .. }
      | Insn::ConstString { .. }
      | Insn::Load { .. }
      | Insn::Store { .. }
      | Insn::BinOp { .. }
      | Insn::UnOp { .. }
      | Insn::Cast { .. }
      | Insn::ToStr { .. }
      | Insn::StringFormat { .. }
      | Insn::Label { .. }
      | Insn::Jump { .. }
      | Insn::BranchIfNot { .. }
      | Insn::Return { .. }
      | Insn::VarDef { .. }
      // An indirect call marshals args into x0..x7, loads the
      // callee into x16, and `BLR`s — none of which touch the
      // promotion bank x19..x28. It can never be a `show*`
      // builtin, so it has no aggregate-print hazard.
      | Insn::CallIndirect { .. }
      | Insn::Drop { .. }
      // The inliner rewrites bound parameter loads to `Nop`;
      // it emits nothing. Missing it here cost every function
      // containing an inlined call its ENTIRE promotion plan.
      | Insn::Nop => true,
      // Array literal / element access / length / store / grow
      // lower through scratch (x16/x17) and the allocatable pool
      // (x1..x15) only — never the x19..x28 promotion bank.
      // `ArrayLiteral`/`ArrayPush`/`ArrayPop` may call `_malloc`
      // / `_realloc` / `_zo_box_alloc`, but those are ABI-
      // conforming `bl`s that preserve x19..x28, so a promoted
      // local survives them for free.
      Insn::ArrayLiteral { .. }
      | Insn::ArrayIndex { .. }
      | Insn::ArrayStore { .. }
      | Insn::ArrayLen { .. }
      | Insn::ArrayPush { .. }
      | Insn::ArrayPop { .. } => true,
      // Aggregate field read / write and struct / tuple / enum
      // construction lower to SP-relative loads and stores
      // through x16 scratch (or an FP register for float
      // fields) and the allocatable pool — never the x19..x28
      // promotion bank. A struct-of-arrays numeric kernel
      // (n-body's `advance`) is built almost entirely from
      // these plus array indexing, so excluding them is what
      // kept its induction variables in memory.
      Insn::TupleIndex { .. }
      | Insn::FieldStore { .. }
      | Insn::StructConstruct { .. }
      | Insn::TupleLiteral { .. }
      | Insn::EnumConstruct { .. } => true,
      // Type / pack metadata emits NO machine code — the metas
      // register in data-side pre-scans. These sit at body
      // tails (`emit_array_ty_defs` appends to the stream), so
      // missing them here silently disqualified EVERY
      // array-using function from promotion: munchhausen's
      // `main` kept its loop counter in a stack slot for 440M
      // iterations over one trailing `arr_ty_def`.
      Insn::ConstDef { .. }
      | Insn::ArrayTyDef { .. }
      | Insn::MapTyDef { .. }
      | Insn::VecTyDef { .. }
      | Insn::SetTyDef { .. }
      | Insn::EnumDef { .. }
      | Insn::StructDef { .. }
      | Insn::PackDecl { .. }
      | Insn::PackLink { .. } => true,
      // A plain call is safe; a `show*` of an aggregate routes
      // into the x19..x22 pretty-printer and is not.
      Insn::Call { .. } => !self.insn_prints_aggregate(insn, value_ty),
      // Everything else (arrays, channels, tasks, dynamic
      // dispatch, templates, IO scratch, …) may use x19..x28.
      _ => false,
    }
  }

  /// Whether printing a value of type `ty_id` routes through
  /// the x19..x28 aggregate pretty-printer rather than the
  /// scalar / string / float itoa path.
  fn is_aggregate_print_ty(&self, ty_id: TyId) -> bool {
    let Some(view) = self.type_view else {
      // No type view: be conservative and treat it as an
      // aggregate so promotion stays off when in doubt.
      return true;
    };

    // The printer picks its writer from these tables, keyed by
    // type id, so an id found there is an aggregate whatever the
    // type view says about it.
    if self.enum_metas.contains_key(&ty_id.0)
      || self.struct_metas.contains_key(&ty_id.0)
      || self.array_metas.contains_key(&ty_id.0)
    {
      return true;
    }

    // An id the view cannot resolve tells nothing: stay on the
    // side that saves the registers.
    matches!(
      resolve_ty(view.tys, ty_id),
      Ty::Struct(_)
        | Ty::Enum(_)
        | Ty::Tuple(_)
        | Ty::Array(_)
        | Ty::Error
        | Ty::Infer(_)
        | Ty::Param(_)
    )
  }

  /// Look up the allocated FP register for the value
  /// defined at instruction `idx`.
  fn fp_reg_for_insn(&self, idx: usize) -> Option<FpRegister> {
    self
      .reg_alloc
      .as_ref()
      .and_then(|a| a.value_id_at(idx))
      .and_then(|vid| self.alloc_fp_reg(vid))
  }

  /// Scan backward from `idx` (exclusive) to find the
  /// nearest instruction with an allocated FP register.
  /// Skips VarDef, Store, Label, and other non-value
  /// instructions. Used when `alloc_fp_reg` fails due to
  /// ValueId mismatch between SIR and register allocator.
  fn scan_fp_reg_back(&self, idx: usize) -> Option<FpRegister> {
    for i in (0..idx).rev() {
      if let Some(fp) = self.fp_reg_for_insn(i) {
        return Some(fp);
      }
    }

    None
  }

  /// O(1) type lookup for a ValueId.
  fn type_of(&self, vid: ValueId) -> Option<TyId> {
    self.value_types.get(&vid.0).copied()
  }

  /// The compile-time integer value of `vid` when it is defined
  /// by an `Insn::ConstInt`, else `None`. Drives the magic-
  /// number strength reduction of divide / remainder by a
  /// constant.
  fn const_int_of(&self, vid: ValueId, all_insns: &[Insn]) -> Option<u64> {
    let InsnIdx(def_pos) = self.value_def_idx.get(vid)?;

    match all_insns.get(def_pos as usize)? {
      Insn::ConstInt { value, .. } => Some(*value),
      _ => None,
    }
  }

  /// The dividend and divisor of `vid` when a divide by a
  /// constant other than -1 defines it. Such a quotient is never
  /// larger in magnitude than its dividend, so it fits the
  /// dividend's type.
  fn quotient_by_plain_const(
    &self,
    vid: ValueId,
    all_insns: &[Insn],
  ) -> Option<(ValueId, ValueId)> {
    let InsnIdx(def_pos) = self.value_def_idx.get(vid)?;

    let Insn::BinOp {
      op: BinOp::Div,
      lhs,
      rhs,
      ty_id,
      ..
    } = all_insns.get(def_pos as usize)?
    else {
      return None;
    };

    self
      .is_plain_const_divisor(*rhs, *ty_id, all_insns)
      .then_some((*lhs, *rhs))
  }

  /// Whether `vid` is a constant other than -1 at the width of
  /// `ty_id`. Dividing the smallest value of a signed type by -1
  /// is the one division whose quotient leaves the type.
  fn is_plain_const_divisor(
    &self,
    vid: ValueId,
    ty_id: TyId,
    all_insns: &[Insn],
  ) -> bool {
    let Some(value) = self.const_int_of(vid, all_insns) else {
      return false;
    };

    let unused_bits = NarrowInt::of(ty_id.0)
      .map_or(0, |narrow| u64::BITS - u32::from(narrow.bits));

    ((value << unused_bits) as i64) >> unused_bits != -1
  }

  /// Whether the integer result of `insn` fits its type without
  /// being brought back to the type's width. That holds for a
  /// divide by a constant other than -1, and for the multiply
  /// and the subtract that turn such a quotient into the
  /// remainder: neither `q * d` nor `n - q * d` is larger in
  /// magnitude than the dividend `n`.
  fn fits_without_wrap(&self, insn: &Insn, all_insns: &[Insn]) -> bool {
    let Insn::BinOp {
      op,
      lhs,
      rhs,
      ty_id,
      ..
    } = insn
    else {
      return false;
    };

    match op {
      BinOp::Div => self.is_plain_const_divisor(*rhs, *ty_id, all_insns),
      BinOp::Mul => self
        .quotient_by_plain_const(*lhs, all_insns)
        .is_some_and(|(_, divisor)| divisor == *rhs),
      BinOp::Sub => self.product_of_quotient(*rhs, all_insns) == Some(*lhs),
      _ => false,
    }
  }

  /// The dividend `n` when `vid` is `(n / d) * d` for a constant
  /// `d` other than -1.
  fn product_of_quotient(
    &self,
    vid: ValueId,
    all_insns: &[Insn],
  ) -> Option<ValueId> {
    let InsnIdx(def_pos) = self.value_def_idx.get(vid)?;

    let Insn::BinOp {
      op: BinOp::Mul,
      lhs,
      rhs,
      ..
    } = all_insns.get(def_pos as usize)?
    else {
      return None;
    };

    self
      .quotient_by_plain_const(*lhs, all_insns)
      .filter(|(_, divisor)| divisor == rhs)
      .map(|(dividend, _)| dividend)
  }

  fn is_string_value(&self, vid: ValueId) -> bool {
    // `bytes` shares the `[len:u64][bytes]` layout with
    // `str` so the same print path works — both produce a
    // pointer to a length-prefixed buffer.
    self
      .type_of(vid)
      .is_some_and(|ty| ty.0 == STR_TYPE_ID || ty.0 == BYTES_TYPE_ID)
  }

  fn is_float_value(&self, vid: ValueId) -> bool {
    self
      .type_of(vid)
      .is_some_and(|ty| ty.0 >= FLOAT_TYPE_ID_MIN && ty.0 <= FLOAT_TYPE_ID_MAX)
  }

  /// The [`SlotKind`] a reactive text / attr binding stamps for a
  /// slot whose value has type `ty` — the runtime formats the cell
  /// with it. `str` reads the parallel string store, `float` reads
  /// the cell's `i64` back as `f64` bits, everything else prints as
  /// an integer decimal.
  fn reactive_slot_kind(&self, ty: TyId) -> SlotKind {
    if ty.0 == STR_TYPE_ID {
      SlotKind::Str
    } else if ty.0 >= FLOAT_TYPE_ID_MIN && ty.0 <= FLOAT_TYPE_ID_MAX {
      SlotKind::Float
    } else {
      SlotKind::Int
    }
  }

  fn is_bool_value(&self, vid: ValueId) -> bool {
    self.type_of(vid).is_some_and(|ty| ty.0 == BOOL_TYPE_ID)
  }

  fn is_char_value(&self, vid: ValueId) -> bool {
    self.type_of(vid).is_some_and(|ty| ty.0 == CHAR_TYPE_ID)
  }

  fn is_enum_value(&self, vid: ValueId) -> Option<TyId> {
    let ty = self.type_of(vid)?;

    if self.enum_metas.contains_key(&ty.0) {
      Some(ty)
    } else {
      None
    }
  }

  /// If `vid`'s type is a registered array type, return the
  /// element `TyId`. `None` for non-arrays and for arrays
  /// whose `ArrayTyDef` wasn't surfaced (defensive — every
  /// array type reached by SIR should have one).
  fn is_array_value(&self, vid: ValueId) -> Option<TyId> {
    let ty = self.type_of(vid)?;

    self.array_metas.get(&ty.0).map(|m| m.elem_ty)
  }

  /// If `vid`'s type is a registered HashMap, return the
  /// `(key_fmt, val_fmt)` pair as `MapFmt` discriminants.
  /// `None` for non-maps. Same fall-through semantics as
  /// `is_array_value`: a missing entry simply means the
  /// type isn't a map this codegen knows how to walk.
  fn is_map_value(&self, vid: ValueId) -> Option<(u32, u32)> {
    let ty = self.type_of(vid)?;

    self.map_metas.get(&ty.0).copied()
  }

  /// If `vid`'s type is a registered `Vec<$T>`, return the
  /// element `MapFmt` discriminant. Same fall-through
  /// semantics as `is_map_value`.
  fn is_vec_value(&self, vid: ValueId) -> Option<u32> {
    let ty = self.type_of(vid)?;

    self.vec_metas.get(&ty.0).copied()
  }

  /// If `vid`'s type is a registered `HashSet<$K>`, return
  /// the key `MapFmt` discriminant.
  fn is_set_value(&self, vid: ValueId) -> Option<u32> {
    let ty = self.type_of(vid)?;

    self.set_metas.get(&ty.0).copied()
  }

  /// Returns the tuple's element `TyId`s when `vid` came
  /// from a known `Insn::TupleLiteral` site (or was loaded
  /// from a local that did). The tuple type encoding lives
  /// in `zo-ty`, which the codegen has no handle to — so
  /// the per-site override populated at construction time
  /// is the only source.
  fn is_tuple_value(&self, vid: ValueId) -> Option<Vec<TyId>> {
    // Returns by value rather than `&[TyId]` because the
    // caller passes the result into `&mut self`-taking
    // emit fns; a slice borrow off `&self` would conflict
    // with that mutable borrow. The cloned `Vec` is small
    // and only built per `showln(tuple)` arg — not on a
    // hot loop.
    self.value_tuple_elem_tys.get(&vid.0).cloned()
  }

  /// If `vid`'s type is a registered struct type, return its
  /// `TyId`. `None` for non-structs and for struct types whose
  /// `StructDef` wasn't surfaced (defensive — every struct type
  /// reached by SIR should have one).
  fn is_struct_value(&self, vid: ValueId) -> Option<TyId> {
    let ty = self.type_of(vid)?;

    if self.struct_metas.contains_key(&ty.0) {
      Some(ty)
    } else {
      None
    }
  }

  /// Spill caller-save GP registers (X1..X15) to frame.
  ///
  /// @note — pair with `emit_caller_save_reload` around any
  /// `BL` whose callee may clobber them.
  fn emit_caller_save_spill(&mut self) {
    let base = self.caller_save_base;

    for i in 0..CALLER_SAVE_COUNT {
      let reg = Register::new(CALLER_SAVE_START + i as u8);
      let off = base + i as u32 * STACK_SLOT_SIZE;

      self.emit_str_sp(reg, off);
    }
  }

  /// Reload caller-save GP registers (X1..X15) from frame.
  fn emit_caller_save_reload(&mut self) {
    let base = self.caller_save_base;

    for i in 0..CALLER_SAVE_COUNT {
      let reg = Register::new(CALLER_SAVE_START + i as u8);
      let off = base + i as u32 * STACK_SLOT_SIZE;

      self.emit_ldr_sp(reg, off);
    }
  }

  /// Emit a `BL` to `c_sym` and register it for GOT binding.
  ///
  /// @note — caller is responsible for surrounding caller-
  /// save spill/reload (see `emit_extern_call` for the
  /// common case).
  fn emit_extern_bl(&mut self, c_sym: &str) {
    let fixup_pos = self.emitter.current_offset();
    let sym = c_sym.to_owned();

    self.emitter.emit_bl(0);
    self.extern_fixups.push((fixup_pos, sym.clone()));

    if self.extern_used_set.insert(sym.clone()) {
      self.extern_used.push(sym);
    }
  }

  /// Emit a `BL` with caller-save spill/reload around it.
  ///
  /// @note — fine for FFIs whose return lives in a register
  /// the reload doesn't touch (X0 GP, D0 FP). Composite
  /// returns whose upper-register payload (X1) overlaps the
  /// reload set must split via `emit_caller_save_spill` +
  /// `emit_extern_bl` + manual lift + `emit_caller_save_reload`.
  fn emit_extern_call(&mut self, c_sym: &str) {
    self.emit_caller_save_spill();
    self.emit_extern_bl(c_sym);
    self.emit_caller_save_reload();
  }

  fn emit_spill_op(&mut self, kind: &SpillKind) {
    match kind {
      SpillKind::Store {
        reg,
        slot,
        class: RegisterClass::GP,
        ..
      } => self.emit_str_sp(Register::new(*reg), *slot * STACK_SLOT_SIZE),
      SpillKind::Load {
        reg,
        slot,
        class: RegisterClass::GP,
        vid,
      } => {
        self.emit_ldr_sp(Register::new(*reg), *slot * STACK_SLOT_SIZE);

        if let Some(fn_start) = self.current_fn_start {
          self.reload_overrides.insert((fn_start as u32, *vid), *reg);
        }
      }
      SpillKind::Store {
        reg,
        slot,
        class: RegisterClass::FP,
        ..
      } => self.emit_str_fp_sp(FpRegister::new(*reg), *slot * STACK_SLOT_SIZE),
      SpillKind::Load {
        reg,
        slot,
        class: RegisterClass::FP,
        vid,
      } => {
        self.emit_ldr_fp_sp(FpRegister::new(*reg), *slot * STACK_SLOT_SIZE);

        if let Some(fn_start) = self.current_fn_start {
          self
            .fp_reload_overrides
            .insert((fn_start as u32, *vid), *reg);
        }
      }
    }
  }

  /// Emit spill ops for instruction `idx` with given
  /// timing (before or after).
  fn emit_spills(&mut self, idx: usize, timing: EmitTiming) {
    if self.reg_alloc.is_none() || idx + 1 >= self.spill_offsets.len() {
      return;
    }

    let start = self.spill_offsets[idx] as usize;
    let end = self.spill_offsets[idx + 1] as usize;

    // Per-insn bucket is tiny (typically 0–5 entries),
    // so the inline timing filter is cheap and avoids a
    // second offset table.
    for k in start..end {
      let op = &self.reg_alloc.as_ref().unwrap().spill_ops[k];

      if op.timing != timing {
        continue;
      }

      let kind = op.kind.clone();

      self.emit_spill_op(&kind);
    }
  }

  /// Load a 64-bit immediate into a register using
  /// MOV + MOVK sequence.
  /// Byte-size of a value of the given ty, as the
  /// runtime / ABI sees it. Resolves against the
  /// tychecker's canonical TyId registration order
  /// (see `TyChecker::new`). Pointer-backed types
  /// (strings, tuples, structs, arrays) count as one
  /// 8-byte word — the value in a register is the
  /// pointer itself.
  fn size_of_ty(&self, ty_id: TyId) -> u32 {
    match ty_id.0 {
      1 => 0,     // Unit — no bytes.
      2 => 1,     // Bool.
      3 => 4,     // Char (Unicode scalar, u32).
      4 | 5 => 8, // Str / Bytes — fat pointer collapsed to one word
      // at the channel ABI (producer writes the pointer,
      // consumer reads it; len lives with the heap data).
      6 | 11 => 1,      // S8 / U8.
      7 | 12 => 2,      // S16 / U16.
      8 | 13 | 10 => 4, // S32 / U32 / IntArch (aligned 4-byte default).
      9 | 14 => 8,      // S64 / U64.
      15 => 4,          // F32.
      16 | 17 => 8,     // F64 / FloatArch.
      _ => 8,           // Pointers, enums, struct handles — one word.
    }
  }

  fn emit_mov_imm_64(&mut self, reg: Register, value: u64) {
    if value <= 65535 {
      self.emitter.emit_mov_imm(reg, value as u16);
    } else {
      self.emitter.emit_mov_imm(reg, (value & 0xFFFF) as u16);

      if (value >> 16) & 0xFFFF != 0 {
        self
          .emitter
          .emit_movk(reg, ((value >> 16) & 0xFFFF) as u16, 16);
      }

      if (value >> 32) & 0xFFFF != 0 {
        self
          .emitter
          .emit_movk(reg, ((value >> 32) & 0xFFFF) as u16, 32);
      }

      if (value >> 48) & 0xFFFF != 0 {
        self
          .emitter
          .emit_movk(reg, ((value >> 48) & 0xFFFF) as u16, 48);
      }
    }
  }

  /// Emit `ADD dst, SP, #offset`.
  ///
  /// Slow path materializes the offset into `dst` itself —
  /// never X16. Earlier revisions used X16 as a hidden
  /// temp, which silently corrupted any caller-held value
  /// in X16 (e.g. a freshly-built tag word about to be
  /// stored). `dst` is always a caller-supplied scratch in
  /// every call site, so reusing it is safe.
  fn emit_add_sp_offset(&mut self, dst: Register, offset: u32) {
    if offset <= 4095 {
      self.emitter.emit_add_imm(dst, SP, offset as u16);
    } else {
      self.emit_mov_imm_64(dst, offset as u64);
      self.emitter.emit_add_ext(dst, SP, dst);
    }
  }

  /// Moves the stack pointer by `bytes`, a multiple of 16. X16 is
  /// scratch when the amount is past the immediate range.
  fn emit_sp_adjust(&mut self, direction: SpAdjust, bytes: u32) {
    match (direction, u16::try_from(bytes)) {
      (SpAdjust::Reserve, Ok(bytes)) => {
        self.emitter.emit_sub_imm(SP, SP, bytes)
      }
      (SpAdjust::Release, Ok(bytes)) => {
        self.emitter.emit_add_imm(SP, SP, bytes)
      }
      (SpAdjust::Reserve, Err(_)) => {
        self.emit_mov_imm_64(X16, bytes as u64);
        self.emitter.emit_sub_ext(SP, SP, X16);
      }
      (SpAdjust::Release, Err(_)) => {
        self.emit_mov_imm_64(X16, bytes as u64);
        self.emitter.emit_add_ext(SP, SP, X16);
      }
    }
  }

  /// Bring the result of an arithmetic operation in `reg` back
  /// to the width of `ty_id`. The operation ran on the whole
  /// register, so only the bits above the type's width can be
  /// wrong. A type that fills the register needs nothing.
  fn emit_wrap_to_type(&mut self, reg: Register, ty_id: TyId) {
    self.emit_extend_in_place(reg, NarrowInt::of(ty_id.0));
  }

  /// Extend `reg` over itself from the width of `narrow`, by
  /// its signedness. `None` is a value that fills the register.
  fn emit_extend_in_place(&mut self, reg: Register, narrow: Option<NarrowInt>) {
    match narrow {
      Some(NarrowInt {
        bits,
        is_signed: true,
      }) => self.emitter.emit_sign_extend(reg, reg, bits),
      Some(NarrowInt {
        bits,
        is_signed: false,
      }) => self.emitter.emit_zero_extend(reg, reg, bits),
      None => {}
    }
  }

  /// Extends a value just loaded as a whole word from a slot the
  /// runtime filled at the type's memory width. The bytes past
  /// that width are stale, so the element's own bits are extended
  /// over them by its signedness.
  fn emit_extend_memory_value(&mut self, reg: Register, ty_id: TyId) {
    self.emit_extend_in_place(reg, NarrowInt::in_memory(ty_id.0));
  }

  /// Emit `LDR dst, [base, #offset]` for any offset. Past the
  /// encodable range the address is computed in `dst`, which may
  /// be `base`: a load reads its base before it writes.
  fn emit_ldr_at(&mut self, dst: Register, base: Register, offset: u32) {
    if offset <= MAX_SCALED_STORE_OFFSET && offset.is_multiple_of(8) {
      self.emitter.emit_ldr(dst, base, offset as i16);

      return;
    }

    self.emit_add_offset(dst, base, offset);
    self.emitter.emit_ldr(dst, dst, 0);
  }

  /// Read one word in each stretch of the `frame` bytes about to
  /// be taken below `SP`, from the top down.
  ///
  /// A stack ends in a closed page, and running into it is how an
  /// overflow is caught. A frame larger than that page can step
  /// over it: its first access may land past the page, in memory
  /// that belongs to another task. Touching the frame top down
  /// makes the closed page the first thing an overflow meets.
  ///
  /// The loop runs before the frame is taken, when `X16` and
  /// `X17` are free. It overwrites both and leaves `SP` alone.
  fn emit_stack_probe(&mut self, frame: u32) {
    let stretches = frame / STACK_PROBE_STRIDE;

    if stretches == 0 {
      return;
    }

    self.emitter.emit_add_imm(X16, SP, 0);
    self.emit_mov_imm_64(X17, u64::from(stretches));

    let loop_start = self.emitter.current_offset() as i32;

    self
      .emitter
      .emit_sub_imm(X16, X16, STACK_PROBE_STRIDE as u16);
    self.emitter.emit_ldr(XZR, X16, 0);
    self.emitter.emit_sub_imm(X17, X17, 1);

    let branch = self.emitter.current_offset() as i32;

    self.emitter.emit_cbnz(X17, loop_start - branch);
  }

  /// Emit `LDR Dt, [base, #offset]` for any offset. Past the
  /// encodable range the address is computed in `X16`, which may
  /// be `base`.
  fn emit_ldr_fp_at(&mut self, dst: FpRegister, base: Register, offset: u32) {
    if offset <= MAX_SCALED_STORE_OFFSET && offset.is_multiple_of(8) {
      self.emitter.emit_ldr_fp(dst, base, offset as u16);

      return;
    }

    self.emit_add_offset(X16, base, offset);
    self.emitter.emit_ldr_fp(dst, X16, 0);
  }

  /// Emit `STR Dt, [base, #offset]` for any offset. Past the
  /// encodable range the address is computed in `X16`, which may
  /// be the base when the caller is done with that address.
  fn emit_str_fp_at(&mut self, src: FpRegister, word: WordAddress) {
    let WordAddress { base, offset } = word;

    if offset <= MAX_SCALED_STORE_OFFSET && offset.is_multiple_of(8) {
      self.emitter.emit_str_fp(src, base, offset as u16);

      return;
    }

    self.emit_add_offset(X16, base, offset);
    self.emitter.emit_str_fp(src, X16, 0);
  }

  /// Emit `STR src, [base, #offset]` for any offset. Past the
  /// encodable range the address is computed in `scratch`. It may
  /// be the base when the caller is done with that address, and it
  /// is never `src`.
  fn emit_str_at(
    &mut self,
    src: Register,
    word: WordAddress,
    scratch: Register,
  ) {
    let WordAddress { base, offset } = word;

    if offset <= MAX_SCALED_STORE_OFFSET && offset.is_multiple_of(8) {
      self.emitter.emit_str(src, base, offset as i16);

      return;
    }

    debug_assert!(scratch != src, "the scratch would overwrite the value");

    self.emit_add_offset(scratch, base, offset);
    self.emitter.emit_str(src, scratch, 0);
  }

  /// Emit `ADD dst, src, #bytes` for any amount, with no scratch
  /// register: one add takes 16 bits, so a larger amount is added
  /// in several.
  fn emit_add_offset(&mut self, dst: Register, src: Register, bytes: u32) {
    let mut from = src;
    let mut rest = bytes;

    loop {
      let chunk = rest.min(u32::from(u16::MAX));

      self.emitter.emit_add_imm(dst, from, chunk as u16);

      from = dst;
      rest -= chunk;

      if rest == 0 {
        break;
      }
    }
  }

  /// An unconditional branch to the label `target`, resolved
  /// once every label has a position.
  fn emit_jump_to_label(&mut self, target: u32) {
    self
      .branch_fixups
      .push((self.emitter.current_offset(), target));

    self.emitter.emit_b(0);
  }

  /// Compares `reg`, one of the two scratch registers, with an
  /// enum discriminant. A discriminant past the 12-bit compare
  /// immediate goes through the other scratch register.
  fn emit_cmp_discriminant(&mut self, reg: Register, discriminant: u32) {
    if discriminant <= MAX_COMPARE_IMMEDIATE {
      self.emitter.emit_cmp_imm(reg, discriminant as u16);

      return;
    }

    let scratch = if reg == X16 { X17 } else { X16 };

    self.emit_mov_imm_64(scratch, discriminant as u64);
    self.emitter.emit_cmp(reg, scratch);
  }

  /// Emit `STR src, [SP, #offset]`. Falls back to a
  /// computed address through a scratch register when the
  /// offset overflows the inline-encodable range.
  ///
  /// `emit_str` accepts an `i16` scaled by 8, so any
  /// 8-byte-aligned offset up to 32760 fits the fast
  /// path. Above that — or for unaligned offsets — fall
  /// through to a materialized address in a scratch
  /// register that must not alias `src` (the value being
  /// stored). The scratch is X17 when `src` is X16 and
  /// X16 otherwise.
  fn emit_str_sp(&mut self, src: Register, offset: u32) {
    if offset <= 32760 && offset.is_multiple_of(8) {
      self.emitter.emit_str(src, SP, offset as i16);
    } else {
      let scratch = if src == X16 { X17 } else { X16 };

      self.emit_add_sp_offset(scratch, offset);
      self.emitter.emit_str(src, scratch, 0);
    }
  }

  /// Emit `LDR dst, [SP, #offset]`. Mirror of
  /// `emit_str_sp`: scaled imm12 reaches 32760, anything
  /// past that or unaligned routes through a scratch
  /// address. Uses `dst` as the scratch since LDR reads
  /// the base before writing the destination.
  fn emit_ldr_sp(&mut self, dst: Register, offset: u32) {
    if offset <= 32760 && offset.is_multiple_of(8) {
      self.emitter.emit_ldr(dst, SP, offset as i16);
    } else {
      self.emit_add_sp_offset(dst, offset);
      self.emitter.emit_ldr(dst, dst, 0);
    }
  }

  /// Emit `STR src, [SP, #offset]` for an FP register.
  /// Same address-range and aliasing rules as
  /// `emit_str_sp` — large or unaligned offsets route
  /// through an X16/X17 GP scratch (FP stores can't take
  /// a GP source, so the scratch only holds the address
  /// and never aliases `src`).
  fn emit_str_fp_sp(&mut self, src: FpRegister, offset: u32) {
    if offset <= 32760 && offset.is_multiple_of(8) {
      self.emitter.emit_str_fp(src, SP, offset as u16);
    } else {
      self.emit_add_sp_offset(X16, offset);
      self.emitter.emit_str_fp(src, X16, 0);
    }
  }

  /// Emit `LDR dst, [SP, #offset]` for an FP register.
  fn emit_ldr_fp_sp(&mut self, dst: FpRegister, offset: u32) {
    if offset <= 32760 && offset.is_multiple_of(8) {
      self.emitter.emit_ldr_fp(dst, SP, offset as u16);
    } else {
      self.emit_add_sp_offset(X16, offset);
      self.emitter.emit_ldr_fp(dst, X16, 0);
    }
  }

  // --- Code generation ---

  /// Generates `ARM64` code from SIR.
  pub fn generate(&mut self, sir: &Sir) -> Artifact {
    // Run register allocation before codegen. The type
    // view is forwarded so the allocator can budget for
    // nested-struct returns (deep-copy at the call site
    // needs more slots than the parent's flat field
    // count).
    let type_view = self.type_view.map(|v| (v.tys, v.ty_table));
    self.reg_alloc = Some(RegAlloc::allocate(AllocInput {
      insns: &sir.instructions,
      next_value_id: sir.next_value_id,
      interner: self.interner,
      type_view,
      vec_elem_tys: &sir.vec_elem_tys,
    }));

    let insns = &sir.instructions;

    // Build per-insn offset table into the (sorted)
    // spill_ops. `spill_offsets[i]` = first spill_op
    // index whose `insn_idx == i`; `spill_offsets[n]` =
    // total spill count. One linear pass.
    {
      let n = insns.len();
      let spill_ops = self
        .reg_alloc
        .as_ref()
        .map(|a| a.spill_ops.as_slice())
        .unwrap_or(&[]);

      self.spill_offsets.clear();
      self.spill_offsets.reserve(n + 1);

      let mut spill_cursor = 0_usize;

      for insn_idx in 0..n {
        while spill_cursor < spill_ops.len()
          && spill_ops[spill_cursor].insn_idx < insn_idx
        {
          spill_cursor += 1;
        }

        self.spill_offsets.push(spill_cursor as u32);
      }

      self.spill_offsets.push(spill_ops.len() as u32);
    }

    // Reuse the deep-slot map regalloc already built. It
    // ran the same FunDef → StructConstruct → Return scan
    // (with the same `aggregate_words` recursion) to
    // budget stack space; copying the map shares one
    // source of truth. No SIR re-scan.
    if let Some(reg_alloc) = self.reg_alloc.as_ref() {
      self.struct_return_fns = reg_alloc.struct_return_fns.clone();
      self.enum_payload_struct_fields =
        reg_alloc.enum_payload_struct_fields.clone();
    }

    self.vec_elem_tys = sir.vec_elem_tys.clone();
    self.int_bases = sir.int_bases.clone();

    // Pre-pass: harvest per-pack `#link` paths. Must run
    // BEFORE the fused walk below because that walk
    // resolves each `pub ffi`'s dylib path by looking up
    // its declaring pack — and the pack's `#link` may
    // appear after some of its `pub ffi` declarations in
    // the SIR stream (preload modules go first; ordering
    // within a pack isn't guaranteed).
    let mut pack_dylib: HashMap<Symbol, String> = HashMap::default();

    for insn in insns.iter() {
      // Resolution + diagnostic happened at executor
      // time — codegen just reads the pre-resolved path.
      if let Insn::PackLink {
        pack,
        resolution: zo_sir::LinkResolution::Resolved(sym),
        ..
      } = insn
      {
        let path = self.interner.get(*sym).to_owned();

        // Fan the dylib path out to every ancestor pack
        // of `pack`. A `#link` in `provider/raylib/rcore.zo`
        // emits `Insn::PackLink { pack: raylib::rcore }`,
        // but sibling files (`rshape.zo`, `rtext.zo`)
        // have `Insn::FunDef.owning_pack = raylib::rshape`
        // etc. Without this fan-out, sibling FFIs would
        // miss the link and dyld would fail at runtime
        // (`Symbol not found: _DrawCircle`). Mirrors the
        // old folder-as-pack semantics where every file
        // under `provider/raylib/` shared one identity —
        // now expressed as a parent-walk over the
        // compound pack symbol.
        let pack_str = self.interner.get(*pack);
        let mut current: &str = pack_str;

        loop {
          if let Some(ancestor_sym) = self.interner.symbol(current) {
            pack_dylib.insert(ancestor_sym, path.clone());
          }

          match current.rsplit_once("::") {
            Some((parent, _)) => current = parent,
            None => break,
          }
        }
      }
    }

    // Single-walk pre-pass: collect FFI signatures + bind
    // each `pub ffi` to its declaring pack's `#link` dylib
    // path. Reads `owning_pack` from the FunDef itself
    // (set by the executor at emit time) instead of
    // tracking the most recent `PackDecl` positionally —
    // the positional model misattributed top-level user
    // FFIs to whichever preload pack landed last in the
    // merged SIR (`misato` / `sqlite`), routing user
    // symbols to the wrong dylib.
    //
    // `ffi_sigs` feeds the generic AAPCS dispatch fallback
    // (`_` arm of `Insn::Call`). `extern_dylib_paths`
    // feeds the linker's `LC_LOAD_DYLIB` routing.

    // Record every user-defined function's pack-qualified
    // identity up front. A call can forward-reference its
    // callee, so the `Insn::Call` dispatch can't wait for
    // the emit walk to register the body. This lets a user
    // `check` (in its own pack) out-vote the `assert::check`
    // intrinsic arm that shares its bare name.
    for insn in insns.iter() {
      if let Insn::FunDef {
        name,
        kind: FunctionKind::UserDefined,
        owning_pack,
        ..
      } = insn
      {
        self.user_fn_keys.insert((*name, *owning_pack));
      }
    }

    for insn in insns.iter() {
      if let Insn::FunDef {
        name,
        kind: FunctionKind::Intrinsic,
        params,
        return_ty,
        link_name,
        owning_pack,
        ..
      } = insn
      {
        self.ffi_sigs.insert(
          *name,
          FfiSig {
            params: params.iter().map(|(_, ty)| *ty).collect(),
            return_ty: *return_ty,
          },
        );

        if let Some(ln) = link_name {
          self.ffi_link_names.insert(*name, *ln);
        }

        // Walk up the FFI's pack ancestors to find a
        // matching `#link` entry. With the link's
        // fan-out (above), a `#link` declared in
        // `raylib::rcore` makes pack_dylib hold entries
        // at `raylib::rcore` AND `raylib`. Sibling FFIs
        // in `raylib::rshape` direct-lookup misses, but
        // walking up to `raylib` (the common parent)
        // hits. The combined fan-out + walk-up meet at
        // the closest ancestor under which the link
        // was declared.
        if let Some(pk) = owning_pack {
          let pk_str = self.interner.get(*pk);
          let mut current: &str = pk_str;

          loop {
            let resolved = self
              .interner
              .symbol(current)
              .and_then(|s| pack_dylib.get(&s));

            if let Some(path) = resolved {
              let c_sym = c_sym_for(self.interner, *name, *link_name);

              self.extern_dylib_paths.insert(c_sym, path.clone());

              break;
            }

            match current.rsplit_once("::") {
              Some((parent, _)) => current = parent,
              None => break,
            }
          }
        }
      }
    }

    // Pre-pass: collect `ArrayTyDef` and `MapTyDef`
    // metadata so the typed-write dispatchers can look
    // up element / scalar info regardless of where the
    // definitions land in the stream.
    for insn in insns.iter() {
      match insn {
        Insn::ArrayTyDef {
          array_ty,
          elem_ty,
          size,
        } => {
          self.array_metas.insert(
            array_ty.0,
            ArrayMeta {
              elem_ty: *elem_ty,
              size: *size,
            },
          );
        }
        Insn::MapTyDef {
          map_ty,
          key_fmt,
          val_fmt,
        } => {
          self.map_metas.insert(map_ty.0, (*key_fmt, *val_fmt));
        }
        Insn::VecTyDef { vec_ty, elem_fmt } => {
          self.vec_metas.insert(vec_ty.0, *elem_fmt);
        }
        Insn::SetTyDef { set_ty, key_fmt } => {
          self.set_metas.insert(set_ty.0, *key_fmt);
        }
        _ => {}
      }
    }

    // Pre-pass: assign each `Template`-bound reactive
    // symbol a slot id, and capture its first-store ty_id
    // as the `is_str` tag — without it `refresh_bindings`
    // would route string slots through `STATE` (i64) and
    // render the decimal of the buffer pointer.
    self.reactive_slots.clear();
    self.template_text_bindings.clear();
    self.reactive_arr_slots.clear();
    self.reactive_row_slots.clear();
    self.template_list_bindings.clear();
    self.template_conditional_bindings.clear();
    self.template_computed_bindings.clear();
    self.template_attr_bindings.clear();

    let mut sym_first_store_ty: HashMap<Symbol, TyId> = HashMap::default();

    for insn in insns.iter() {
      if let Insn::Store { name, ty_id, .. } = insn {
        sym_first_store_ty.entry(*name).or_insert(*ty_id);
      }
    }

    for insn in insns.iter() {
      let Insn::Template {
        id,
        commands,
        bindings,
        ..
      } = insn
      else {
        continue;
      };

      let mut entries: Vec<(u32, u32, SlotKind)> =
        Vec::with_capacity(bindings.text.len());

      for &(cmd_idx, sym) in &bindings.text {
        let slot = self.reactive_slot_for(sym);
        let kind = sym_first_store_ty
          .get(&sym)
          .map(|t| self.reactive_slot_kind(*t))
          .unwrap_or(SlotKind::Int);

        entries.push((cmd_idx as u32, slot, kind));
      }

      self.template_text_bindings.insert(*id, entries);

      // Reserve a state cell for every event-handler-written
      // mutable, including ones no binding displays. Without this
      // the `state_init` count omits them and the handler's write
      // / read lands past the allocated cells.
      for &sym in &bindings.state_vars {
        self.reactive_slot_for(sym);
      }

      // Attribute-bound `mut`s (e.g. `value={input_val}`) and
      // computed-binding captures must survive across events, so
      // they get reactive slots too — their writes then route
      // through `zo_state_set*` instead of an event-local frame.
      // Each attr binding is also recorded so the runtime can
      // re-apply it (`AttrBindingAbi`); `attr_idx` is the
      // attribute's position within its element's `attrs`.
      let mut attr_entries: Vec<(u32, u32, u32, SlotKind)> = Vec::new();

      for (cmd_idx, attr) in &bindings.attrs {
        let Attr::Dynamic { var, .. } = attr else {
          continue;
        };

        let slot = self.reactive_slot_for(Symbol(*var));
        let attr_idx = commands.get(*cmd_idx).and_then(|cmd| match cmd {
          UiCommand::Element { attrs, .. } => attrs.iter().position(
            |a| matches!(a, Attr::Dynamic { var: v, .. } if v == var),
          ),
          _ => None,
        });

        if let Some(attr_idx) = attr_idx {
          let kind = sym_first_store_ty
            .get(&Symbol(*var))
            .map(|t| self.reactive_slot_kind(*t))
            .unwrap_or(SlotKind::Int);

          attr_entries.push((*cmd_idx as u32, attr_idx as u32, slot, kind));
        }
      }

      if !attr_entries.is_empty() {
        self.template_attr_bindings.insert(*id, attr_entries);
      }

      // Computed bindings: each `{expr}` resolves its reactive deps
      // to slots (so the load/store rewrites fire inside the
      // `__interp_N` closure) and embeds the dep-slot list as a
      // postcard blob so the runtime can register the dirty edges.
      let mut computed_entries = Vec::with_capacity(bindings.computed.len());

      for (cmd_idx, computed) in &bindings.computed {
        let dep_slots: Vec<u32> = computed
          .captures
          .iter()
          .map(|&sym| self.reactive_slot_for(sym))
          .collect();

        let deps_bytes = codec::encode_payload(&dep_slots).unwrap_or_default();
        let deps_len = deps_bytes.len() as u32;
        let deps_sym = Symbol(RECIPE_BLOB_SYM_BASE + self.next_recipe_blob);

        self.next_recipe_blob += 1;
        self.template_data.push((deps_sym, deps_bytes));

        computed_entries.push(ComputedBindingEntry {
          cmd_idx: *cmd_idx as u32,
          closure: computed.closure_name,
          deps_sym,
          deps_len,
        });
      }

      if !computed_entries.is_empty() {
        self
          .template_computed_bindings
          .insert(*id, computed_entries);
      }

      // List bindings: the `items_var` is a reactive `[]str`
      // array (its slot lives in `ARR_STATE`). Embed the per-item
      // recipe as a postcard blob and record the binding so
      // `emit_render_call` can emit its `ListBindingAbi` entry.
      let mut list_entries = Vec::with_capacity(bindings.list.len());

      for (cmd_idx, list) in &bindings.list {
        let items_slot = self.reactive_slot_for(list.items_var);

        self.reactive_arr_slots.insert(list.items_var);

        let recipe = convert_list_recipe(&list.item_template);

        // A field-sentinel Text (`{item.field}`) means struct rows —
        // the same signal the runtime's `recipe_is_rows` reads — so
        // this list's edits route to the row store.
        if recipe.iter().any(|cmd| {
          matches!(cmd, UiCommand::Text(text)
            if zo_ui_protocol::list_item_field_index(text).is_some())
        }) {
          self.reactive_row_slots.insert(list.items_var);
        }

        let recipe_bytes = codec::encode(&recipe).unwrap_or_default();
        let recipe_len = recipe_bytes.len() as u32;
        let recipe_sym = Symbol(RECIPE_BLOB_SYM_BASE + self.next_recipe_blob);

        self.next_recipe_blob += 1;
        self.template_data.push((recipe_sym, recipe_bytes));

        list_entries.push(ListBindingEntry {
          cmd_idx: *cmd_idx as u32,
          items_slot,
          recipe_sym,
          recipe_len,
        });
      }

      if !list_entries.is_empty() {
        self.template_list_bindings.insert(*id, list_entries);
      }

      // Tier-2 conditionals: resolve the condition + branch-text
      // symbols to slots, embed both branch blobs as one postcard
      // `ConditionalPayload`, and record the region for the
      // context emission.
      let mut conditional_entries =
        Vec::with_capacity(bindings.conditional.len());

      for cond in &bindings.conditional {
        let slot = self.reactive_slot_for(cond.var);

        let resolve_texts = |this: &mut Self, texts: &[(usize, Symbol)]| {
          texts
            .iter()
            .map(|(idx, sym)| {
              let text_slot = this.reactive_slot_for(*sym);
              let is_str = sym_first_store_ty
                .get(sym)
                .is_some_and(|t| t.0 == STR_TYPE_ID);

              (*idx as u32, text_slot, is_str)
            })
            .collect::<Vec<(u32, u32, bool)>>()
        };

        let payload = zo_ui_protocol::ConditionalPayload {
          on_true: cond.on_true.clone(),
          true_text: resolve_texts(self, &cond.true_text),
          on_false: cond.on_false.clone(),
          false_text: resolve_texts(self, &cond.false_text),
        };
        let payload_bytes = codec::encode_payload(&payload).unwrap_or_default();
        let payload_len = payload_bytes.len() as u32;
        let payload_sym = Symbol(RECIPE_BLOB_SYM_BASE + self.next_recipe_blob);

        self.next_recipe_blob += 1;
        self.template_data.push((payload_sym, payload_bytes));

        conditional_entries.push(ConditionalBindingEntry {
          cmd_idx: cond.cmd_idx as u32,
          len: cond.len as u32,
          slot,
          payload_sym,
          payload_len,
        });
      }

      if !conditional_entries.is_empty() {
        self
          .template_conditional_bindings
          .insert(*id, conditional_entries);
      }
    }

    // Pre-pass companion: find every function whose body
    // touches a reactive symbol. The inserted state-helper
    // `bl`s clobber X30, so those functions need a
    // non-leaf prologue/epilogue regardless of what the
    // allocator's `has_calls` said.
    self.fns_needing_calls.clear();
    {
      let mut current_fn: Option<InsnIdx> = None;

      for (i, insn) in insns.iter().enumerate() {
        match insn {
          Insn::FunDef { .. } => {
            current_fn = Some(InsnIdx(i as u32));
          }
          Insn::Load {
            src: LoadSource::Local(sym),
            ..
          } => {
            if self.reactive_slots.contains_key(sym)
              && let Some(start) = current_fn
            {
              self.fns_needing_calls.insert(start);
            }
          }
          Insn::Store { name, .. } => {
            if self.reactive_slots.contains_key(name)
              && let Some(start) = current_fn
            {
              self.fns_needing_calls.insert(start);
            }
          }
          // A reactive `arr.push` lowers to `bl _zo_state_arr_push`,
          // which clobbers X30 just like the scalar state helpers.
          Insn::ArrayPush {
            owner: Some(sym), ..
          } => {
            if self.reactive_arr_slots.contains(sym)
              && let Some(start) = current_fn
            {
              self.fns_needing_calls.insert(start);
            }
          }
          _ => {}
        }
      }
    }

    // Whole-SIR pre-pass for top-level / pre-FunDef code
    // paths that consult `value_def_idx`. The per-FunDef
    // arm in `translate_insn` rebuilds the map scoped to
    // each function — required because ValueId counters
    // reset per function and the flat map would alias.
    self.reset_value_def_idx();

    for (i, insn) in insns.iter().enumerate() {
      let idx = InsnIdx(i as u32);

      match insn {
        Insn::ConstInt { dst, .. }
        | Insn::ConstFloat { dst, .. }
        | Insn::ConstBool { dst, .. }
        | Insn::Load { dst, .. }
        | Insn::FnAddr { dst, .. } => {
          self.value_def_insert(*dst, idx);
        }
        _ => {}
      }
    }

    for (idx, insn) in insns.iter().enumerate() {
      self.current_emit_idx = idx;
      self.emit_spills(idx, EmitTiming::Before);
      self.translate_insn(insn, idx, insns);
      self.emit_spills(idx, EmitTiming::After);
    }

    // Patch forward-reference call fixups. Closures may
    // appear after their call sites in the SIR stream.
    for (fixup_pos, func_name) in &self.call_fixups {
      let Some(&func_offset) = self.functions.get(func_name) else {
        panic!(
          "call to an unplaced function `{}`",
          self.interner.get(func_name.0),
        );
      };

      let offset = func_offset as i32 - *fixup_pos as i32;

      self.emitter.patch_bl(*fixup_pos, offset);
    }

    // Generate _zo_ui_entry_point if we have templates.
    if self.has_templates {
      // Order matters: dispatchers reference user-emitted
      // handler functions via `function_addr_fixups`, so
      // they must run AFTER the FunDef pass — which
      // happened above in `translate_insn` — but BEFORE
      // we hand off `self.functions` to the layout pass.
      self.generate_template_dispatchers();
      self.generate_ui_entry_point();
    }

    // Drop `LC_LOAD_DYLIB` entries for FFI symbols that
    // were declared (via `pub ffi` in a preload pack) but
    // never actually called. Each unused entry costs dyld
    // a full image mapping + init at process startup —
    // ~20-25ms on macOS for a 60+ MB dylib. Programs that
    // import a pack purely for its types (without calling
    // its FFI surface) get the startup back.
    //
    // `extern_used_set` is the ground truth: a symbol is
    // there iff `emit_extern_call` (or the FFI dispatch
    // arm) actually emitted a `bl` to it.
    self
      .extern_dylib_paths
      .retain(|sym, _| self.extern_used_set.contains(sym));

    // Emit libm stubs at end of code section. Each stub is
    // 12 bytes (3 instructions): ADRP X16, page; LDR X16,
    // [X16, off]; BR X16. The actual page/offset values are
    // placeholders — they get patched in generate_macho()
    // once we know the final GOT layout.
    for i in 0..self.extern_used.len() {
      let sym = self.extern_used[i].clone();
      let offset = self.emitter.current_offset();

      self.extern_stub_offsets.insert(sym, offset);

      // ADRP X16, 0 — placeholder, patched later.
      self.emitter.emit_adrp(X16, 0);
      // LDR X16, [X16, #0] — placeholder, patched later.
      self.emitter.emit_ldr(X16, X16, 0);
      // BR X16
      self.emitter.emit_br(X16);
    }

    // Fix up libm BL instructions to target stubs.
    // Both BL and stub are in the same code section,
    // so this is a simple PC-relative patch.
    let extern_fixups = std::mem::take(&mut self.extern_fixups);

    let mut code = self.emitter.code();

    for (fixup_pos, c_sym) in &extern_fixups {
      let Some(&stub_off) = self.extern_stub_offsets.get(c_sym) else {
        panic!("call to an external symbol with no stub `{c_sym}`");
      };

      let relative = (stub_off as i32 - *fixup_pos as i32) >> 2;

      assert!(
        (-IMM26_REACH..IMM26_REACH).contains(&relative),
        "call of {relative} instructions has no encoding",
      );

      let pos = *fixup_pos as usize;
      let insn = BL_OPCODE | ((relative as u32) & FIXUP_IMM26_MASK);

      code[pos..pos + 4].copy_from_slice(&insn.to_le_bytes());
    }

    self.extern_fixups = extern_fixups;

    // Build the vtable blobs now that every FunDef has
    // been laid out. `vtable_fixups` recorded here are
    // resolved a few lines down once `vtable_blob_starts`
    // knows each blob's final position in `code`.
    {
      let defs = std::mem::take(&mut self.abstract_defs);
      let impls = std::mem::take(&mut self.abstract_impls);

      self.emit_vtables(&defs, &impls);

      self.abstract_defs = defs;
      self.abstract_impls = impls;
    }

    let mut string_offsets = HashMap::default();
    let mut template_offsets = HashMap::default();
    let mut vtable_offsets: HashMap<Symbol, usize> = HashMap::default();
    let mut current_offset = code.len();

    for (symbol, bytes) in &self.string_data {
      string_offsets.insert(*symbol, current_offset);

      current_offset += bytes.len();
    }

    for (symbol, bytes) in &self.template_data {
      template_offsets.insert(*symbol, current_offset);

      current_offset += bytes.len();
    }

    // Vtables ride the TEXT-trailing pattern. Each blob
    // must be 8-byte aligned — every slot is read via
    // `LDR Xn, [base, #imm]` which traps on unaligned
    // effective addresses.
    if !self.vtable_data.is_empty() {
      let misalign = current_offset & 7;
      if misalign != 0 {
        current_offset += 8 - misalign;
      }
    }

    for (symbol, bytes) in &self.vtable_data {
      vtable_offsets.insert(*symbol, current_offset);

      current_offset += bytes.len();
    }

    // Apply user-function-address fixups: each address
    // placeholder receives its function's code offset.
    for (fixup_pos, callee) in &self.function_addr_fixups {
      let Some(&target_offset) = self.functions.get(callee) else {
        panic!(
          "address of an unplaced function `{}`",
          self.interner.get(callee.0),
        );
      };

      patch_text_address(&mut code, *fixup_pos, target_offset);
    }

    // Apply string fixups.
    for (fixup_pos, symbol) in &self.string_fixups {
      let Some(&target_offset) = string_offsets
        .get(symbol)
        .or_else(|| template_offsets.get(symbol))
      else {
        panic!("address of an unplaced data blob {symbol:?}");
      };

      patch_text_address(&mut code, *fixup_pos, target_offset as u32);
    }

    // Apply branch fixups. A conditional branch reaches 1 MiB.
    // One that falls short is left alone and reported through
    // `needs_far_branches`: the caller generates the program
    // again with the far form.
    let mut needs_far_branches = false;

    for (fixup_pos, target_label) in &self.branch_fixups {
      let Some(&label_offset) = self.labels.get(target_label) else {
        panic!("branch to an unplaced label {target_label}");
      };

      let relative = (label_offset as i32 - *fixup_pos as i32) >> 2;
      let pos = *fixup_pos as usize;
      let existing = u32::from_le_bytes(code[pos..pos + 4].try_into().unwrap());

      let patched = if existing & B_FIXUP_MASK == B_FIXUP_OPCODE {
        assert!(
          (-IMM26_REACH..IMM26_REACH).contains(&relative),
          "jump of {relative} instructions has no encoding",
        );

        B_FIXUP_OPCODE | ((relative as u32) & FIXUP_IMM26_MASK)
      } else if !(-IMM19_REACH..IMM19_REACH).contains(&relative) {
        needs_far_branches = true;

        continue;
      } else if existing & CBZ_FIXUP_MASK == CBZ_FIXUP_OPCODE {
        let sf_and_op = existing & 0xFF000000;
        let rt = existing & INSN_RD_MASK;

        sf_and_op | (((relative as u32) & FIXUP_IMM19_MASK) << 5) | rt
      } else if existing & BCOND_FIXUP_MASK == BCOND_FIXUP_OPCODE {
        let cond = existing & INSN_COND_MASK;

        BCOND_FIXUP_OPCODE
          | (((relative as u32) & FIXUP_IMM19_MASK) << 5)
          | cond
      } else {
        panic!("branch fixup on a word that is not a branch: {existing:#x}");
      };

      code[pos..pos + 4].copy_from_slice(&patched.to_le_bytes());
    }

    self.needs_far_branches = needs_far_branches;

    // Vtable address loaders: `Insn::CoerceToDyn` emits an
    // address placeholder, resolved to the vtable's blob offset
    // within the TEXT trailing region.
    for (fixup_pos, vt_sym) in &self.vtable_addr_fixups {
      let Some(&target_offset) = vtable_offsets.get(vt_sym) else {
        panic!("address of an unplaced vtable {vt_sym:?}");
      };

      patch_text_address(&mut code, *fixup_pos, target_offset as u32);
    }

    for (_symbol, bytes) in &self.string_data {
      code.extend_from_slice(bytes);
    }

    for (_symbol, bytes) in &self.template_data {
      code.extend_from_slice(bytes);
    }

    // Mirrors the alignment pad above on `current_offset`
    // so blob positions match `vtable_offsets`.
    if !self.vtable_data.is_empty() {
      let misalign = code.len() & 7;
      if misalign != 0 {
        code.resize(code.len() + (8 - misalign), 0);
      }
    }

    let mut vtable_blob_starts: HashMap<Symbol, usize> = HashMap::default();

    for (symbol, bytes) in &self.vtable_data {
      vtable_blob_starts.insert(*symbol, code.len());
      code.extend_from_slice(bytes);
    }

    // One-shot bare-name → TEXT offset index. Vtable
    // fixups carry method symbols with no owning_pack
    // (apply-method names are pre-mangled as
    // `<Type>::<method>`, so the bare name is already
    // unique). Building this map once turns the per-
    // fixup lookup from O(N) scan into O(1).
    let fun_offset_by_name: HashMap<Symbol, u32> = self
      .functions
      .iter()
      .map(|(&(name, _), &off)| (name, off))
      .collect();

    for fixup in &self.vtable_fixups {
      let blob_start = match vtable_blob_starts.get(&fixup.vtable_sym) {
        Some(&s) => s,
        None => continue,
      };

      let fun_offset = match fun_offset_by_name.get(&fixup.method_key.0) {
        Some(&o) => o as u64,
        None => continue,
      };

      // Slot stores `method_addr − vtable_addr` so the
      // value is invariant under ASLR (both ends slide
      // by the same load bias). `DynDispatch` adds it
      // back to `vtable_addr` at runtime.
      let relative_offset = fun_offset as i64 - blob_start as i64;
      let absolute_slot = blob_start + fixup.slot_offset as usize;

      if absolute_slot + 8 <= code.len() {
        code[absolute_slot..absolute_slot + 8]
          .copy_from_slice(&relative_offset.to_le_bytes());
      }
    }

    Artifact { code }
  }

  /// Hand off codegen state to the linker phase.
  ///
  /// Consumes `self` and the freshly produced `artifact`,
  /// resolves the `main` and `_zo_ui_entry_point` offsets
  /// Emits one vtable blob per `(Abstract, ConcreteType)`
  /// pair in `abstract_impls`. Blob layout:
  /// `[size_of_data : u64][method_0_ptr : u64]..[method_N-1_ptr : u64]`.
  /// Slot 0 is `8` (the inline pointer width every
  /// concrete value carries through the AAPCS); slots
  /// 1..N are zero-initialised placeholders that the
  /// linker fills with `method_addr − vtable_addr`
  /// offsets via `vtable_fixups`. Method order tracks
  /// `impl_entry.methods`, keeping the per-slot index
  /// aligned with `Insn::DynDispatch.method_index`.
  ///
  /// Vtable bytes ride the TEXT-trailing pattern (same
  /// as string / template data); code-side ADR loaders
  /// resolve through `vtable_addr_fixups` at link time.
  pub fn emit_vtables(
    &mut self,
    abstract_defs: &HashMap<Symbol, AbstractDef>,
    abstract_impls: &HashMap<(Symbol, Symbol), AbstractImpl>,
  ) {
    for ((abs_sym, _concrete_sym), impl_entry) in abstract_impls {
      let Some(def) = abstract_defs.get(abs_sym) else {
        continue;
      };
      let n = def.methods.len();
      let blob_len = 8 * (1 + n);
      let mut blob = Vec::with_capacity(blob_len);

      // Slot 0: inline pointer width — every concrete
      // value passed through AAPCS lives as one 8-byte
      // handle (struct heap pointer, primitive value,
      // enum tag). A real `flat_struct_byte_width`
      // helper can replace this when struct layout
      // tracking lands.
      blob.extend_from_slice(&8u64.to_le_bytes());
      blob.resize(blob_len, 0);

      // Slots 1..=N: per-method fixups. `impl_entry
      // .methods[i]` matches the abstract's `methods[i]`
      // by construction (the apply-block parser slices
      // `funs[funs_baseline..]` in declaration order),
      // so the index aligns with
      // `Insn::DynDispatch.method_index`.
      for (i, &method_sym) in impl_entry.methods.iter().take(n).enumerate() {
        self.vtable_fixups.push(VtableSlotFixup {
          vtable_sym: impl_entry.vtable_sym,
          slot_offset: 8 * (1 + i) as u32,
          method_key: (method_sym, None),
        });
      }

      self.vtable_data.push((impl_entry.vtable_sym, blob));
    }
  }

  /// (so the linker doesn't need an interner handle), and
  /// bundles every fixup / symbol table the mach-o
  /// assembler needs into a `MachoLinkObject`. The
  /// resulting object is the only data that crosses the
  /// codegen → linker phase boundary.
  pub fn into_link_object(self, artifact: Artifact) -> MachoLinkObject {
    // Entry-point resolution is flexible on owning_pack:
    // `main` lives under whatever pack the main module
    // belongs to (often the implicit `main` pack derived
    // from the filename). Match by bare name and accept
    // any owning_pack so the linker finds the entry
    // regardless of module-pack identity.
    let main_offset = self.interner.symbol("main").and_then(|s| {
      self
        .functions
        .iter()
        .find(|((name, _), _)| *name == s)
        .map(|(_, off)| *off)
    });

    let ui_entry_offset = if self.has_templates {
      let entry_sym = Symbol(UI_ENTRY_SYMBOL);

      self
        .functions
        .iter()
        .find(|((name, _), _)| *name == entry_sym)
        .map(|(_, off)| *off)
    } else {
      None
    };

    MachoLinkObject {
      code: artifact.code,
      functions: self.functions,
      string_data: self.string_data,
      string_fixups: self.string_fixups,
      function_addr_fixups: self.function_addr_fixups,
      template_data: self.template_data,
      has_templates: self.has_templates,
      extern_used: self.extern_used,
      extern_stub_offsets: self.extern_stub_offsets,
      extern_fixups: self.extern_fixups,
      call_fixups: self.call_fixups,
      main_offset,
      ui_entry_offset,
      extern_dylib_paths: self.extern_dylib_paths,
    }
  }

  /// Generates ARM64 assembly text from SIR for display.
  pub fn generate_asm(&mut self, sir: &Sir) -> String {
    let mut asm = String::new();

    asm.push_str(
      "  .section __TEXT,__text,\
       regular,pure_instructions\n",
    );

    asm.push_str("  .build_version macos, 11, 0\n");
    asm.push_str("  .globl _main\n");
    asm.push_str("  .p2align 2\n");

    for insn in &sir.instructions {
      self.translate_insn_to_text(insn, &mut asm);
    }

    asm
  }

  /// Translate a single SIR instruction to assembly text.
  fn translate_insn_to_text(&mut self, insn: &Insn, asm: &mut String) {
    match insn {
      Insn::FunDef { name, .. } => {
        let func_name = self.interner.get(*name);

        asm.push_str(&format!("\n_{}:\n", func_name));

        self.current_function = Some(*name);
      }
      Insn::ConstInt { value, .. } => {
        if *value <= 65535 {
          asm.push_str(&format!("  mov x0, #{}\n", value));
        } else {
          asm.push_str(&format!("  mov x0, #{}\n", value & 0xFFFF));

          if (*value >> 16) & 0xFFFF != 0 {
            asm.push_str(&format!(
              "  movk x0, #{}, lsl #16\n",
              (*value >> 16) & 0xFFFF
            ));
          }

          if (*value >> 32) & 0xFFFF != 0 {
            asm.push_str(&format!(
              "  movk x0, #{}, lsl #32\n",
              (*value >> 32) & 0xFFFF
            ));
          }

          if (*value >> 48) & 0xFFFF != 0 {
            asm.push_str(&format!(
              "  movk x0, #{}, lsl #48\n",
              (*value >> 48) & 0xFFFF
            ));
          }
        }
      }
      Insn::ConstString { symbol, .. } => {
        let string = self.interner.get(*symbol);

        asm.push_str(&format!("  adr x1, .L_str_{}\n", symbol.as_u32()));
        asm.push_str(&format!("  mov x2, #{}\n", string.len()));
      }
      Insn::Call { name, .. } => {
        let func_name = self.interner.get(*name);

        match func_name {
          "show" | "showln" => {
            asm.push_str("  mov x16, #4  ; write syscall\n");
            asm.push_str("  mov x0, #1   ; stdout\n");
            asm.push_str("  svc #0\n");
          }
          "eshow" | "eshowln" => {
            asm.push_str("  mov x16, #4  ; write syscall\n");
            asm.push_str("  mov x0, #2   ; stderr\n");
            asm.push_str("  svc #0\n");
          }
          "flush" => {
            asm.push_str("  ; flush (no-op)\n");
          }
          "exit" => {
            asm.push_str("  ; exit(code) — code already in x0\n");
            asm.push_str("  mov x16, #1   ; SYS_exit\n");
            asm.push_str("  svc #0\n");
          }
          _ => {
            asm.push_str(&format!("  bl _{}\n", func_name));
          }
        }
      }
      Insn::Return { .. } => {
        asm.push_str("  mov x0, #0\n");
        asm.push_str("  ret\n");
      }
      Insn::BinOp { op, .. } => match op {
        BinOp::Add => asm.push_str("  add x0, x0, x1\n"),
        BinOp::Sub => asm.push_str("  sub x0, x0, x1\n"),
        BinOp::Mul => asm.push_str("  mul x0, x0, x1\n"),
        BinOp::Div => asm.push_str("  sdiv x0, x0, x1\n"),
        _ => asm.push_str(&format!("  ; TODO: {:?}\n", op)),
      },
      _ => {
        asm.push_str(&format!("  ; TODO: {:?}\n", insn));
      }
    }
  }

  /// Whether `ty_id` is one of the float types.
  fn is_float_ty_id(ty_id: TyId) -> bool {
    ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX
  }

  /// Decide whether a float multiply at `idx` should defer its
  /// `FMUL` for fusion into the next instruction's `FMADD`
  /// family op. The fuse is sound only when the multiply's
  /// product is consumed by the immediately-following float
  /// add / sub AND has no other use — then the product is dead
  /// after the add / sub and the bare `FMUL` is pure redundant
  /// work. Records the deferral in `pending_fma` and returns
  /// `true` when the caller must skip emitting the `FMUL`.
  fn try_defer_fma_mul(
    &mut self,
    dst: ValueId,
    lhs: ValueId,
    rhs: ValueId,
    ty_id: TyId,
    idx: usize,
    all_insns: &[Insn],
  ) -> bool {
    if !Self::is_float_ty_id(ty_id) {
      return false;
    }

    // The product must die at its single consumer.
    if self.fma_operand_uses.get(&dst.0).copied().unwrap_or(0) != 1 {
      return false;
    }

    // The next instruction must be a float add / sub that reads
    // this product as an operand.
    let Some(Insn::BinOp {
      op,
      lhs: next_lhs,
      rhs: next_rhs,
      ty_id: next_ty,
      ..
    }) = all_insns.get(idx + 1)
    else {
      return false;
    };

    if !matches!(op, BinOp::Add | BinOp::Sub)
      || !Self::is_float_ty_id(*next_ty)
      || (next_lhs.0 != dst.0 && next_rhs.0 != dst.0)
    {
      return false;
    }

    self.pending_fma = Some(PendingFma {
      mul_idx: idx,
      product: dst.0,
      dst,
      mul_lhs: lhs,
      mul_rhs: rhs,
    });

    true
  }

  /// Emit a previously deferred `FMUL` and clear the pending
  /// state. Used as the fallback when the fuse did not fire —
  /// the multiply still has to produce its product. Registers
  /// are resolved here so any spill / reload since the multiply
  /// is reflected.
  fn flush_pending_fma(&mut self) {
    if let Some(p) = self.pending_fma.take() {
      let dst = self.alloc_fp_reg(p.dst).unwrap_or(D0);
      let lhs = self.alloc_fp_reg(p.mul_lhs).unwrap_or(D0);
      let rhs = self.alloc_fp_reg(p.mul_rhs).unwrap_or(D1);

      self.emitter.emit_fmul(dst, lhs, rhs);
    }
  }

  /// Emit the fused multiply-add for a float add / sub that
  /// consumes a deferred product. The non-product operand is
  /// the accumulator; the multiplicands come from the deferred
  /// multiply. The chosen form depends on which side holds the
  /// product and whether the op is add or sub:
  ///
  /// - `add`, product on either side: `dst = add + m1*m2` →
  ///   `FMADD` (commutative).
  /// - `sub`, product is the subtrahend (`rhs`): `dst = add -
  ///   m1*m2` → `FMSUB` (`Da - Dn*Dm`).
  /// - `sub`, product is the minuend (`lhs`): `dst = m1*m2 -
  ///   sub` → `FNMSUB` (`Dn*Dm - Da`).
  fn emit_fused_fma(
    &mut self,
    dst: ValueId,
    op: BinOp,
    lhs: ValueId,
    rhs: ValueId,
    pending: PendingFma,
  ) {
    let product_is_rhs = rhs.0 == pending.product;
    let addend_vid = if product_is_rhs { lhs } else { rhs };
    let addend = self.alloc_fp_reg(addend_vid).unwrap_or(D0);
    let fd = self.alloc_fp_reg(dst).unwrap_or(D0);
    let mul_lhs = self.alloc_fp_reg(pending.mul_lhs).unwrap_or(D0);
    let mul_rhs = self.alloc_fp_reg(pending.mul_rhs).unwrap_or(D1);
    let ops = FmaOperands {
      dst: fd,
      mul_lhs,
      mul_rhs,
      addend,
    };

    match (op, product_is_rhs) {
      (BinOp::Add, _) => self.emitter.emit_fmadd(ops),
      (BinOp::Sub, true) => self.emitter.emit_fmsub(ops),
      (BinOp::Sub, false) => self.emitter.emit_fnmsub(ops),
      _ => unreachable!("emit_fused_fma only handles add / sub"),
    }
  }

  /// Emit the quotient of `dividend / divisor` into `quo` using
  /// a constant-divisor sequence — power-of-two shift or
  /// magic-number multiply — instead of a hardware divide.
  /// `divisor` is non-zero; the caller guarantees it. Clobbers
  /// X16 and X17. `dividend` must live in a register outside
  /// that scratch pair (the allocatable pool always does).
  fn emit_const_quotient(&mut self, plan: ConstDivide) {
    let ConstDivide {
      quo,
      dividend,
      divisor,
      is_unsigned,
    } = plan;

    if is_unsigned {
      self.emit_unsigned_const_quotient(quo, dividend, divisor);
    } else {
      self.emit_signed_const_quotient(quo, dividend, divisor as i64);
    }
  }

  /// Unsigned `dividend / divisor` into `quo`. A power-of-two
  /// divisor is a single `LSR`; otherwise the Hacker's Delight
  /// `umulh`-plus-shift sequence (with the incremented-
  /// multiplier correction when the reciprocal overflows 64
  /// bits).
  fn emit_unsigned_const_quotient(
    &mut self,
    quo: Register,
    dividend: Register,
    divisor: u64,
  ) {
    if divisor.is_power_of_two() {
      let k = divisor.trailing_zeros() as u8;

      self.emitter.emit_lsr(quo, dividend, k);

      return;
    }

    let m = unsigned_magic(divisor);

    // A promoted multiplier already sits in a callee-saved
    // register — skip the per-site `mov`+`movk` chain.
    match self.promotion.creg_of(m.multiplier) {
      Some(promo) => self.emitter.emit_umulh(X16, dividend, promo),
      None => {
        self.emit_mov_imm_64(X16, m.multiplier);
        self.emitter.emit_umulh(X16, dividend, X16);
      }
    }

    if m.add {
      // q = (((n - hi) >> 1) + hi) >> (shift - 1).
      self.emitter.emit_sub(X17, dividend, X16);
      self.emitter.emit_lsr(X17, X17, 1);
      self.emitter.emit_add(X16, X17, X16);
      self.emitter.emit_lsr(quo, X16, (m.shift - 1) as u8);
    } else {
      self.emitter.emit_lsr(quo, X16, m.shift as u8);
    }
  }

  /// Spawn a callee that takes arguments. ABI:
  /// `_zo_task_spawn_args(callee, block)`, where `block` is a
  /// `zo_runtime::task::SpawnArgs` in this frame: one slot per
  /// parameter position. The runtime copies the block and later
  /// replays slot `i` into X_i and D_i, so the callee finds
  /// parameter `i` in the register its type selects.
  ///
  /// Staging through memory, where register-to-register moves
  /// would be shorter, keeps the arguments independent of each
  /// other: an argument that lives in X1..X7 cannot be
  /// overwritten by the move of an earlier one.
  fn emit_spawn_with_args(&mut self, site: SpawnSite<'_>) {
    let SpawnSite {
      kind,
      callee,
      args,
      all_insns,
    } = site;

    debug_assert!(
      args.len() <= SPAWN_ARGS_SLOTS as usize,
      "the executor rejects a spawn with more than {SPAWN_ARGS_SLOTS} arguments"
    );

    // An argument with blocks under it is laid out in the frame
    // while its register still holds it.
    let laid_out = self.emit_operand_copies(args, all_insns);

    let block = self.struct_base + self.next_struct_slot;

    self.next_struct_slot += SPAWN_ARGS_SLOTS * STACK_SLOT_SIZE;

    for (i, arg) in args.iter().enumerate() {
      let slot = block + i as u32 * STACK_SLOT_SIZE;

      // The slot takes the argument's 8 bytes from whichever
      // register file holds them. The runtime loads slot `i`
      // into both X_i and D_i, so the value's class need not be
      // known here.
      if let Some(fp) = self.alloc_fp_reg(*arg) {
        self.emit_str_fp_sp(fp, slot);
      } else if self.materialize_value_into_x16(*arg, all_insns, 0) {
        self.emit_str_sp(X16, slot);
      } else if let Some(reg) = self.alloc_reg(*arg) {
        self.emit_str_sp(reg, slot);
      }
    }

    // A struct, tuple or fixed-array argument is the address of a
    // block in this frame, which a loop writes again on its next
    // turn and which is gone when this function returns. The task
    // may run after either, so it gets a copy on the heap. Every
    // argument is in its slot by now, so the calls below disturb
    // none of them.
    for position in 0..args.len() {
      let slot = block + position as u32 * STACK_SLOT_SIZE;
      let flat = StructSource::Spilled(slot);

      if self.emit_operand_box(position, &laid_out, flat) {
        self.emit_str_sp(X0, slot);
      }
    }

    // Spill before X1 takes the block address: a reload after
    // the call must restore the value that lived in X1, not the
    // address.
    self.emit_caller_save_spill();

    let adr_pos = self.emitter.current_offset();

    self.emitter.emit_address_placeholder(X0);
    self.function_addr_fixups.push((adr_pos, callee));
    self.emit_add_sp_offset(X1, block);
    self.emit_extern_bl(match kind {
      SpawnKind::Green => "_zo_task_spawn_args",
      SpawnKind::Thread => "_zo_task_spawn_thread_args",
    });
    self.emit_caller_save_reload();
  }

  /// Convert the double in `src` to the integer type `to` in
  /// `dst`, truncating toward zero. The result saturates at the
  /// range of `to` and NaN becomes 0. Clobbers X16.
  fn emit_float_to_int(&mut self, dst: Register, src: FpRegister, to: u32) {
    let Some(NarrowInt { bits, is_signed }) = NarrowInt::of(to) else {
      if UNSIGNED_TYPE_IDS.contains(&to) {
        self.emitter.emit_fcvtzu(dst, src);
      } else {
        self.emitter.emit_fcvtzs(dst, src);
      }

      return;
    };

    // The 32-bit conversions saturate in hardware. Narrower
    // types have no conversion of their own, so they convert at
    // a wider width and clamp.
    match (bits, is_signed) {
      (W_REGISTER_BITS, true) => {
        self.emitter.emit_fcvtzs_w(dst, src);
        self.emitter.emit_sign_extend(dst, dst, W_REGISTER_BITS);
      }
      (W_REGISTER_BITS, false) => self.emitter.emit_fcvtzu_w(dst, src),
      (_, true) => {
        let max = (1i64 << (bits - 1)) - 1;
        let min = -(1i64 << (bits - 1));

        self.emitter.emit_fcvtzs(dst, src);
        self.emit_mov_imm_64(X16, max as u64);
        self.emitter.emit_cmp(dst, X16);
        self.emitter.emit_csel(dst, dst, X16, COND_LE);
        self.emit_mov_imm_64(X16, min as u64);
        self.emitter.emit_cmp(dst, X16);
        self.emitter.emit_csel(dst, dst, X16, COND_GE);
      }
      (_, false) => {
        let max = (1u64 << bits) - 1;

        self.emitter.emit_fcvtzu_w(dst, src);
        self.emit_mov_imm_64(X16, max);
        self.emitter.emit_cmp(dst, X16);
        self.emitter.emit_csel(dst, dst, X16, COND_LS);
      }
    }
  }

  /// Signed `dividend / divisor` into `quo`. A power-of-two
  /// magnitude rounds toward zero via a bias add before the
  /// arithmetic shift; otherwise the `smulh` magic sequence
  /// with the sign-of-multiplier correction and a final
  /// add-the-sign-bit step.
  fn emit_signed_const_quotient(
    &mut self,
    quo: Register,
    dividend: Register,
    divisor: i64,
  ) {
    let magnitude = divisor.unsigned_abs();

    // The bias below shifts by `64 - k`. With `k == 0` that is a
    // shift by 64, which has no encoding and leaves the bias at
    // -1 for a negative dividend.
    if magnitude == 1 {
      if divisor < 0 {
        self.emitter.emit_sub(quo, XZR, dividend);
      } else if quo != dividend {
        self.emitter.emit_mov_reg(quo, dividend);
      }

      return;
    }

    if magnitude.is_power_of_two() {
      let k = magnitude.trailing_zeros() as u8;

      // bias = (dividend >> 63) >> (64 - k) = (2^k - 1) when
      // negative, else 0. Add it so the arithmetic shift
      // truncates toward zero.
      self.emitter.emit_asr(X16, dividend, 63);
      self.emitter.emit_lsr(X16, X16, 64 - k);
      self.emitter.emit_add(X16, dividend, X16);
      self.emitter.emit_asr(quo, X16, k);

      // Negative divisor flips the quotient's sign.
      if divisor < 0 {
        self.emitter.emit_sub(quo, XZR, quo);
      }

      return;
    }

    let m = signed_magic(divisor);

    // A promoted multiplier already sits in a callee-saved
    // register — skip the per-site `mov`+`movk` chain.
    match self.promotion.creg_of(m.multiplier as u64) {
      Some(promo) => self.emitter.emit_smulh(X16, dividend, promo),
      None => {
        self.emit_mov_imm_64(X16, m.multiplier as u64);
        self.emitter.emit_smulh(X16, dividend, X16);
      }
    }

    if divisor > 0 && m.multiplier < 0 {
      self.emitter.emit_add(X16, X16, dividend);
    } else if divisor < 0 && m.multiplier > 0 {
      self.emitter.emit_sub(X16, X16, dividend);
    }

    self.emitter.emit_asr(X16, X16, m.shift as u8);
    // q += (q >>(logical) 63) — add 1 when q is negative.
    self.emitter.emit_lsr(X17, X16, 63);
    self.emitter.emit_add(quo, X16, X17);
  }

  /// Translate a single SIR instruction to ARM64.
  fn translate_insn(&mut self, insn: &Insn, idx: usize, all_insns: &[Insn]) {
    // A deferred float multiply fuses only into the very next
    // instruction. If this instruction is not that consumer,
    // materialize the multiply now so its product exists.
    if let Some(p) = self.pending_fma {
      let fuses = matches!(
        insn,
        Insn::BinOp { op, lhs, rhs, ty_id, .. }
          if idx == p.mul_idx + 1
            && matches!(op, BinOp::Add | BinOp::Sub)
            && Self::is_float_ty_id(*ty_id)
            && (lhs.0 == p.product || rhs.0 == p.product)
      );

      if !fuses {
        self.flush_pending_fma();
      }
    }

    if let Some((value, reg)) = self.stored_at_once(idx, all_insns) {
      self.promo_value_reg.insert(value.0, reg);
    }

    // Register value types for O(1) type detection.
    match insn {
      Insn::ConstInt { dst, ty_id, .. }
      | Insn::ConstFloat { dst, ty_id, .. }
      | Insn::ConstBool { dst, ty_id, .. }
      | Insn::Load { dst, ty_id, .. }
      | Insn::Call { dst, ty_id, .. }
      | Insn::BinOp { dst, ty_id, .. }
      | Insn::UnOp { dst, ty_id, .. }
      | Insn::ArrayLiteral { dst, ty_id, .. }
      | Insn::ArrayIndex { dst, ty_id, .. }
      | Insn::ArrayLen { dst, ty_id, .. }
      | Insn::ArrayPop { dst, ty_id, .. }
      | Insn::TupleIndex { dst, ty_id, .. }
      | Insn::EnumConstruct { dst, ty_id, .. }
      | Insn::StructConstruct { dst, ty_id, .. } => {
        self.value_types.insert(dst.0, *ty_id);
      }
      Insn::Cast { dst, to_ty, .. } => {
        self.value_types.insert(dst.0, *to_ty);
      }
      Insn::ConstString { dst, ty_id, .. }
      | Insn::StringFormat { dst, ty_id, .. } => {
        self.value_types.insert(dst.0, *ty_id);
      }
      Insn::ToStr { dst, .. } => {
        self.value_types.insert(dst.0, TyId(STR_TYPE_ID));
      }
      _ => {}
    }

    match insn {
      Insn::FunDef {
        name,
        params,
        owning_pack,
        ..
      } => {
        let offset = self.emitter.current_offset();

        // Strict `(name, owning_pack)` keying — no
        // bare-name fallback slot. Every `Insn::Call.callee_pack`
        // and `Insn::TaskSpawn.callee_pack` is plumbed
        // from `value::FunDef.owning_pack` at the
        // executor level, so the two sides agree by
        // construction.
        self.functions.insert((*name, *owning_pack), offset);
        self.enter_function(*name, idx, all_insns);

        // Function prologue: save FP/LR if non-leaf.
        if let Some((has_calls, areas)) = self.frame_areas(idx, params.len()) {
          if has_calls {
            self.emitter.emit_stp(X29, X30, SP, FP_LR_SAVE_OFFSET);
          }

          let frame = Self::aligned_frame_size(areas);
          let FrameAreas {
            spill_size,
            mut_size,
            param_reserve,
            caller_save,
            struct_size,
            chan_scratch_size,
            select_scratch_size,
            string_format_scratch_size,
            promo_save_size,
            ..
          } = areas;

          if frame > 0 {
            if frame <= 4095 {
              self.emitter.emit_sub_imm(SP, SP, frame as u16);
            } else {
              self.emit_stack_probe(frame);
              self.emit_mov_imm_64(X16, frame as u64);
              self.emitter.emit_sub_ext(SP, SP, X16);
            }
          }

          self.caller_save_base = spill_size + mut_size + param_reserve;

          // Struct base: after caller-save area.
          self.struct_base =
            spill_size + mut_size + param_reserve + caller_save;

          // Channel-scratch base: after struct area.
          // Used by `ChannelSend` / `ChannelRecv` to
          // pass values through an on-stack buffer that
          // `_zo_chan_send` / `_zo_chan_recv` reads /
          // writes by pointer.
          self.chan_scratch_base =
            spill_size + mut_size + param_reserve + caller_save + struct_size;

          // Select-scratch base: after channel-scratch.
          // Holds the on-stack chans array + out_value
          // buffer consumed by `_zo_select_wait`.
          self.select_scratch_base = spill_size
            + mut_size
            + param_reserve
            + caller_save
            + struct_size
            + chan_scratch_size;

          // Past every other area so realloc / heap-clone
          // saves can't alias struct slots.
          self.array_push_scratch_base =
            self.select_scratch_base + select_scratch_size;

          self.string_format_scratch_base =
            self.array_push_scratch_base + ARRAY_PUSH_SCRATCH_SIZE;

          // Promoted-register save area sits at the top of the
          // frame, above every scratch region. Save each
          // claimed callee-saved register so the caller's
          // value is restored on return — the ABI requires it.
          self.promo_save_base =
            self.string_format_scratch_base + string_format_scratch_size;

          for i in 0..self.saved_gp_count() {
            let reg = self.saved_gp_reg_at(i);
            let off = self.promo_save_base + i as u32 * STACK_SLOT_SIZE;

            self.emit_str_sp(reg, off);
          }

          // Promoted-FP save area, directly above the GP one.
          self.promo_save_fp_base = self.promo_save_base + promo_save_size;

          for i in 0..self.promotion.fp_used_count() {
            let reg = self.promotion.fp_used_reg_at(i);
            let off = self.promo_save_fp_base + i as u32 * STACK_SLOT_SIZE;

            self.emit_str_fp_sp(reg, off);
          }

          // Promoted wide constants materialize exactly once,
          // after their registers are saved; every in-loop use
          // reads the register instead of rebuilding the
          // `mov`+`movk` chain.
          for (bits, reg) in self.promotion.const_entries() {
            self.emit_mov_imm_64(reg, bits);
          }

          for (bits, reg) in self.promotion.fp_const_entries() {
            self.emit_mov_imm_64(X16, bits);
            self.emitter.emit_fmov_gp_to_fp(reg, X16);
          }

          let param_base = spill_size + mut_size;

          for (i, (sym, ty_id)) in params.iter().enumerate() {
            let off = param_base + i as u32 * STACK_SLOT_SIZE;
            let is_fp =
              ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

            // A promoted local that is also a parameter must
            // receive its incoming arg value: copy the arg
            // register into the promotion register before any
            // body code reads it. Without this the promotion
            // register holds the caller's saved value, not the
            // argument. GP scalars use x19..x28; floats d8..d15.
            let promo = (!is_fp).then(|| self.promotion.reg_of(*sym)).flatten();
            let fp_promo =
              is_fp.then(|| self.promotion.freg_of(*sym)).flatten();

            if let Some(reg) = promo {
              self.param_promo_reg.insert(i as u32, reg);
            }

            if let Some(reg) = fp_promo {
              self.param_promo_fp_reg.insert(i as u32, reg);
            }

            if i < MAX_REG_ARGS {
              if is_fp {
                let src = FpRegister::new(i as u8);

                self.emit_str_fp_sp(src, off);

                if let Some(dst) = fp_promo {
                  self.emitter.emit_fmov_fp(dst, src);
                }
              } else {
                let src = Register::new(i as u8);

                self.emit_str_sp(src, off);

                if let Some(dst) = promo {
                  self.emitter.emit_mov_reg(dst, src);
                }
              }
            } else {
              // Overflow param: on the caller's stack, above
              // our working SP. The displacement is `frame`
              // plus the FP/LR frame record — but the record
              // is pushed ONLY by non-leaf functions, so a
              // leaf callee (no `has_calls`) reads at `frame`
              // alone. Adding it unconditionally read 16 bytes
              // past the real arg → uninitialized-stack garbage.
              let record = if has_calls { FRAME_RECORD_SIZE } else { 0 };
              let caller_off = frame
                + record
                + (i as u32 - MAX_REG_ARGS as u32) * STACK_SLOT_SIZE;

              self.emit_ldr_sp(X16, caller_off);
              self.emit_str_sp(X16, off);

              if let Some(dst) = promo {
                self.emitter.emit_mov_reg(dst, X16);
              }

              // A promoted float overflow param: its bits now sit
              // in the home slot — load them into the d-register.
              if let Some(dst) = fp_promo {
                self.emit_ldr_fp_sp(dst, off);
              }
            }

            self.param_slots.insert(i as u32, off);
            self.param_sym_slots.insert(sym.as_u32(), (off, is_fp));
          }

          // Promoted invariant field pointers load exactly once,
          // straight off the incoming argument registers — the
          // param loop above spills but never clobbers x0..x7,
          // and the analysis guarantees nothing in the body can
          // move these buffers. Every parameter-rooted
          // `TupleIndex` on a promoted field aliases to the
          // register; the per-access field load disappears.
          for ((param, field), reg) in self.promotion.field_ptr_entries() {
            let base = Register::new(param as u8);
            self.emit_ldr_at(reg, base, field * STACK_SLOT_SIZE);
          }

          // Once main's prologue has stored its params,
          // call `zo_state_init` so reactive `mut` writes
          // (the program's first user-visible action) see
          // an allocated buffer. Idempotent on the runtime
          // side; emitting in every function is wasteful
          // but harmless — keep it main-only.
          if let Some(name) = self.current_function
            && self.interner.get(name) == "main"
          {
            self.emit_state_init_prologue();
          }
        }
      }

      Insn::ConstInt { dst, value, .. } => {
        // Skip module-level constants (val inits) —
        // they have no function context.
        if self.current_function.is_some() {
          // A promoted wide constant already sits in its
          // callee-saved register — alias the value to it and
          // emit nothing.
          if let Some(promo) = self.promotion.creg_of(*value) {
            self.promo_value_reg.insert(dst.0, promo);
          } else if self.immediate_consts.contains(&dst.0) {
            // Every use encodes the value in its own instruction.
          } else if let Some(reg) = self.reg_for_insn(idx) {
            self.emit_mov_imm_64(reg, *value);
          }
        }
      }

      Insn::ConstFloat { dst, value, .. } => {
        // FP regs are uniformly 64-bit internally; narrowing
        // happens only at FFI boundaries / explicit casts.
        let bits = value.to_bits();

        // A promoted FP constant aliases like a promoted-local
        // load; consumers read the d-register directly.
        if let Some(promo) = self.promotion.cfreg_of(bits) {
          self.promo_value_fp_reg.insert(dst.0, promo);
        } else {
          let fp_dst = self.fp_reg_for_insn(idx).unwrap_or(D0);

          self.emit_mov_imm_64(X16, bits);
          self.emitter.emit_fmov_gp_to_fp(fp_dst, X16);
        }
      }

      Insn::ConstBool { value, .. } => {
        if let Some(reg) = self.reg_for_insn(idx) {
          self.emitter.emit_mov_imm(reg, *value as u16);
        }
      }

      Insn::ConstString { symbol, .. } => {
        let mut buffer = Buffer::new();
        let string = self.interner.get(*symbol);

        // Length-prefixed layout: [len: u64][bytes][null].
        let len = string.len() as u64;

        buffer.bytes(&len.to_le_bytes());
        buffer.bytes(string.as_bytes());
        buffer.bytes(b"\0");

        self.string_data.push((*symbol, buffer.finish()));
        self.string_data_seen.insert(*symbol);

        // String is a single pointer to the struct.
        let ptr_reg = self.reg_for_insn(idx).unwrap_or(X1);
        let fixup_pos = self.emitter.current_offset();

        self.string_fixups.push((fixup_pos, *symbol));
        self.emitter.emit_address_placeholder(ptr_reg);
      }

      Insn::Load {
        dst, src, ty_id, ..
      } => match src {
        LoadSource::Local(sym) => {
          let slot = sym.as_u32();

          // Reactive `mut` read: route through the runtime
          // dylib's `zo_state_get(slot)` so closures and
          // main both pull from the process-global state
          // buffer instead of their respective stack
          // frames. Reactive ARRAY slots are excluded — their
          // elements live in `ARR_STATE`, not the scalar buffer,
          // so a bare array read stays a local load (the value
          // is only consumed by a reactive `push`, which routes
          // to the FFI on its own).
          if let Some(&state_slot) = self.reactive_slots.get(sym)
            && !self.reactive_arr_slots.contains(sym)
          {
            let is_float =
              ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

            if is_float {
              // Reactive `float` read: the cell is an `i64` bit
              // pattern, reloaded into a D register via `fmov` so
              // float consumers read the value, not the raw bits.
              if let Some(fp_dst) = self
                .alloc_fp_reg(*dst)
                .or_else(|| self.fp_reg_for_insn(idx))
              {
                self.emit_state_load_float(fp_dst, state_slot);
              }
            } else if let Some(dst_reg) = self.alloc_reg(*dst) {
              if self.is_struct_ty(*ty_id) {
                self.emit_state_load_struct(dst_reg, state_slot, *ty_id);
              } else {
                self.emit_state_load(
                  dst_reg,
                  state_slot,
                  ty_id.0 == STR_TYPE_ID,
                );
              }
            }

            return;
          }

          // Register promotion: the local already lives in a
          // callee-saved register. Bind this load's `dst` to
          // that register so consumers read it directly — no
          // memory load, no `mov`. Promoted locals are GP
          // scalars, so none of the enum/tuple/array-block
          // metadata paths below apply.
          if let Some(reg) = self.promotion.reg_of(*sym) {
            self.promo_value_reg.insert(dst.0, reg);

            // The local keeps the same 32 bits, so extending its
            // own register serves this reader and harms no other.
            if self.low_words.extends_load(*dst) {
              self.emit_wrap_to_type(reg, *ty_id);
            }

            return;
          }

          // Float promotion: the `float` local lives in a callee-
          // saved FP register. Bind this load's `dst` to it so
          // consumers read the register directly — no memory load.
          if let Some(freg) = self.promotion.freg_of(*sym) {
            self.promo_value_fp_reg.insert(dst.0, freg);

            return;
          }

          // Recover the construction-site enum payload types
          // (if any) so a later `showln(local)` can dispatch
          // on the concrete payload type. Without this, only
          // values that came directly from an `EnumConstruct`
          // SSA dst would have the override.
          if let Some(meta) = self.local_enum_field_tys.get(&slot).cloned() {
            self.value_enum_field_tys.insert(dst.0, meta);
          }

          if let Some(elems) = self.local_tuple_elem_tys.get(&slot).cloned() {
            self.value_tuple_elem_tys.insert(dst.0, elems);
          }

          // `[N]T` inline-storage variables: the value IS
          // the block's address (computed from SP), not an
          // 8-byte pointer loaded from a slot.
          if let Some(&offset) = self.array_var_blocks.get(&slot) {
            if let Some(dst_reg) = self.alloc_reg(*dst) {
              self.emit_add_sp_offset(dst_reg, offset);
            }

            return;
          }

          if let Some(&offset) = self.mutable_slots.get(&slot) {
            if let Some(dst_reg) = self.alloc_reg(*dst) {
              self.emit_ldr_sp(dst_reg, offset);

              if self.low_words.extends_load(*dst) {
                self.emit_wrap_to_type(dst_reg, *ty_id);
              }
            } else if let Some(fp_dst) = self
              .alloc_fp_reg(*dst)
              .or_else(|| self.fp_reg_for_insn(idx))
            {
              // Float local: LDR Dt, [SP, #offset].
              self.emit_ldr_fp_sp(fp_dst, offset);
            }
          } else if let Some(&(offset, is_fp)) = self.param_sym_slots.get(&slot)
          {
            // Parameter read lowered as `LoadSource::Local`.
            // Fall back to the param spill slot so the value
            // is reloaded from the stack — without this the
            // destination register keeps whatever the caller
            // left behind, which aliases across back-to-back
            // calls (e.g. two struct-returning calls).
            if is_fp {
              if let Some(fp_dst) = self
                .alloc_fp_reg(*dst)
                .or_else(|| self.fp_reg_for_insn(idx))
              {
                self.emit_ldr_fp_sp(fp_dst, offset);
              }
            } else if let Some(dst_reg) = self.alloc_reg(*dst) {
              self.emit_ldr_sp(dst_reg, offset);
            }
          }
        }
        LoadSource::Param(idx) => {
          self.param_root_vids.insert(dst.0, *idx);

          // Promoted `mut` parameter: its live value is in the
          // callee-saved register the `Store` writes, not the
          // home slot. Bind this read to that register so the
          // loop observes every update.
          if let Some(&reg) = self.param_promo_reg.get(idx) {
            self.promo_value_reg.insert(dst.0, reg);

            return;
          }

          // Same for a promoted `mut` float parameter: its live
          // value is in the callee-saved d-register.
          if let Some(&reg) = self.param_promo_fp_reg.get(idx) {
            self.promo_value_fp_reg.insert(dst.0, reg);

            return;
          }

          // Load from parameter spill slot (saved in
          // prologue). This is safe even after registers
          // have been reused for other values.
          if let Some(&off) = self.param_slots.get(idx) {
            if let Some(fp_dst) = self.alloc_fp_reg(*dst) {
              // Float param: load from FP spill slot.
              self.emit_ldr_fp_sp(fp_dst, off);
            } else if let Some(dst_reg) = self.alloc_reg(*dst) {
              // GP param: load from GP spill slot.
              self.emit_ldr_sp(dst_reg, off);
            }
          } else if let Some(fp_dst) = self.alloc_fp_reg(*dst) {
            // Fallback: no spill slot — read from
            // original register.
            let fp_src = FpRegister::new(*idx as u8);

            if fp_dst != fp_src {
              self.emitter.emit_fmov_fp(fp_dst, fp_src);
            }
          } else if let Some(dst_reg) = self.alloc_reg(*dst) {
            let src_reg = Register::new(*idx as u8);

            if dst_reg != src_reg {
              self.emitter.emit_mov_reg(dst_reg, src_reg);
            }
          }
        }
        LoadSource::Capture(idx) => {
          // The closure's environment is its trailing parameter —
          // the untagged box pointer `{ code_ptr, cap_0, … }`. Load
          // it, then read capture `idx` from `[env + 8 + 8*idx]`
          // (slot 0 is the code pointer). X16 is intra-procedure
          // scratch, free between params.
          let env_idx = self.param_slots.len() as u32 - 1;

          if let Some(&env_off) = self.param_slots.get(&env_idx) {
            self.emit_ldr_sp(X16, env_off);

            let cap_off = (1 + *idx) * STACK_SLOT_SIZE;

            if let Some(fp_dst) = self.alloc_fp_reg(*dst) {
              self.emit_ldr_fp_at(fp_dst, X16, cap_off);
            } else if let Some(dst_reg) = self.alloc_reg(*dst) {
              self.emit_ldr_at(dst_reg, X16, cap_off);
            }
          }
        }
      },

      Insn::BinOp {
        dst,
        op,
        lhs,
        rhs,
        ty_id,
      } => {
        let is_float =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        if is_float {
          // A multiply whose product feeds the next float
          // add / sub defers its `FMUL` — the consumer folds it
          // into one fused, single-rounding `FMADD`-family op.
          if matches!(op, BinOp::Mul)
            && self.try_defer_fma_mul(*dst, *lhs, *rhs, *ty_id, idx, all_insns)
          {
            return;
          }

          // The add / sub consuming a deferred product emits the
          // fused form in place of a separate `FMUL` + add / sub.
          if matches!(op, BinOp::Add | BinOp::Sub)
            && let Some(pending) = self.pending_fma
            && (lhs.0 == pending.product || rhs.0 == pending.product)
          {
            self.emit_fused_fma(*dst, *op, *lhs, *rhs, pending);
            self.pending_fma = None;

            return;
          }

          let fl = self.alloc_fp_reg(*lhs).unwrap_or(D0);
          let fr = self.alloc_fp_reg(*rhs).unwrap_or(D1);
          match op {
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
              let fd = self.alloc_fp_reg(*dst).unwrap_or(D0);

              match op {
                BinOp::Add => self.emitter.emit_fadd(fd, fl, fr),
                BinOp::Sub => self.emitter.emit_fsub(fd, fl, fr),
                BinOp::Mul => self.emitter.emit_fmul(fd, fl, fr),
                BinOp::Div => self.emitter.emit_fdiv(fd, fl, fr),
                _ => unreachable!(),
              }
            }
            BinOp::Lt
            | BinOp::Lte
            | BinOp::Gt
            | BinOp::Gte
            | BinOp::Eq
            | BinOp::Neq => {
              // Float comparison: result is a BOOL (GP),
              // NOT an FP value. The previous code emitted
              // only FCMP (which sets flags) and allocated
              // `fd` as an FP register — leaving the GP
              // destination reg uninitialized. `while x0 <
              // 3.0` then read garbage as its condition and
              // looped forever. Mirror the int path: FCMP
              // sets NZCV, then materialize 0/1 into the
              // GP `dst` via CSEL. For non-NaN operands the
              // signed condition codes (LT/LE/GT/GE/EQ/NE)
              // map correctly onto FCMP's flag layout.
              let d = self.alloc_reg(*dst).unwrap_or(X0);
              let cond = match op {
                BinOp::Lt => COND_LT,
                BinOp::Lte => COND_LE,
                BinOp::Gt => COND_GT,
                BinOp::Gte => COND_GE,
                BinOp::Eq => COND_EQ,
                BinOp::Neq => COND_NE,
                _ => unreachable!(),
              };

              self.emitter.emit_fcmp(fl, fr);
              self.finish_compare(
                BoolDest {
                  dst: dst.0,
                  reg: d,
                  cond,
                  idx,
                },
                all_insns,
              );
            }
            _ => {}
          }
        } else if ty_id.0 == STR_TYPE_ID && matches!(op, BinOp::Eq | BinOp::Neq)
        {
          // String equality: compare lengths first, then
          // _memcmp on data pointers. String struct: [len:8, ptr:8].
          // zo strings are NOT null-terminated.
          let d = self.alloc_reg(*dst).unwrap_or(X0);
          let l = self.alloc_reg(*lhs).unwrap_or(X0);
          let r = self.alloc_reg(*rhs).unwrap_or(X1);
          let cond = if matches!(op, BinOp::Eq) {
            COND_EQ
          } else {
            COND_NE
          };

          // Load lengths: [lhs+0] and [rhs+0].
          self.emitter.emit_ldr(X16, l, 0);
          self.emitter.emit_ldr(X17, r, 0);

          // Compare lengths — if different, strings differ.
          self.emitter.emit_cmp(X16, X17);

          // If lengths differ, skip memcmp — result is "not equal".
          let len_skip = self.emitter.current_offset();
          self.emitter.emit_bne(0); // patched below

          // Lengths match — call _memcmp(ptr1, ptr2, len).
          // String layout is inline: [len:8][data...][null].
          // Data starts at base + 8, not *(base + 8).
          //
          // Register aliasing: `r` may be allocated to X0 (the
          // destination of the upcoming `add X0, l, 8`). In
          // that case emitting the lhs add first clobbers the
          // rhs pointer before the rhs add reads it. Similarly,
          // `l` may alias X1. Pick a safe ordering — and if
          // both alias simultaneously, stash rhs in a scratch
          // register first.
          if r == X0 && l == X1 {
            self.emitter.emit_mov_reg(X9, r);
            self.emitter.emit_add_imm(X0, l, 8); // ptr1
            self.emitter.emit_add_imm(X1, X9, 8); // ptr2
          } else if r == X0 {
            self.emitter.emit_add_imm(X1, r, 8); // ptr2 first
            self.emitter.emit_add_imm(X0, l, 8); // ptr1
          } else {
            self.emitter.emit_add_imm(X0, l, 8); // ptr1
            self.emitter.emit_add_imm(X1, r, 8); // ptr2
          }
          self.emitter.emit_mov_reg(X2, X16); // len
          self.emit_extern_call("_memcmp");

          // memcmp returns 0 if equal.
          self.emit_cmp_csel(d, X0, XZR, cond);

          // Jump past the "not equal" fallback.
          let done_skip = self.emitter.current_offset();
          self.emitter.emit_b(0); // patched below

          // Patch len_skip B.NE to land here.
          let here = self.emitter.current_offset();
          let len_off = here as i32 - len_skip as i32;
          self.emitter.patch_bcond_at(len_skip as usize, len_off);

          // Lengths differ → set result.
          if matches!(op, BinOp::Eq) {
            self.emitter.emit_mov_imm(d, 0);
          } else {
            self.emitter.emit_mov_imm(d, 1);
          }

          // Patch done_skip B to land here.
          let end = self.emitter.current_offset();
          let done_off = end as i32 - done_skip as i32;
          self.emitter.patch_b_at(done_skip as usize, done_off);
        } else if self.enum_metas.contains_key(&ty_id.0)
          && matches!(op, BinOp::Eq | BinOp::Neq)
        {
          // Enum equality: both operands are pointers to
          // `[tag, ...]` thanks to the uniform representation.
          // Pointer-level cmp would return false for two
          // distinct allocations holding the same variant, so
          // load both tags first and then compare. Other
          // comparison operators (`<`, `<=`, …) are undefined
          // on enum types and fall through to the integer path
          // below as a noop.
          let d = self.alloc_reg(*dst).unwrap_or(X0);
          let l = self.alloc_reg(*lhs).unwrap_or(X0);
          let r = self.alloc_reg(*rhs).unwrap_or(X1);
          let cond = if matches!(op, BinOp::Eq) {
            COND_EQ
          } else {
            COND_NE
          };

          // LDR X16, [l, #0]  ; tag from lhs.
          self.emitter.emit_ldr(X16, l, 0);
          // LDR X17, [r, #0]  ; tag from rhs.
          self.emitter.emit_ldr(X17, r, 0);
          // cmp X16, X17 ; CSET d, cond.
          self.emit_cmp_csel(d, X16, X17, cond);
        } else {
          // Integer: use allocated registers.
          let d = self.alloc_reg(*dst).unwrap_or(X0);
          let l = self.alloc_reg(*lhs).unwrap_or(X0);
          let immediate = self.immediate_rhs(insn, all_insns);
          let r = self.alloc_reg(*rhs).unwrap_or(X1);

          // Unsigned integer types occupy TyId 11..=14
          // (u8/u16/u32/u64). Signed are 6..=10. Several
          // ARM64 ops are sign-dependent and used the
          // signed variant unconditionally:
          //   - `<`/`<=`/`>`/`>=` (LT/LE/GT/GE check N
          //     vs V; unsigned wants CC/LS/HI/CS based on
          //     the carry flag).
          //   - `/` and `%` (SDIV sign-extends the
          //     dividend; UDIV zero-extends).
          //   - `>>` (ASR propagates the sign bit; LSR
          //     fills zeros).
          // Misusing the signed forms on `u64` values
          // whose high bit is set silently returns the
          // wrong sign (e.g. `18000000000000000000_u64 >
          // 1` returned 0 because SIGNED compared the
          // u64 as negative).
          let is_unsigned = ty_id.0 >= 11 && ty_id.0 <= 14;

          match op {
            BinOp::Add => {
              match immediate {
                Some(value) => self.emitter.emit_add_imm(d, l, value),
                None => self.emitter.emit_add(d, l, r),
              }

              if !self.low_words.skips_extension(*dst) {
                self.emit_wrap_to_type(d, *ty_id);
              }
            }
            BinOp::Sub => {
              let pending = self
                .pending_msub
                .take()
                .filter(|pending| pending.product == rhs.0);

              match (pending, immediate) {
                (Some(pending), _) => {
                  let factor = match pending.rhs {
                    MsubFactor::Register(reg) => reg,
                    MsubFactor::Constant(value) => {
                      self.emit_mov_imm_64(X16, value);

                      X16
                    }
                  };

                  self.emitter.emit_msub(d, pending.lhs, factor, l);
                }
                (None, Some(value)) => self.emitter.emit_sub_imm(d, l, value),
                (None, None) => self.emitter.emit_sub(d, l, r),
              }

              if !self.low_words.skips_extension(*dst)
                && !self.fits_without_wrap(insn, all_insns)
              {
                self.emit_wrap_to_type(d, *ty_id);
              }
            }
            // The subtract after it emits the product and the
            // difference as one instruction.
            BinOp::Mul if self.fuses_into_subtract(idx, all_insns) => {
              let rhs = match self.const_int_of(*rhs, all_insns) {
                Some(value) => MsubFactor::Constant(value),
                None => MsubFactor::Register(r),
              };

              self.pending_msub = Some(PendingMsub {
                product: dst.0,
                lhs: l,
                rhs,
              });
            }
            BinOp::Mul => {
              self.emitter.emit_mul(d, l, r);

              if !self.low_words.skips_extension(*dst)
                && !self.fits_without_wrap(insn, all_insns)
              {
                self.emit_wrap_to_type(d, *ty_id);
              }
            }
            BinOp::Div => {
              // A non-zero constant divisor strength-reduces to
              // a shift or magic-number multiply — no hardware
              // divide. `c == 0` keeps the hardware path so the
              // divide-by-zero trap is unchanged.
              let by_const = self
                .const_int_of(*rhs, all_insns)
                .filter(|&c| c != 0)
                .map(|c| ConstDivide {
                  quo: d,
                  dividend: l,
                  divisor: c,
                  is_unsigned,
                });

              if let Some(plan) = by_const {
                self.emit_const_quotient(plan);
              } else if is_unsigned {
                self.emitter.emit_udiv(d, l, r);
              } else {
                self.emitter.emit_sdiv(d, l, r);
              }

              if !is_unsigned && !self.fits_without_wrap(insn, all_insns) {
                self.emit_wrap_to_type(d, *ty_id);
              }
            }
            BinOp::Rem => {
              // rem = lhs - (lhs / rhs) * rhs. A non-zero
              // constant divisor computes the quotient by the
              // magic-number sequence, then `MSUB` recovers the
              // remainder. `c == 0` keeps the hardware divide so
              // the divide-by-zero trap is unchanged.
              let by_const = self
                .const_int_of(*rhs, all_insns)
                .filter(|&c| c != 0)
                .map(|c| ConstDivide {
                  quo: X17,
                  dividend: l,
                  divisor: c,
                  is_unsigned,
                });

              if let Some(plan) = by_const {
                let divisor = plan.divisor;

                self.emit_const_quotient(plan);
                // X17 = quotient; X16 = divisor constant.
                // d = lhs - quotient * divisor.
                self.emit_mov_imm_64(X16, divisor);
                self.emitter.emit_msub(d, X17, X16, l);
              } else {
                if is_unsigned {
                  self.emitter.emit_udiv(X16, l, r);
                } else {
                  self.emitter.emit_sdiv(X16, l, r);
                }
                self.emitter.emit_mul(X16, X16, r);
                self.emitter.emit_sub(d, l, X16);
              }
            }
            BinOp::And | BinOp::BitAnd => self.emitter.emit_and(d, l, r),
            BinOp::Or | BinOp::BitOr => self.emitter.emit_orr(d, l, r),
            BinOp::BitXor => self.emitter.emit_eor(d, l, r),
            // `emit_lsl` / `emit_lsr` take an IMMEDIATE
            // shift (encoded via UBFM). The previous code
            // passed the literal `1`, so every runtime
            // shift collapsed to `<< 1` regardless of the
            // source — a shift-by-constant off an Ident
            // (`acc << 4`) silently produced `acc << 1`,
            // while the same expression with a literal LHS
            // worked via const-folding. Use the variable-
            // shift forms (LSLV / LSRV) so the RHS register
            // carries the real count.
            BinOp::Shl => {
              self.emitter.emit_lslv(d, l, r);

              if !self.low_words.skips_extension(*dst) {
                self.emit_wrap_to_type(d, *ty_id);
              }
            }
            BinOp::Shr => {
              if is_unsigned {
                self.emitter.emit_lsrv(d, l, r);
              } else {
                self.emitter.emit_asrv(d, l, r);
              }
            }
            BinOp::Lt
            | BinOp::Lte
            | BinOp::Gt
            | BinOp::Gte
            | BinOp::Eq
            | BinOp::Neq => {
              // A `char` is an unsigned 32-bit scalar. The compare
              // below reads 32 bits, where a signed condition
              // would order a char past 0x7FFF_FFFF below zero.
              let is_unsigned = is_unsigned || ty_id.0 == CHAR_TYPE_ID;

              let c = match op {
                BinOp::Lt if is_unsigned => COND_CC,
                BinOp::Lt => COND_LT,
                BinOp::Lte if is_unsigned => COND_LS,
                BinOp::Lte => COND_LE,
                BinOp::Gt if is_unsigned => COND_HI,
                BinOp::Gt => COND_GT,
                BinOp::Gte if is_unsigned => COND_CS,
                BinOp::Gte => COND_GE,
                BinOp::Eq => COND_EQ,
                _ => COND_NE,
              };

              // A 32-bit operand may hold stale bits above bit
              // 31: `LowWords` counts on this compare to ignore
              // them.
              let is_word = NarrowInt::is_word(ty_id.0);

              match (immediate, is_word) {
                (Some(value), true) => self.emitter.emit_cmp_imm_w(l, value),
                (Some(value), false) => self.emitter.emit_cmp_imm(l, value),
                (None, true) => self.emitter.emit_cmp_w(l, r),
                (None, false) => self.emitter.emit_cmp(l, r),
              }

              self.finish_compare(
                BoolDest {
                  dst: dst.0,
                  reg: d,
                  cond: c,
                  idx,
                },
                all_insns,
              );
            }
            BinOp::Concat => {
              self.emit_str_concat(d, l, r);
            }
          }
        }
      }

      Insn::UnOp {
        dst,
        op,
        rhs,
        ty_id,
      } => {
        let is_flt =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        match op {
          // Floats live in the FP file — a GP `SUB` would
          // negate an unrelated X register and leave the value
          // unchanged. Use `FNEG`.
          UnOp::Neg if is_flt => {
            let fp_d = self.alloc_fp_reg(*dst).unwrap_or(D0);
            let fp_r = self.alloc_fp_reg(*rhs).unwrap_or(D0);

            self.emitter.emit_fneg(fp_d, fp_r);
          }
          UnOp::Neg => {
            let d = self.alloc_reg(*dst).unwrap_or(X0);
            let r = self.alloc_reg(*rhs).unwrap_or(X0);

            self.emitter.emit_sub(d, XZR, r);

            if !self.low_words.skips_extension(*dst) {
              self.emit_wrap_to_type(d, *ty_id);
            }
          }
          UnOp::Not => {
            let d = self.alloc_reg(*dst).unwrap_or(X0);
            let r = self.alloc_reg(*rhs).unwrap_or(X0);

            // !b => b ^ 1 (boolean not).
            self.emitter.emit_mov_imm(X16, 1);
            self.emitter.emit_eor(d, r, X16);
          }
          _ => {}
        }
      }

      Insn::Call {
        dst: call_dst,
        name,
        callee_pack,
        args,
        ty_id: call_ret_ty,
        ..
      } => {
        // Dispatch a call to a user-defined function through
        // the generic user-call path (`_` arm), never the
        // name-only intrinsic arms below. The bare name of a
        // user function can collide with a core intrinsic
        // (`check` vs `assert::check`); the pack-qualified
        // identity disambiguates. The container methods
        // (`Vec::push`, `HashMap::insert`, …) are UserDefined
        // placeholders whose real work IS the runtime dispatch,
        // so they keep the intrinsic arm — blanking the name
        // would emit a call to their empty body instead.
        let raw_name = self.interner.get(*name);
        let dispatch_name =
          if self.user_fn_keys.contains(&(*name, *callee_pack))
            && !is_runtime_dispatched_name(raw_name)
          {
            ""
          } else {
            raw_name
          };

        match dispatch_name {
          "show" | "showln" | "eshow" | "eshowln" => {
            let fn_name = self.interner.get(*name);

            let fd = if fn_name.starts_with('e') {
              FD_STDERR
            } else {
              FD_STDOUT
            };

            let arg_vid = if args.is_empty() { None } else { Some(args[0]) };

            self.emit_typed_write(arg_vid, fd);

            if fn_name.ends_with("ln") {
              self.emit_newline(fd);
            }
          }
          "check" => {
            // check(condition: bool) — abort if false.
            // Arg is in allocated register; move to X0.
            let arg_vid = if args.is_empty() { None } else { Some(args[0]) };

            if let Some(src) = arg_vid.and_then(|v| self.alloc_reg(v))
              && src != X0
            {
              self.emitter.emit_mov_reg(X0, src);
            }

            self.emit_check_fail();
          }
          "flush" => {}

          "zo_event_row" => {
            // The captured map index of a per-row list-item handler.
            // No args; the runtime returns the firing row in `x0`.
            self.emit_extern_call(SYM_EVENT_ROW);

            if let Some(dst_reg) = self.alloc_reg(*call_dst)
              && dst_reg != X0
            {
              self.emitter.emit_mov_reg(dst_reg, X0);
            }
          }

          "exit" => {
            // exit(code) — move the code into X0 (the
            // first-arg ABI slot), set X16 to SYS_exit,
            // svc 0. The kernel reaps the process; we
            // never return, so no teardown follows.
            let arg_vid = args.first().copied();

            if let Some(src) = arg_vid.and_then(|v| self.alloc_reg(v))
              && src != X0
            {
              self.emitter.emit_mov_reg(X0, src);
            }

            self.emitter.emit_mov_imm(X16, SYS_EXIT);
            self.emitter.emit_svc(0);
          }

          // raylib + misato FFIs flow through the generic
          // AAPCS fallback (`_` arm → `emit_ffi_call`).
          // Misato C symbols already match `_<zo_name>` —
          // the std `pub ffi zo_misato_*` declarations
          // name the C symbol directly, so no mapping is
          // needed.
          "exists" => self.emit_io_exists(args, idx),
          "read_file" => self.emit_io_read_file(args, idx),
          "write_file" => self.emit_io_write_file(args, idx),
          "append_file" => self.emit_io_append_file(args, idx),
          "readln" => self.emit_io_read_stdin(idx, "_zo_io_readln"),
          "read" => self.emit_io_read_stdin(idx, "_zo_io_read"),
          "args" => self.emit_io_args(idx),
          "remove_file" => self.emit_io_remove(args, idx),
          "read_dir" => self.emit_io_read_dir(args, idx),

          // HashMap apply-method dispatch. Names match
          // the executor's `<Type>::<method>` mangling
          // (same convention `apply char` / `apply int`
          // already use). Each handler emits the byte-
          // marshaling sequence around `BL _zo_map_*`.
          //
          // `HashMap::len`, `HashMap::is_empty`, and
          // `HashMap::free` are deliberately absent: they
          // are pure-zo bodies (see `std/map.zo`) that
          // call the non-marshaling raw FFIs below.
          "HashMap::new" => self.emit_map_new(args, idx),
          "HashMap::insert" => self.emit_map_insert(args, idx),
          "HashMap::get" => self.emit_map_get(args, idx),
          "HashMap::contains_key" => self.emit_map_contains(args, idx),
          "HashMap::remove" => self.emit_map_remove(args, idx),

          // Vec apply-method dispatch. Same convention as
          // HashMap: `len`, `is_empty`, `free` are pure-zo
          // bodies that call the raw FFIs below.
          // TODO: it must be implement in core.
          "Vec::new" => self.emit_vec_new(args, idx),
          "Vec::push" => {
            let elem_ty = args
              .get(1)
              .and_then(|v| self.type_of(*v))
              .unwrap_or(TyId(0));

            self.emit_vec_push(args, idx, elem_ty);
          }
          "Vec::pop" => {
            let elem_ty = self.vec_read_elem_ty(*call_dst, *call_ret_ty);

            self.emit_vec_pop(args, idx, elem_ty);
          }
          "Vec::get" => {
            let elem_ty = self.vec_read_elem_ty(*call_dst, *call_ret_ty);

            self.emit_vec_get(args, idx, elem_ty);
          }
          "Vec::set" => {
            let elem_ty = args
              .get(2)
              .and_then(|v| self.type_of(*v))
              .unwrap_or(TyId(0));

            self.emit_vec_set(args, idx, elem_ty);
          }
          "Vec::remove" => {
            let elem_ty = self.vec_read_elem_ty(*call_dst, *call_ret_ty);

            self.emit_vec_remove(args, idx, elem_ty);
          }

          // HashSet apply-method dispatch. Reuses the
          // `_zo_map_*` runtime allocator with `val_sz=0`.
          "HashSet::new" => self.emit_set_new(args, idx),
          "HashSet::insert" => self.emit_set_insert(args, idx),
          "HashSet::contains" => self.emit_set_contains(args, idx),
          "HashSet::remove" => self.emit_set_remove(args, idx),

          // `[]int::sort` — in-place ascending sort via the
          // runtime. The compiler can't lower
          // `self[i] = ...` inside an apply method body
          // today, so the loop runs in Rust.
          "arr_int::sort" => self.emit_arr_sort_int(args, idx),

          // Non-marshaling raw FFIs. The argument is the
          // already-loaded `*mut ZoMap` / `*mut ZoVec`
          // (from `self.ptr`); pass through to the runtime
          // export with no byte marshaling.
          "zo_map_len_raw" => self.emit_map_len_raw(args, idx),
          "zo_map_free_raw" => self.emit_map_free_raw(args, idx),
          "zo_vec_len_raw" => self.emit_vec_len_raw(args, idx),
          "zo_vec_free_raw" => self.emit_vec_free_raw(args, idx),
          "zo_set_len_raw" => self.emit_set_len_raw(args, idx),
          "zo_set_free_raw" => self.emit_set_free_raw(args, idx),

          // `str.replace(needle, with)` — `apply str` body
          // forwards `(self, needle, with)` to this raw FFI;
          // codegen forwards X0..X2 to `_zo_str_replace`.
          "zo_str_replace" => self.emit_str_replace_raw(args, idx),

          // Math intrinsics — ARM64 hardware instructions.
          // The arg is a float in a FP register. Move it
          // to D0, execute the instruction, leave result
          // in D0 for showln/binding to consume.
          "sqrt" | "floor" | "ceil" | "trunc" | "round" => {
            let fn_name = self.interner.get(*name);

            // Use the regular arg passing for FP: move
            // the first arg to D0.
            if let Some(arg) = args.first() {
              if let Some(fp_src) = self.alloc_fp_reg(*arg) {
                if fp_src != D0 {
                  self.emitter.emit_fmov_fp(D0, fp_src);
                }
              } else {
                // Arg might be in GP reg (from
                // ConstFloat via fmov_gp_to_fp).
                // The ConstFloat handler already put
                // it in a FP register — find it by
                // checking all FP allocations.
                if let Some(fp) = self.fp_reg_for_insn(idx.wrapping_sub(1))
                  && fp != D0
                {
                  self.emitter.emit_fmov_fp(D0, fp);
                }
              }
            }

            match fn_name {
              "sqrt" => self.emitter.emit_fsqrt(D0, D0),
              "floor" => self.emitter.emit_frintm(D0, D0),
              "ceil" => self.emitter.emit_frintp(D0, D0),
              "trunc" => self.emitter.emit_frintz(D0, D0),
              "round" => self.emitter.emit_frintn(D0, D0),
              _ => {}
            }

            self.last_was_math_intrinsic = true;
          }

          // Float classification — return bool (0 or 1).
          "is_nan" | "is_finite" => {
            let fn_name = self.interner.get(*name);

            // Move arg to D0.
            if let Some(arg) = args.first() {
              if let Some(fp_src) = self.alloc_fp_reg(*arg) {
                if fp_src != D0 {
                  self.emitter.emit_fmov_fp(D0, fp_src);
                }
              } else if let Some(fp) = self.fp_reg_for_insn(idx.wrapping_sub(1))
                && fp != D0
              {
                self.emitter.emit_fmov_fp(D0, fp);
              }
            }

            let dst = self.reg_for_insn(idx).unwrap_or(X0);

            match fn_name {
              "is_nan" => {
                // A NaN compares unordered with itself, which
                // sets the V flag.
                self.emitter.emit_fcmp(D0, D0);
                self.emitter.emit_cset(dst, COND_VS);
              }
              "is_finite" => {
                // `x - x` is 0 for a finite `x` and NaN for an
                // infinity or a NaN, so one subtraction folds
                // both non-finite classes into the NaN test.
                self.emitter.emit_fsub(D0, D0, D0);
                self.emitter.emit_fcmp(D0, D0);
                self.emitter.emit_cset(dst, COND_VC);
              }
              _ => {}
            }
          }

          // Libm functions — require dynamic library call.
          // Move float args to D0 (and D1 for pow), emit BL
          // to stub (fixup recorded), result arrives in D0.
          //
          // Re-materialize float constants directly into the
          // target registers. The register allocator may
          // assign the same FP register to multiple ConstFloat
          // values preceding a Call (since it sees them as
          // consumed at the same point), causing clobbering.
          // Loading fresh from the constant avoids this.
          "pow" | "sin" | "cos" | "tan" | "log" | "log2" | "log10" | "exp" => {
            let fn_name = self.interner.get(*name);
            let c_sym = libm_c_symbol(fn_name);
            let nargs = libm_arg_count(fn_name);

            // Load each float arg directly into D0..Dn.
            // Scan backwards from the Call to find the
            // producing ConstFloat for each arg. If the
            // producing instruction is not a ConstFloat,
            // fall back to the allocated FP register.
            for (i, _arg) in args.iter().enumerate().take(nargs) {
              let fp_dst = FpRegister::new(i as u8);
              let producing_idx = idx.wrapping_sub(nargs - i);

              if let Some(Insn::ConstFloat { value, .. }) =
                all_insns.get(producing_idx)
              {
                // Re-materialize the constant directly
                // into the target FP register.
                let bits = value.to_bits();

                self.emit_mov_imm_64(X16, bits);
                self.emitter.emit_fmov_gp_to_fp(fp_dst, X16);
              } else if let Some(fp_src) = self.fp_reg_for_insn(producing_idx)
                && fp_src != fp_dst
              {
                self.emitter.emit_fmov_fp(fp_dst, fp_src);
              }
            }

            // Save caller-saved regs before BL.
            let base = self.caller_save_base;

            for i in 0..CALLER_SAVE_COUNT {
              let reg = Register::new(CALLER_SAVE_START + i as u8);
              let off = base + i as u32 * STACK_SLOT_SIZE;

              self.emit_str_sp(reg, off);
            }

            // Emit BL placeholder (offset 0). Will be
            // patched in assemble() to target the stub.
            let fixup_pos = self.emitter.current_offset();

            self.emitter.emit_bl(0);
            self.extern_fixups.push((fixup_pos, c_sym.clone()));

            // Track used libm functions (no duplicates).
            if self.extern_used_set.insert(c_sym.clone()) {
              self.extern_used.push(c_sym);
            }

            // Restore caller-saved regs after BL.
            for i in 0..CALLER_SAVE_COUNT {
              let reg = Register::new(CALLER_SAVE_START + i as u8);
              let off = base + i as u32 * STACK_SLOT_SIZE;

              self.emit_ldr_sp(reg, off);
            }

            // Result is in D0. Move to allocated FP reg.
            if let Some(fp_result) = self.fp_reg_for_insn(idx)
              && fp_result != D0
            {
              self.emitter.emit_fmov_fp(fp_result, D0);
            }

            self.last_was_math_intrinsic = true;
          }

          _ => {
            // Generic AAPCS FFI fallback. If `name`
            // resolves to a `FunctionKind::Intrinsic`
            // FunDef AND the orchestrator wired a
            // `type_view`, classify the signature once
            // and emit through `emit_ffi_call`. This is
            // the path that lets a future `pub ffi` work
            // with zero compiler edits — F4/F5 delete
            // the per-symbol arms above and the calls
            // fall through to here.
            // `ffi_sigs` is keyed by bare name, so a user
            // function sharing an intrinsic's name (`check`)
            // would otherwise be emitted as an extern call to
            // `_check`. The pack-qualified identity vetoes the
            // FFI path for a real user body — an actual
            // `pub ffi` is Intrinsic and never in `user_fn_keys`.
            if let Some(view) = self.type_view
              && let Some(sig) = self.ffi_sigs.get(name)
              && !self.user_fn_keys.contains(&(*name, *callee_pack))
            {
              let abi = crate::abi::classify(
                &sig.params,
                sig.return_ty,
                &crate::abi::TypeQuery {
                  tys: view.tys,
                  ty_table: view.ty_table,
                },
              );
              // Resolve the C symbol. `link_name` from a
              // `%% link_name = "X".` attribute wins;
              // otherwise the legacy `RAYLIB_NAME_MAP`
              // (snake → PascalCase) covers raylib until
              // its bindings migrate; everything else
              // gets the platform-underscore default.
              let link_name = self.ffi_link_names.get(name).copied();
              let c_sym: &'static str =
                c_sym_for(self.interner, *name, link_name).leak();

              self.emit_ffi_call(c_sym, &abi, args, idx, all_insns);
              return;
            }

            // User-function call (zo's own positional
            // calling convention — not full AAPCS).
            // Marshal args into X0-X7 / D0-D7 and the
            // overflow stack region; returns the aligned
            // byte count SP was lowered by (0 when ≤8 args).
            let stack_arg_bytes = self.marshal_user_call_args(args);

            // BL to user-defined function. Strict
            // `(name, callee_pack)` lookup — no fallback.
            // Every emit site stamps `callee_pack` from
            // `callee_pack_of(name)` so the key matches
            // the FunDef's `(name, owning_pack)` insert
            // by construction.
            let key = (*name, *callee_pack);

            if let Some(&func_offset) = self.functions.get(&key) {
              let current = self.emitter.current_offset();
              let offset = func_offset as i32 - current as i32;

              self.emitter.emit_bl(offset);
            } else {
              // Forward reference (e.g., closure defined
              // after the call site). Emit placeholder BL
              // and record fixup for patching after all
              // functions are registered.
              let fixup_pos = self.emitter.current_offset();

              self.emitter.emit_bl(0);
              self.call_fixups.push((fixup_pos, key));
            }

            // Restore SP so SP-relative offsets after the call
            // match the frame the rest of the body expects.
            if stack_arg_bytes > 0 {
              self.emitter.emit_add_imm(SP, SP, stack_arg_bytes as u16);
            }

            // If callee returns a struct, x0 holds a
            // dangling pointer into the callee's frame.
            // Copy the struct fields into the caller's
            // own struct area before x0 becomes stale.
            // The recorded slot count is the *deep* one
            // (regalloc + this codegen agree via
            // `aggregate_words`), so nested-struct
            // fields are flattened into adjacent caller
            // slots — without this, the field slot held a
            // pointer back into the freed callee frame.
            if let Some(&deep_slots) =
              self.struct_return_fns.get(&(*name, *callee_pack))
            {
              let dst_base = self.struct_base + self.next_struct_slot;

              let ret_ty = *call_ret_ty;

              // A generic enum declares `$T` for a payload, and
              // only the callee knows the block it builds there.
              // A forwarding callee has the payloads of the
              // functions it calls, so its own entry is enough.
              let layout = self
                .type_view
                .filter(|_| self.is_block(ret_ty))
                .map(|view| {
                  let payloads = self
                    .enum_payload_struct_fields
                    .get(&(*name, *callee_pack))
                    .map(Vec::as_slice);

                  return_layout(ret_ty, payloads, view.tys, view.ty_table)
                });

              if let Some(layout) = layout {
                self.emit_frame_copy_steps(
                  StructSource::Register(X0),
                  &layout.steps,
                  dst_base,
                );
              } else {
                // Without type tables the callee's type is
                // unknown and `deep_slots` is its field count:
                // copy that many words as they are.
                for i in 0..deep_slots {
                  let src_off = i * STACK_SLOT_SIZE;
                  let dst_off = dst_base + i * STACK_SLOT_SIZE;

                  self.emit_ldr_at(X16, X0, src_off);
                  self.emit_str_sp(X16, dst_off);
                }
              }

              // Point result at the caller's copy.
              if let Some(result_reg) = self.reg_for_insn(idx) {
                self.emit_add_sp_offset(result_reg, dst_base);
              }

              // Also materialize the pointer in X0. The
              // register allocator's spill-around-next-call
              // logic captures the call result's original
              // register (X0) at allocation time, then emits
              // a pre-next-call Store from X0. For scalar
              // calls, X0 already holds the call result. For
              // struct-returning calls, X0 holds the callee's
              // stale frame pointer (used only for the copy
              // loop above), so the Store would spill stale
              // data. Fix: overwrite X0 with the caller's
              // own struct pointer after the copy completes,
              // mirroring the scalar case and keeping the
              // spill-from-X0 invariant valid across
              // chained struct-returning calls (e.g.
              // `(Point::new(..), Point::new(..))`).
              self.emit_add_sp_offset(X0, dst_base);
              self.composite_value_slots.insert(*call_dst, dst_base);

              self.next_struct_slot += deep_slots * STACK_SLOT_SIZE;
            } else if let Some(fp_result) = self.fp_reg_for_insn(idx) {
              // Move result to allocated register.
              // Float results arrive in D0, GP in X0.
              if fp_result != D0 {
                self.emitter.emit_fmov_fp(fp_result, D0);
              }
            } else if let Some(result_reg) = self.reg_for_insn(idx)
              && result_reg != X0
            {
              self.emitter.emit_mov_reg(result_reg, X0);
            }
          }
        }
      }

      Insn::CallIndirect { callee, args, .. } => {
        // Marshal args into the positional ABI slots like a direct
        // call. The callee pointer loads AFTER: marshalling uses
        // X16/X17 as scratch. The allocator never leaves the callee
        // in a register an argument overwrites, it parks it in a
        // spill slot first.
        let stack_arg_bytes = self.marshal_user_call_args(args);

        // A capturing closure takes its environment as one more
        // argument after the declared ones. Past the eighth that
        // is a stack argument, and whether the callee is such a
        // closure is only known at run time, so the room for it
        // is made here for every indirect call that could need
        // it. A bare function never reads the extra slot.
        let env_stack_bytes = if args.len() >= MAX_REG_ARGS {
          let used = (args.len() - MAX_REG_ARGS) as u32 * STACK_SLOT_SIZE;
          let needed = (used + STACK_SLOT_SIZE + 15) & !15;

          needed - stack_arg_bytes
        } else {
          0
        };

        if env_stack_bytes > 0 {
          self.emitter.emit_sub_imm(SP, SP, env_stack_bytes as u16);

          // The arguments already on the stack sit above the new
          // room: move each down to keep them at `[SP + i * 8]`.
          for i in 0..args.len() - MAX_REG_ARGS {
            let offset = i as u32 * STACK_SLOT_SIZE;

            self.emit_ldr_sp(X16, env_stack_bytes + offset);
            self.emit_str_sp(X16, offset);
          }
        }

        let stack_arg_bytes = stack_arg_bytes + env_stack_bytes;

        // Bring the callee VALUE into X16: a bare code pointer (a
        // `fun` / non-capturing closure) or a tagged capturing-closure
        // box (bit 0 set). The materializer adds the `stack_arg_bytes`
        // SP bias to a frame load, spill slot included; the `alloc_reg`
        // fallback needs none.
        if !self.materialize_value_into_x16(*callee, all_insns, stack_arg_bytes)
          && let Some(reg) = self.alloc_reg(*callee)
          && reg != X16
        {
          self.emitter.emit_mov_reg(X16, reg);
        }

        // Tag test: bit 0 set ⇒ capturing-closure box. A bare pointer
        // takes a plain `blr`; a box is untagged, its env appended as
        // the LAST argument (the positional prologue stays untouched),
        // and its code pointer loaded from `[box]`.
        self.emitter.emit_mov_imm(X17, closure_box::TAG as u16);
        self.emitter.emit_and(X17, X16, X17);
        self.emitter.emit_cmp_imm(X17, 0);

        let to_tagged = self.emitter.forward_bne();

        self.emitter.emit_blr(X16);

        let to_done = self.emitter.forward_b();

        self.emitter.bind_here(to_tagged);
        self.emitter.emit_sub_imm(X16, X16, closure_box::TAG as u16);

        if args.len() < MAX_REG_ARGS {
          self
            .emitter
            .emit_mov_reg(Register::new(args.len() as u8), X16);
        } else {
          let offset = (args.len() - MAX_REG_ARGS) as u32 * STACK_SLOT_SIZE;

          self.emit_str_sp(X16, offset);
        }

        self
          .emitter
          .emit_ldr(X16, X16, closure_box::CODE_PTR_OFFSET as i16);
        self.emitter.emit_blr(X16);
        self.emitter.bind_here(to_done);

        // Restore SP so SP-relative offsets after the call
        // match the frame the rest of the body expects.
        if stack_arg_bytes > 0 {
          self.emitter.emit_add_imm(SP, SP, stack_arg_bytes as u16);
        }

        // Result lands in X0 (GP) or D0 (FP) per AAPCS — move
        // it to dst's allocated register if different. A
        // `Fn` value never returns an aggregate, so the
        // struct deep-copy path the direct call needs does
        // not apply here.
        if let Some(fp_result) = self.fp_reg_for_insn(idx) {
          if fp_result != D0 {
            self.emitter.emit_fmov_fp(fp_result, D0);
          }
        } else if let Some(result_reg) = self.reg_for_insn(idx)
          && result_reg != X0
        {
          self.emitter.emit_mov_reg(result_reg, X0);
        }
      }

      Insn::Return { value, ty_id } => {
        // Move return value to X0 (GP) or D0 (FP).
        let is_fp_return =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        if let Some(vid) = value {
          if is_fp_return {
            if let Some(fp_src) = self.alloc_fp_reg(*vid)
              && fp_src != D0
            {
              self.emitter.emit_fmov_fp(D0, fp_src);
            }
          } else if let Some(src_reg) = self.alloc_reg(*vid) {
            if src_reg != X0 {
              self.emitter.emit_mov_reg(X0, src_reg);
            }
          } else if let Some(&offset) = self.composite_value_slots.get(vid) {
            // Composite value (struct/enum) with no
            // register — its bytes still live at
            // `SP + offset` on this frame. Materialize
            // the pointer so the caller's deep-copy can
            // read it through `X0`. Without this, the
            // callee returned with stale X0 and the
            // caller bound garbage.
            self.emit_add_sp_offset(X0, offset);
          }
        } else {
          self.emitter.emit_mov_imm(X0, 0);
        }

        // Function epilogue — frame size must match prologue.
        let epi_info = self
          .current_fn_start
          .and_then(|start| self.frame_areas(start, self.param_slots.len()));

        if let Some((has_calls, areas)) = epi_info {
          let frame = Self::aligned_frame_size(areas);

          // Restore the caller's callee-saved registers from
          // the top-of-frame save area before tearing the
          // frame down — `promo_save_base` is still valid (the
          // SP hasn't moved since the prologue saved them).
          for index in 0..self.saved_gp_count() {
            let reg = self.saved_gp_reg_at(index);
            let off = self.promo_save_base + index as u32 * STACK_SLOT_SIZE;

            self.emit_ldr_sp(reg, off);
          }

          for index in 0..self.promotion.fp_used_count() {
            let reg = self.promotion.fp_used_reg_at(index);
            let off = self.promo_save_fp_base + index as u32 * STACK_SLOT_SIZE;

            self.emit_ldr_fp_sp(reg, off);
          }

          if frame > 0 {
            if frame <= 4095 {
              self.emitter.emit_add_imm(SP, SP, frame as u16);
            } else {
              self.emit_mov_imm_64(X16, frame as u64);
              self.emitter.emit_add_ext(SP, SP, X16);
            }
          }

          if has_calls {
            self.emitter.emit_ldp(X29, X30, SP, FP_LR_LOAD_OFFSET);
          }
        }

        self.emitter.emit_ret();
      }

      Insn::VarDef { .. } => {
        // Handled in execution phase.
      }

      Insn::Store { name, value, ty_id } => {
        // Forward concrete enum payload types from the rhs
        // SSA value to this local so a later `Load` of `name`
        // can recover them. Mirrors how `value_types` flows
        // through stores for enum pretty-printing.
        if let Some(meta) = self.value_enum_field_tys.get(&value.0).cloned() {
          self.local_enum_field_tys.insert(name.as_u32(), meta);
        }

        if let Some(elems) = self.value_tuple_elem_tys.get(&value.0).cloned() {
          self.local_tuple_elem_tys.insert(name.as_u32(), elems);
        }

        // Reactive list seed: a non-empty array literal stored to a
        // list var (`mut todos: []T = [a, b]`) seeds the runtime cell
        // — one push per element — then stores the heap pointer as a
        // normal local so it frees at scope exit. Without this the
        // cell starts empty and a non-empty initial list renders
        // nothing (the live render reads the cell, not the local).
        if let Some(&slot) = self.reactive_slots.get(name)
          && self.reactive_arr_slots.contains(name)
          && let Some(&n) = self.array_literal_lens.get(&value.0)
          && n > 0
          && let Some(elem_ty) =
            self.array_metas.get(&ty_id.0).map(|m| m.elem_ty)
        {
          let arr_reg = match self.alloc_reg(*value) {
            Some(r) => r,
            None => return,
          };

          // The seed's FFI calls clobber the caller-saved bank —
          // spill the heap pointer, and store it to the local so the
          // value still drops at scope exit.
          let save = self.struct_base + self.next_struct_slot;
          self.next_struct_slot += STACK_SLOT_SIZE;
          self.emit_str_sp(arr_reg, save);

          if let Some(&off) = self.mutable_slots.get(&name.as_u32()) {
            self.emit_str_sp(arr_reg, off);
          }

          // Each `[]T` slot is one word: a `str` handle, or a POINTER
          // to the element struct — so the struct path dereferences to
          // the base `row_push` reads its fields from.
          let is_struct = self.is_struct_ty(elem_ty);

          for i in 0..n {
            let elem_off = ARRAY_HEADER_SIZE as u32 + i * STACK_SLOT_SIZE;

            self.emit_ldr_sp(X9, save);
            self.emit_ldr_at(X1, X9, elem_off);

            if is_struct {
              self.emitter.emit_mov_reg(X9, X1);
              self.emit_state_arr_row_push(slot, X9, elem_ty);
            } else {
              self.emit_state_arr_push(slot, X1);
            }
          }

          return;
        }

        // Reactive `mut` write: route through the runtime
        // dylib's `zo_state_set(slot, value)` so closure
        // and main-thread updates both land in the
        // process-global state buffer that
        // `refresh_bindings` reads. Reactive ARRAY slots are
        // excluded — `arr.push` already routes to `ARR_STATE`
        // via the FFI, and the `mut todos = []` initialiser's
        // heap-pointer store stays a harmless local.
        if let Some(&slot) = self.reactive_slots.get(name)
          && !self.reactive_arr_slots.contains(name)
        {
          let is_float =
            ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

          if is_float {
            // Reactive `float` write (seed + updates): the value is
            // in a D register; its bits are copied to the integer
            // state cell via `fmov`. Without this the store fell
            // through to `alloc_reg` (None for a float) and dropped
            // silently — the cell kept its zero seed.
            if let Some(fp_src) = self
              .alloc_fp_reg(*value)
              .or_else(|| self.scan_fp_reg_back(idx))
            {
              self.emit_state_store_float(slot, fp_src);
            }

            return;
          }

          if self.is_struct_ty(*ty_id) {
            // A struct value is the address of its words, in a
            // register or, for a call result, in the frame.
            let source = match self.alloc_reg(*value) {
              Some(reg) => Some(StructSource::Register(reg)),
              None => self
                .composite_value_slots
                .get(value)
                .map(|&offset| StructSource::Frame(offset)),
            };

            // Skipping the store would leave the cell empty with no
            // word said: stop the compiler.
            let source =
              source.expect("a stored struct has a register or a frame slot");

            self.emit_state_store_struct(slot, source, *ty_id);

            return;
          }

          let value_reg = match self.alloc_reg(*value) {
            Some(r) => r,
            None => return,
          };

          self.emit_state_store(slot, value_reg, ty_id.0 == STR_TYPE_ID);

          return;
        }

        // A value that has another owner is copied, and the name
        // is bound to the copy.
        let copied =
          self.emit_operand_copies(std::slice::from_ref(value), all_insns);

        if let Some(block) = copy_of(&copied, STORE_OPERAND as usize) {
          if let Some(dst) = self.promotion.reg_of(*name) {
            self.emit_add_sp_offset(dst, block);

            return;
          }

          let offset = self.mutable_slot_of(name.as_u32());

          self.emit_add_sp_offset(X16, block);
          self.emit_str_sp(X16, offset);

          return;
        }

        // Register promotion: the local lives in a dedicated
        // callee-saved register, so the write is a register
        // move with no memory store and no slot minting. The
        // value is already materialized in a GP register by
        // its producing instruction (we only promote GP
        // scalars). A `mov dst, dst` no-op is skipped.
        if let Some(dst) = self.promotion.reg_of(*name) {
          if let Some(src) = self.alloc_reg(*value) {
            if src != dst {
              self.emitter.emit_mov_reg(dst, src);
            }
          } else if self.materialize_value_into_x16(*value, all_insns, 0) {
            self.emitter.emit_mov_reg(dst, X16);
          }

          return;
        }

        // Float promotion: the `float` local lives in a callee-
        // saved FP register, so the write is an `fmov` with no
        // memory store. The value is already in an FP register
        // from its producer; an `fmov d, d` no-op is skipped.
        if let Some(dst) = self.promotion.freg_of(*name) {
          if let Some(src) = self
            .alloc_fp_reg(*value)
            .or_else(|| self.scan_fp_reg_back(idx))
            && src != dst
          {
            self.emitter.emit_fmov_fp(dst, src);
          }

          return;
        }

        let slot_key = name.as_u32();

        // `[N]T` value-semantics path: the variable owns its
        // own `[len:8][cap:8][e0:8]...[eN:8]` block in the
        // frame; assignment memcopies from the source's
        // block. Without this, a `mut row: [N]T = lit;
        // mut next: [N]T = lit2; row = next;` made `row`
        // alias `next`'s literal block — writes through one
        // were observed through the other.
        if let Some(n) = self.array_metas.get(&ty_id.0).and_then(|m| m.size) {
          let block_off =
            if let Some(&off) = self.array_var_blocks.get(&slot_key) {
              off
            } else {
              let base = self
                .current_fn_start
                .and_then(|s| {
                  self
                    .reg_alloc
                    .as_ref()
                    .and_then(|a| a.function_info.get(&s))
                })
                .map(|info| info.spill_size)
                .unwrap_or(0);

              let off = base + self.next_mut_slot * STACK_SLOT_SIZE;

              self.array_var_blocks.insert(slot_key, off);
              // Reserve the block's full footprint so a later
              // scalar Store doesn't land inside it: the array's
              // own words, then the blocks of its elements.
              self.next_mut_slot += self.array_variable_words(*ty_id, n);

              off
            };

          let src_reg = match self.alloc_reg(*value) {
            Some(r) => r,
            None => return,
          };

          // The layout brings the block of every element along,
          // so the variable shares nothing with the value.
          self.emit_aggregate_copy_to_frame(
            StructSource::Register(src_reg),
            *ty_id,
            block_off,
          );

          return;
        }

        // Scalar (or `[]T` heap-pointer) path: STR the value
        // to a single 8-byte slot.
        let offset = self.mutable_slot_of(slot_key);

        if let Some(src_reg) = self.alloc_reg(*value) {
          self.emit_str_sp(src_reg, offset);
        } else if let Some(&slot) = self.composite_value_slots.get(value) {
          // Composite (struct/enum from a call): the
          // value lives on the stack, not in a register.
          // Materialize its pointer and store that.
          self.emit_add_sp_offset(X16, slot);
          self.emit_str_sp(X16, offset);
        } else if let Some(fp_src) = self
          .alloc_fp_reg(*value)
          .or_else(|| self.scan_fp_reg_back(idx))
        {
          // Float variable: STR Dt, [SP, #offset].
          self.emit_str_fp_sp(fp_src, offset);
        }
      }

      Insn::Template {
        id,
        name: tpl_name,
        commands,
        bindings,
        ..
      } => {
        // Per-row `@event` handlers live in each list's item
        // recipe, in `bindings.list` order — the same order the
        // runtime decodes `lists` — so the dispatcher's index
        // space stays in lockstep with `build_registry`.
        let recipe_handlers: Vec<&str> = bindings
          .list
          .iter()
          .flat_map(|(_, list)| list.item_template.iter())
          .filter_map(|step| match step {
            ListItemCmd::Event { handler, .. } => Some(handler.as_str()),
            _ => None,
          })
          .collect();

        self.handle_template(*id, *tpl_name, commands, &recipe_handlers);
      }

      Insn::Directive { name, value, .. } => {
        let n = self.interner.get(*name);

        if zo_ui_protocol::is_render_directive(n) {
          self.emit_render_call(*value);
        }
      }

      Insn::Label { id } => {
        self.labels.insert(*id, self.emitter.current_offset());
        self.last_label = Some((*id, idx));
      }

      Insn::Jump { target } => {
        if !self.emit_loop_test_at_bottom(*target, idx, all_insns) {
          self.emit_jump_to_label(*target);
        }
      }

      Insn::BranchIfNot { cond, target } => {
        // A fused comparison armed this branch: the flags are
        // still set, so branch on the INVERTED condition code
        // (bit 0 flips every ARM condition to its complement)
        // instead of testing a materialized boolean.
        if let Some((fused_vid, code)) = self.fused_branch_cond.take()
          && fused_vid == cond.0
        {
          if self.far_branches {
            // The condition holds: skip the jump to the target.
            self.emitter.emit_bcond(code, FAR_BRANCH_SKIP);
            self.emit_jump_to_label(*target);
          } else {
            self
              .branch_fixups
              .push((self.emitter.current_offset(), *target));

            self.emitter.emit_bcond(code ^ 1, 0);
            self.record_loop_test(idx, *target, all_insns);
          }
        } else {
          let reg = self.alloc_reg(*cond).unwrap_or(X0);

          if self.far_branches {
            self.emitter.emit_cbnz(reg, FAR_BRANCH_SKIP);
            self.emit_jump_to_label(*target);
          } else {
            self
              .branch_fixups
              .push((self.emitter.current_offset(), *target));

            self.emitter.emit_cbz(reg, 0);
          }
        }
      }

      Insn::ArrayLiteral {
        elements,
        ty_id,
        dst,
        ..
      } => {
        // Record the element count so a reactive list's store can
        // seed the runtime cell from this literal.
        self.array_literal_lens.insert(dst.0, elements.len() as u32);

        // Two paths, picked from `Insn::ArrayTyDef.size`:
        //
        // - `[N]T` static (size = Some): stack-allocate the
        //   `[len:8][cap:8][e0:8]...[eN:8]` block in the
        //   function frame. Type checker has already
        //   coerced any literal flowing into a dynamic
        //   binding to `[]T` (see
        //   `finalize_pending_decl::rewrite_array_literal_ty`),
        //   so a static hit here genuinely means the value
        //   won't be `push`ed.
        //
        // - `[]T` dynamic (size = None): heap-allocate via
        //   `_malloc`. Pushable, growable via `_realloc`,
        //   freeable.
        let n = elements.len() as u32;

        if self
          .array_metas
          .get(&ty_id.0)
          .is_some_and(|m| m.size.is_some())
        {
          let copied = self.emit_operand_copies(elements, all_insns);
          let base = self.struct_base + self.next_struct_slot;

          self.emitter.emit_mov_imm(X16, n as u16);
          self.emit_str_sp(X16, base);
          self.emit_str_sp(X16, base + STACK_SLOT_SIZE);

          for (i, elem) in elements.iter().enumerate() {
            let off =
              base + ARRAY_HEADER_SIZE as u32 + i as u32 * STACK_SLOT_SIZE;

            let operand = ConstructOperand {
              value: *elem,
              copy: copy_of(&copied, i),
            };

            self.emit_construct_operand_store(operand, all_insns, off);
          }

          if let Some(dst) = self.reg_for_insn(idx) {
            self.emit_add_sp_offset(dst, base);
          }

          self.next_struct_slot += (2 + n) * STACK_SLOT_SIZE;

          return;
        }

        // An element with blocks under it is laid out in the
        // frame while its register still holds it.
        let laid_out = self.emit_operand_copies(elements, all_insns);

        // Empty arrays over-provision (cap = 1024) so the
        // first 1024 pushes don't pay realloc. Non-empty
        // literals pay one realloc on the first push past
        // their initial size — accepted; tightening the
        // initial allocation reduces idle bytes per
        // function.
        let initial_cap: u32 = if n == 0 { 1024 } else { n };
        let alloc_size =
          (ARRAY_HEADER_SIZE as u32 + initial_cap * STACK_SLOT_SIZE) as u64;

        // The buffer pointer lives in x17 (IP1 scratch): it is
        // the `_malloc` result, produced AFTER the call, so it
        // never needs to survive the call, and no further calls
        // run before the buffer is spilled. Holding it in
        // scratch — not the x19..x28 promotion bank — keeps a
        // promoted local intact, so this literal is sound inside
        // a promoting function. Element materialization writes
        // x16, leaving x17 untouched.
        let r_buf = X17;

        // An array literal element resident in X0 (a call result
        // the allocator parked there) would be lost when malloc
        // overwrites X0 with the heap pointer. Save it before the
        // call; the element loop reads it back from that slot.
        let x0_elem_index =
          elements.iter().position(|e| self.alloc_reg(*e) == Some(X0));
        let x0_save_off =
          self.caller_save_base + CALLER_SAVE_COUNT as u32 * STACK_SLOT_SIZE;

        if x0_elem_index.is_some() {
          self.emit_str_sp(X0, x0_save_off);
        }

        self.emit_mov_imm_64(X0, alloc_size);
        self.emit_extern_call("_malloc");
        self.emitter.emit_mov_reg(r_buf, X0);

        // Header: len = n, cap = initial_cap.
        self.emit_mov_imm_64(X16, n as u64);
        self.emitter.emit_str(X16, r_buf, 0);
        self.emit_mov_imm_64(X16, initial_cap as u64);
        self.emitter.emit_str(X16, r_buf, 8);

        // Spill the heap pointer to a stack slot so later
        // Store/Load can find it. One slot per literal. Done
        // before the elements: the loop below moves `r_buf`.
        let base = self.struct_base + self.next_struct_slot;

        self.emit_str_sp(r_buf, base);

        // A store reaches `MAX_SCALED_STORE_OFFSET` bytes past its
        // base, and both scratch registers are taken (x16 holds
        // the element, x17 the buffer). Past that reach the base
        // itself moves forward, and `window` is how far.
        let mut window: u32 = 0;

        for (i, elem) in elements.iter().enumerate() {
          let offset =
            ARRAY_HEADER_SIZE as u32 + i as u32 * STACK_SLOT_SIZE - window;

          let offset = if offset > MAX_SCALED_STORE_OFFSET {
            self.emitter.emit_add_imm(r_buf, r_buf, offset as u16);

            window += offset;

            0
          } else {
            offset as u16
          };

          if Some(i) == x0_elem_index {
            self.emit_ldr_sp(X16, x0_save_off);
            self.emitter.emit_str(X16, r_buf, offset as i16);
          } else {
            self.emit_array_element_store(*elem, all_insns, r_buf, offset);
          }
        }

        // The buffer outlives this frame and the turn of a loop,
        // so each struct, tuple or fixed-array element gets a box
        // of its own. Every element is in the buffer by now, and
        // each is read back from there: the calls below disturb
        // no register that still matters.
        let mut boxed_any = false;

        for position in 0..elements.len() {
          let element = WordAddress {
            base: X16,
            offset: ARRAY_HEADER_SIZE as u32
              + position as u32 * STACK_SLOT_SIZE,
          };

          if self.operand_copy(position as u32).is_none() {
            continue;
          }

          self.emit_ldr_sp(X16, base);
          self.emit_ldr_at(X0, X16, element.offset);

          let flat = StructSource::Register(X0);

          if self.emit_operand_box(position, &laid_out, flat) {
            self.emit_ldr_sp(X16, base);
            self.emit_str_at(X0, element, X17);

            boxed_any = true;
          }
        }

        if window > 0 || boxed_any {
          self.emit_ldr_sp(r_buf, base);
        }

        if let Some(dst) = self.reg_for_insn(idx) {
          self.emitter.emit_mov_reg(dst, r_buf);
        }

        self.next_struct_slot += STACK_SLOT_SIZE;
      }

      Insn::ArrayIndex {
        dst,
        array,
        index,
        ty_id,
        owner,
      } => {
        // Reactive `[]Struct` element: the row lives in the runtime
        // store, not the heap, so there is no address to compute.
        // Spill the row index and record a virtual element — the
        // following `TupleIndex` / `FieldStore` accesses a field by
        // FFI. The spilled index survives the intervening FFI's
        // caller-saved clobbers.
        if let Some(sym) = owner
          && self.reactive_arr_slots.contains(sym)
          && let Some(&slot) = self.reactive_slots.get(sym)
        {
          let idx_reg = self.alloc_reg(*index).unwrap_or(X1);
          let row_off = self.struct_base + self.next_struct_slot;

          self.next_struct_slot += STACK_SLOT_SIZE;
          self.emit_str_sp(idx_reg, row_off);
          self
            .reactive_elem
            .insert(dst.0, ReactiveElem { slot, row_off });

          return;
        }

        let arr_reg = self.alloc_reg(*array).unwrap_or(X0);
        let idx_reg = self.alloc_reg(*index).unwrap_or(X1);
        let is_str_index = ty_id.0 == CHAR_TYPE_ID;

        if is_str_index {
          // String layout: [len: u64][bytes][null].
          // Byte at index i is at base + 8 + i.
          // Bounds check: index < len, else exit(1).
          self.emitter.emit_ldr(X16, arr_reg, 0);
          self.emitter.emit_cmp(idx_reg, X16);
          // B.CC (unsigned <) — in-bounds, skip panic.
          let bcc_pos = self.emitter.current_offset();
          self.emitter.emit_bcc(0); // placeholder
          // Out-of-bounds: exit(1).
          self.emitter.emit_mov_imm(X0, 1);
          self.emitter.emit_mov_imm(X16, SYS_EXIT);
          self.emitter.emit_svc(0);
          // Patch B.CC to jump here (past panic).
          let here = self.emitter.current_offset() as i32;
          self
            .emitter
            .patch_bcond_at(bcc_pos as usize, here - bcc_pos as i32);
          // LDRB: load byte at base + 8 + index.
          self.emitter.emit_add_imm(X16, arr_reg, 8);
          self.emitter.emit_add(X16, X16, idx_reg);

          if let Some(dst_reg) = self.alloc_reg(*dst) {
            self.emitter.emit_ldrb(dst_reg, X16, 0);
          }
        } else {
          // Array layout: [len:8][cap:8][e0:8][e1:8]...
          // Element at index i is at base + 16 + i * 8.
          // The scaled index goes into the add and the header
          // into the load's offset: two instructions.
          self.emitter.emit_add_lsl(
            X16,
            (arr_reg, idx_reg),
            ARRAY_ELEMENT_SHIFT,
          );

          let is_flt =
            ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

          if is_flt {
            let fp_dst = self.fp_reg_for_insn(idx).unwrap_or(D0);
            self.emitter.emit_ldr_fp(fp_dst, X16, ARRAY_HEADER_SIZE);
          } else if let Some(dst_reg) = self.alloc_reg(*dst) {
            self
              .emitter
              .emit_ldr(dst_reg, X16, ARRAY_HEADER_SIZE as i16);
          }
        }
      }

      Insn::ArrayStore {
        array,
        index,
        value,
        ty_id,
        owner,
      } => {
        // Reactive `[]str` array: the items live in the runtime's
        // `ARR_STATE`, so the store routes through the FFI (which
        // copies the str + marks the slot dirty) instead of the
        // local element write — same routing as `ArrayPush`.
        if let Some(sym) = owner
          && self.reactive_arr_slots.contains(sym)
          && let Some(&slot) = self.reactive_slots.get(sym)
        {
          let idx_reg = self.alloc_reg(*index).unwrap_or(X1);
          let val_reg = self.alloc_reg(*value).unwrap_or(X2);

          self.emit_state_arr_set(slot, idx_reg, val_reg);

          return;
        }

        // Store value at base + 16 + index * 8.
        let arr_reg = self.alloc_reg(*array).unwrap_or(X0);
        let idx_reg = self.alloc_reg(*index).unwrap_or(X1);

        // An element that is a struct, a tuple or a fixed array
        // owns its block: the value is copied into it. Storing
        // the address would leave the element in a frame block
        // that the next turn of a loop writes again.
        let value_ty = self.type_of(*value).unwrap_or(*ty_id);

        if self.is_block(value_ty)
          && let Some(source_reg) = self.alloc_reg(*value)
        {
          self.emit_block_store(
            BlockSlot::Element {
              array: arr_reg,
              index: idx_reg,
            },
            AggregateSource {
              reg: source_reg,
              ty_id: value_ty,
            },
          );

          return;
        }

        // The scaled index goes into the add and the header into
        // the store's offset: two instructions.
        self
          .emitter
          .emit_add_lsl(X16, (arr_reg, idx_reg), ARRAY_ELEMENT_SHIFT);

        let is_flt =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        if is_flt {
          let fp = self.alloc_fp_reg(*value).unwrap_or(D0);
          self.emitter.emit_str_fp(fp, X16, ARRAY_HEADER_SIZE);
        } else {
          let val_reg = self.alloc_reg(*value).unwrap_or(X2);
          self
            .emitter
            .emit_str(val_reg, X16, ARRAY_HEADER_SIZE as i16);
        }
      }

      Insn::ArrayLen {
        dst, array, owner, ..
      } => {
        if let Some(dst_reg) = self.alloc_reg(*dst) {
          // A reactive list's rows live in the runtime cell, so its
          // length comes from the cell — a handler doesn't hold the
          // heap pointer the non-reactive path reads.
          if let Some(sym) = owner
            && self.reactive_arr_slots.contains(sym)
            && let Some(&slot) = self.reactive_slots.get(sym)
          {
            self.ensure_runtime_dylib_registered();
            self.emitter.emit_mov_imm(X0, slot as u16);

            self.emit_extern_call(self.reactive_store(sym).len_sym());

            if dst_reg != X0 {
              self.emitter.emit_mov_reg(dst_reg, X0);
            }

            return;
          }

          // Length at [base + 0].
          let arr_reg = self.alloc_reg(*array).unwrap_or(X0);

          self.emitter.emit_ldr(dst_reg, arr_reg, 0);
        }
      }

      Insn::ArrayPush {
        array,
        value,
        ty_id,
        owner,
      } => {
        // Reactive `[]str` array: the elements live in the
        // runtime's `ARR_STATE`, so push routes through the FFI
        // (which copies the str + marks the slot dirty) instead
        // of the local realloc path.
        if let Some(sym) = owner
          && self.reactive_arr_slots.contains(sym)
          && let Some(&slot) = self.reactive_slots.get(sym)
        {
          let val_reg = self.alloc_reg(*value).unwrap_or(X1);

          // The canonical struct ty rides the value (the array
          // `ty_id` may be a narrow/alias form), matching the heap
          // push path below. A `[]Struct` pushes rows; `[]str`
          // pushes a string.
          let elem_struct = self
            .value_types
            .get(&value.0)
            .copied()
            .filter(|vt| self.is_struct_ty(*vt));

          match elem_struct {
            Some(struct_ty) => {
              self.emit_state_arr_row_push(slot, val_reg, struct_ty)
            }
            None => self.emit_state_arr_push(slot, val_reg),
          }

          return;
        }

        // A value with blocks under it is laid out in the frame
        // first, so the box below takes it as one run of bytes.
        // The copy uses the push scratch and X16 / X17, so it
        // comes before the push puts anything in them.
        let laid_out =
          self.emit_operand_copies(std::slice::from_ref(value), all_insns);

        let arr_reg = self.alloc_reg(*array).unwrap_or(X0);

        // X16 = len, X17 = cap.
        self.emitter.emit_ldr(X16, arr_reg, 0);
        self.emitter.emit_ldr(X17, arr_reg, 8);

        // If len < cap, skip realloc.
        self.emitter.emit_cmp(X16, X17);
        let bcc_pos = self.emitter.current_offset();
        self.emitter.emit_bcc(0); // B.CC (unsigned <)

        // Realloc path: double capacity.
        // Save value reg before BL clobbers it.
        let val_reg = self.alloc_reg(*value).unwrap_or(X1);

        // new_cap = cap * 2.
        self.emitter.emit_lsl(X17, X17, 1);
        // alloc_size = (2 + new_cap) * 8.
        self.emitter.emit_add_imm(X1, X17, 2);
        self.emitter.emit_lsl(X1, X1, ARRAY_ELEMENT_SHIFT);
        // X0 = old pointer.
        self.emitter.emit_mov_reg(X0, arr_reg);
        // Save into the array-push scratch (past struct
        // slots) so a `val_reg` pointing into a struct
        // can't be stored over the struct itself.
        let push_scratch = self.array_push_scratch_base;

        self.emit_str_sp(X17, push_scratch);
        self.emit_str_sp(val_reg, push_scratch + 8);
        self.emit_extern_call("_realloc");
        // X0 = new pointer. Restore new_cap + value.
        self.emit_ldr_sp(X17, push_scratch);
        self.emit_ldr_sp(val_reg, push_scratch + 8);
        // Store new cap.
        self.emitter.emit_str(X17, X0, 8);
        // Update arr_reg to new pointer.
        self.emitter.emit_mov_reg(arr_reg, X0);
        // Write the new pointer back to the array's local
        // slot. The executor stamped the receiver's
        // `Symbol` onto `Insn::ArrayPush.owner` when the
        // receiver was a bare ident, so the codegen reads
        // it directly — no SIR scan.
        if let Some(sym) = owner
          && let Some(&off) = self.mutable_slots.get(&sym.as_u32())
        {
          self.emit_str_sp(arr_reg, off);
        }

        // Patch B.CC to skip realloc.
        let here = self.emitter.current_offset() as i32;
        self
          .emitter
          .patch_bcond_at(bcc_pos as usize, here - bcc_pos as i32);

        // Reload len (registers were clobbered by realloc).
        self.emitter.emit_ldr(X16, arr_reg, 0);

        // Store value at data[len]: base + 16 + len * 8.
        self.emitter.emit_lsl(X17, X16, ARRAY_ELEMENT_SHIFT);
        self.emitter.emit_add(X17, arr_reg, X17);
        self.emitter.emit_add_imm(X17, X17, ARRAY_HEADER_SIZE);

        let is_flt =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        // For struct elements, snapshot the bytes at push
        // time — `val_reg` points into the function frame,
        // and the next iteration would reuse that slot,
        // aliasing every prior element. Field-access codegen
        // already dereferences through the array slot, so
        // storing a heap pointer is transparent to readers.
        //
        // Lookup is via the VALUE's type — the array's
        // `ty_id` can be a narrow / alias form while
        // `value_types` records the canonical struct ty
        // stamped by the StructConstruct.
        let struct_slots = self
          .value_types
          .get(&value.0)
          .and_then(|vt| self.struct_metas.get(&vt.0))
          .map(|m| m.fields.len() as u32);

        // The frame plan knows the type of a pushed struct, tuple
        // or fixed array. Without type tables there is no plan,
        // and a struct is boxed by its field count.
        let planned = self.operand_copy(PUSH_OPERAND).is_some();

        if is_flt {
          let fp = self.alloc_fp_reg(*value).unwrap_or(D0);
          self.emitter.emit_str_fp(fp, X17, 0);
        } else if planned || struct_slots.is_some() {
          let push_scratch = self.array_push_scratch_base;

          // Save arr_reg + the dest slot (X17). `len` lives
          // in the array's len header word and we reload it
          // from there after the BL, so X16 doesn't need
          // saving.
          self.emit_str_sp(arr_reg, push_scratch);
          self.emit_str_sp(X17, push_scratch + 8);

          let flat = StructSource::Register(val_reg);

          if !self.emit_operand_box(PUSH_OPERAND as usize, &laid_out, flat) {
            let bytes = struct_slots.unwrap_or(0) * STACK_SLOT_SIZE;

            self.emitter.emit_mov_reg(X0, val_reg);
            self.emit_mov_imm_64(X1, bytes as u64);
            self.emit_extern_call("_zo_box_alloc");
          }

          self.emit_ldr_sp(arr_reg, push_scratch);
          self.emit_ldr_sp(X17, push_scratch + 8);
          // Reload len from the array header — the BL
          // clobbered X16, and the post-store increment
          // needs the freshly-loaded value anyway.
          self.emitter.emit_ldr(X16, arr_reg, 0);
          self.emitter.emit_str(X0, X17, 0);
        } else {
          self.emitter.emit_str(val_reg, X17, 0);
        }

        // Increment len: len + 1 → store back.
        self.emitter.emit_add_imm(X16, X16, 1);
        self.emitter.emit_str(X16, arr_reg, 0);
      }

      Insn::ArrayRemove {
        array,
        index,
        owner,
        ..
      } => {
        // Reactive lists live in runtime cells, so removal goes through
        // the FFI. A `[]Struct` drops a row from the row store, a
        // `[]str` an item from the string store — the wrong FFI
        // silently no-ops. A per-row handler's index is the map's
        // index param, which lowers to the live `zo_event_row`.
        if let Some(sym) = owner
          && self.reactive_arr_slots.contains(sym)
          && let Some(&slot) = self.reactive_slots.get(sym)
        {
          self.ensure_runtime_dylib_registered();

          // A captured `index` has no allocated register, so re-emit
          // it from its def into X1; a computed index (the map param's
          // `zo_event_row` call) falls back to its register.
          let idx_reg = if self.materialize_value_into_x16(*index, all_insns, 0)
          {
            X16
          } else {
            self.alloc_reg(*index).unwrap_or(X1)
          };

          if idx_reg != X1 {
            self.emitter.emit_mov_reg(X1, idx_reg);
          }

          self.emitter.emit_mov_imm(X0, slot as u16);

          self.emit_extern_call(self.reactive_store(sym).remove_sym());

          return;
        }

        // Non-reactive heap array, laid out `[len][cap][data…]`.
        let arr_reg = self.alloc_reg(*array).unwrap_or(X0);
        let idx_reg = self.alloc_reg(*index).unwrap_or(X1);

        // Stash the array pointer + index across the `memmove`
        // call (C clobbers the caller-saved GPRs).
        let remove_scratch = self.array_push_scratch_base;

        self.emit_str_sp(arr_reg, remove_scratch);
        self.emit_str_sp(idx_reg, remove_scratch + 8);

        // dst = data + index*8 ; src = dst + 8.
        self.emitter.emit_lsl(X17, idx_reg, ARRAY_ELEMENT_SHIFT);
        self.emitter.emit_add(X17, arr_reg, X17);
        self.emitter.emit_add_imm(X0, X17, ARRAY_HEADER_SIZE);
        self.emitter.emit_add_imm(X1, X0, 8);

        // count = (len - index - 1) * 8.
        self.emitter.emit_ldr(X16, arr_reg, 0);
        self.emitter.emit_sub(X2, X16, idx_reg);
        self.emitter.emit_sub_imm(X2, X2, 1);
        self.emitter.emit_lsl(X2, X2, ARRAY_ELEMENT_SHIFT);

        self.emit_extern_call("_memmove");

        // Reload the array pointer (clobbered) and decrement len.
        self.emit_ldr_sp(arr_reg, remove_scratch);
        self.emitter.emit_ldr(X16, arr_reg, 0);
        self.emitter.emit_sub_imm(X16, X16, 1);
        self.emitter.emit_str(X16, arr_reg, 0);
      }

      Insn::ArrayPop { dst, array, ty_id } => {
        // Layout: [len:8][cap:8][data...]
        // 1. Load len, check > 0.
        // 2. Decrement len, store back.
        // 3. Load data[new_len] into dst.
        let arr_reg = self.alloc_reg(*array).unwrap_or(X0);

        // X16 = len.
        self.emitter.emit_ldr(X16, arr_reg, 0);
        // Check len > 0: CMP len, #0 → B.NE (skip panic).
        self.emitter.emit_cmp_imm(X16, 0);
        let bne_pos = self.emitter.current_offset();
        self.emitter.emit_bne(0); // placeholder
        // Panic: pop on empty array — exit(1).
        self.emitter.emit_mov_imm(X0, 1);
        self.emitter.emit_mov_imm(X16, SYS_EXIT);
        self.emitter.emit_svc(0);
        // Patch B.NE past panic.
        let here = self.emitter.current_offset() as i32;
        self
          .emitter
          .patch_bcond_at(bne_pos as usize, here - bne_pos as i32);

        // Reload len (X16 was clobbered).
        self.emitter.emit_ldr(X16, arr_reg, 0);
        // Decrement: new_len = len - 1.
        self.emitter.emit_sub_imm(X16, X16, 1);
        // Store new len.
        self.emitter.emit_str(X16, arr_reg, 0);

        // Load data[new_len]: base + 16 + new_len * 8.
        self.emitter.emit_lsl(X17, X16, ARRAY_ELEMENT_SHIFT);
        self.emitter.emit_add(X17, arr_reg, X17);
        self.emitter.emit_add_imm(X17, X17, ARRAY_HEADER_SIZE);

        let is_flt =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        if is_flt {
          let fp_dst = self.fp_reg_for_insn(idx).unwrap_or(D0);
          self.emitter.emit_ldr_fp(fp_dst, X17, 0);
        } else if let Some(dst_reg) = self.alloc_reg(*dst) {
          self.emitter.emit_ldr(dst_reg, X17, 0);
        }
      }

      // Type definitions — compile-time only for struct/const,
      // but enum declarations also register pretty-printer
      // metadata so `show(Loot::Gold(...))` can emit
      // `Loot::Gold(...)` instead of leaking a raw pointer.
      Insn::EnumDef {
        name,
        ty_id,
        variants,
        ..
      } => {
        self.register_enum_meta(*name, *ty_id, variants);
      }
      Insn::StructDef {
        name,
        ty_id,
        fields,
        ..
      } => {
        self.register_struct_meta(*name, *ty_id, fields);
      }
      Insn::ConstDef { .. }
      | Insn::ArrayTyDef { .. }
      | Insn::MapTyDef { .. } => {}

      // Enum construction: for unit variants (no fields),
      // the value is just the discriminant. For tuple
      // variants, allocate [tag, f0, f1, ...] on stack.
      // Enum construction: every variant (unit or tuple) now
      // lowers to a pointer into the stack struct area holding
      // `[tag, f0, f1, ...]`. Unit variants allocate a single
      // `[tag]` slot; tuple variants allocate `[tag, f0, ...]`.
      // Uniform representation means every enum value in a
      // register is a pointer, so `is_enum_value` can safely
      // include `Load` / `ArrayIndex` and `BinOp::Eq`/`Neq` on
      // enum operands can deref both sides to compare tags.
      // Cost: one extra stack slot + one store per unit variant
      // instance — dwarfed by the syscall cost of `show`.
      Insn::EnumConstruct {
        dst,
        variant,
        fields,
        ty_id,
        ..
      } => {
        let copied = self.emit_operand_copies(fields, all_insns);

        // The block is as wide as the largest variant of the
        // enum, so a copy of the value reads the same number of
        // words for every variant and stays inside the block.
        let slot_count = enum_construct_words(
          *ty_id,
          fields.len() as u32,
          self.type_view.map(|view| (view.tys, view.ty_table)),
        );
        let base = self.struct_base + self.next_struct_slot;

        // Pin down the per-construction payload types so the
        // pretty-printer can dispatch on the concrete payload
        // type rather than the enum template's generic `$T`.
        // Without this, `Maybe<str>::Some("hi")` falls through
        // to `emit_itoa_and_write` and prints the str header
        // pointer.
        let concrete_field_tys: Vec<TyId> = fields
          .iter()
          .map(|f| self.type_of(*f).unwrap_or(TyId(0)))
          .collect();

        self
          .value_enum_field_tys
          .insert(dst.0, (*variant, concrete_field_tys));

        // Store discriminant at base.
        self.emitter.emit_mov_imm(X16, *variant as u16);
        self.emit_str_sp(X16, base);

        // Store fields (if any) at base + (i+1)*8.
        for (i, field) in fields.iter().enumerate() {
          let off = base + (i as u32 + 1) * STACK_SLOT_SIZE;

          let operand = ConstructOperand {
            value: *field,
            copy: copy_of(&copied, i),
          };

          self.emit_construct_operand_store(operand, all_insns, off);
        }

        if let Some(dst_reg) = self.reg_for_insn(idx) {
          self.emit_add_sp_offset(dst_reg, base);
        }

        // Persist the slot for `Insn::Return`'s fallback —
        // if the regalloc didn't pick a register for this
        // composite value, Return rebuilds the SP+offset
        // pointer from this map.
        self.composite_value_slots.insert(*dst, base);

        self.next_struct_slot += slot_count * STACK_SLOT_SIZE;
      }

      // Struct construction: store fields into
      // pre-allocated frame slots. struct_base +
      // next_struct_slot is this struct's start offset
      // from SP.
      Insn::StructConstruct { dst, fields, .. } => {
        let copied = self.emit_operand_copies(fields, all_insns);
        let base = self.struct_base + self.next_struct_slot;

        for (i, field) in fields.iter().enumerate() {
          let off = base + i as u32 * STACK_SLOT_SIZE;

          let operand = ConstructOperand {
            value: *field,
            copy: copy_of(&copied, i),
          };

          self.emit_construct_operand_store(operand, all_insns, off);
        }

        // Set dst register to point at this struct's
        // base. Use ADD (not MOV) because ARM64 MOV
        // via ORR encodes register 31 as XZR, not SP.
        if let Some(dst_reg) = self.reg_for_insn(idx) {
          self.emit_add_sp_offset(dst_reg, base);
        }

        // Same fallback map as `Insn::EnumConstruct` so
        // `Insn::Return` can rebuild the SP+offset pointer
        // when no GP register was assigned.
        self.composite_value_slots.insert(*dst, base);

        self.next_struct_slot += fields.len() as u32 * STACK_SLOT_SIZE;
      }

      // Struct/tuple field access: load from
      // base + index * 8.
      // Tuple construction: same layout as structs.
      // Store each element at pre-allocated frame slots.
      Insn::TupleLiteral { dst, elements, .. } => {
        let copied = self.emit_operand_copies(elements, all_insns);
        let base = self.struct_base + self.next_struct_slot;

        for (i, elem) in elements.iter().enumerate() {
          let off = base + i as u32 * STACK_SLOT_SIZE;

          let operand = ConstructOperand {
            value: *elem,
            copy: copy_of(&copied, i),
          };

          self.emit_construct_operand_store(operand, all_insns, off);
        }

        if let Some(dst_reg) = self.reg_for_insn(idx) {
          self.emit_add_sp_offset(dst_reg, base);
        }

        // A returned tuple with no register is found again from
        // its frame slot, as a struct is.
        self.composite_value_slots.insert(*dst, base);

        self.next_struct_slot += elements.len() as u32 * STACK_SLOT_SIZE;

        let elem_tys: Vec<TyId> = elements
          .iter()
          .map(|e| self.value_types.get(&e.0).copied().unwrap_or(TyId(0)))
          .collect();

        self.value_tuple_elem_tys.insert(dst.0, elem_tys);
      }

      Insn::TupleIndex {
        dst,
        tuple,
        index,
        ty_id,
      } => {
        // Reactive `[]Struct` field read: `todos[i].field`. The
        // `tuple` is a virtual element — read the field as an `i64`
        // through the row-field FFI. Scalar fields only (the
        // captured key is `int`/`uint`/`bool`/`char`).
        if let Some(elem) = self.reactive_elem.get(&tuple.0).copied() {
          let dst_reg = self.alloc_reg(*dst);

          self.emit_state_arr_row_field_get(
            elem.slot,
            elem.row_off,
            *index,
            dst_reg,
          );

          return;
        }

        // A parameter-rooted read of a promoted invariant field:
        // the pointer already sits in its callee-saved register —
        // alias the value to it, emit nothing.
        if let Some(&param) = self.param_root_vids.get(&tuple.0)
          && let Some(reg) = self.promotion.field_ptr_of(param, *index)
        {
          self.promo_value_reg.insert(dst.0, reg);

          return;
        }

        let base_reg = self.alloc_reg(*tuple).unwrap_or(X0);
        let offset = *index * STACK_SLOT_SIZE;
        let is_flt =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        if is_flt {
          let fp_dst = self.fp_reg_for_insn(idx).unwrap_or(D0);

          self.emit_ldr_fp_at(fp_dst, base_reg, offset);
        } else if let Some(dst_reg) = self.alloc_reg(*dst) {
          self.emit_ldr_at(dst_reg, base_reg, offset);
        }
      }

      // Struct field write: store value to base + index * 8.
      // Float fields live in the FP file — a GP `STR` would
      // spill an uninitialized X register, so pick the store
      // by field type, mirroring the `TupleIndex` read.
      Insn::FieldStore {
        base,
        index,
        value,
        ty_id,
      } => {
        // Reactive `[]Struct` field write: `todos[i].field = v`. The
        // `base` is a virtual element — write the field through the
        // typed row-field setter, which overwrites the value and
        // marks the slot dirty so the bound list re-renders.
        if let Some(elem) = self.reactive_elem.get(&base.0).copied() {
          self.emit_state_arr_row_field_set(
            elem.slot,
            elem.row_off,
            *index,
            *value,
            *ty_id,
          );

          return;
        }

        if self.is_block(*ty_id) {
          // The allocator reloads both operands of a field store
          // into registers, so a missing one is its bug: stop here
          // in place of storing through a made-up register.
          let base_reg = self
            .alloc_reg(*base)
            .expect("the base of a field store has a register");
          let source_reg = self
            .alloc_reg(*value)
            .expect("the value of a field store has a register");

          self.emit_block_store(
            BlockSlot::Field {
              base: base_reg,
              index: *index,
            },
            AggregateSource {
              reg: source_reg,
              ty_id: *ty_id,
            },
          );

          return;
        }

        let base_reg = self.alloc_reg(*base).unwrap_or(X0);
        let field = WordAddress {
          base: base_reg,
          offset: *index * STACK_SLOT_SIZE,
        };
        let is_flt =
          ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;

        if is_flt {
          let fp_src = self.alloc_fp_reg(*value).unwrap_or(D0);

          self.emit_str_fp_at(fp_src, field);
        } else {
          let val_reg = self.alloc_reg(*value).unwrap_or(X1);

          self.emit_str_at(val_reg, field, X16);
        }
      }

      Insn::Cast {
        dst,
        src,
        from_ty,
        to_ty,
      } => {
        let from = from_ty.0;
        let to = to_ty.0;

        let float_range = FLOAT_TYPE_ID_MIN..=FLOAT_TYPE_ID_MAX;
        let is_from_float = float_range.contains(&from);
        let is_to_float = float_range.contains(&to);

        // FLOAT_TYPE_ID_MAX is `Arch`, NOT F64 — match the
        // f64 case against the dedicated `F64_TYPE_ID`.
        let is_from_f32 = from == FLOAT_TYPE_ID_MIN;
        let is_from_f64 = from == F64_TYPE_ID;
        let is_to_f32 = to == FLOAT_TYPE_ID_MIN;
        let is_to_f64 = to == F64_TYPE_ID;

        match (is_from_float, is_to_float) {
          // FP regs are uniformly 64-bit internally — f32→f64
          // is just a register move (no FCVT); only the
          // narrowing direction emits a real conversion.
          (true, true) if from != to => {
            let fp_src = self.alloc_fp_reg(*src).unwrap_or(D0);
            let fp_dst = self.alloc_fp_reg(*dst).unwrap_or(D0);

            if is_from_f64 && is_to_f32 {
              // Narrow, then widen back in place: the value must
              // stay an f64 (holding a single-precision number)
              // because every slot load, FP op and FFI seam reads
              // D registers. A lone `fcvt s, d` zeroes the upper
              // half and leaves an f32 bit pattern that later
              // reads as a denormal.
              self.emitter.emit_fcvt_d_to_s(fp_dst, fp_src);
              self.emitter.emit_fcvt_s_to_d(fp_dst, fp_dst);
            } else if is_from_f32 && is_to_f64 && fp_dst != fp_src {
              self.emitter.emit_fmov_fp(fp_dst, fp_src);
            }
          }
          (true, false) => {
            let fp_src = self.alloc_fp_reg(*src).unwrap_or(D0);
            let gp_dst = self.alloc_reg(*dst).unwrap_or(X0);

            self.emit_float_to_int(gp_dst, fp_src, to);
          }
          (false, true) => {
            let gp_src = self.alloc_reg(*src).unwrap_or(X0);
            let fp_dst = self.alloc_fp_reg(*dst).unwrap_or(D0);
            let is_unsigned = UNSIGNED_TYPE_IDS.contains(&from);

            // An f32 result converts straight to single and widens
            // back: converting to double first would round twice
            // and leave a value no f32 can hold.
            match (is_to_f32, is_unsigned) {
              (true, true) => {
                self.emitter.emit_ucvtf_s(fp_dst, gp_src);
                self.emitter.emit_fcvt_s_to_d(fp_dst, fp_dst);
              }
              (true, false) => {
                self.emitter.emit_scvtf_s(fp_dst, gp_src);
                self.emitter.emit_fcvt_s_to_d(fp_dst, fp_dst);
              }
              (false, true) => self.emitter.emit_ucvtf(fp_dst, gp_src),
              (false, false) => self.emitter.emit_scvtf(fp_dst, gp_src),
            }
          }
          // GP → GP: int/char/bytes/bool share the GP file. A
          // destination narrower than a register truncates even
          // when source and destination share a register.
          (false, false) => {
            let src_reg = self.alloc_reg(*src).unwrap_or(X0);
            let dst_reg = self.alloc_reg(*dst).unwrap_or(X0);

            match NarrowInt::of(to) {
              Some(NarrowInt {
                bits,
                is_signed: true,
              }) => self.emitter.emit_sign_extend(dst_reg, src_reg, bits),
              Some(NarrowInt {
                bits,
                is_signed: false,
              }) => self.emitter.emit_zero_extend(dst_reg, src_reg, bits),
              None if src_reg != dst_reg => {
                self.emitter.emit_mov_reg(dst_reg, src_reg);
              }
              None => {}
            }
          }
          // Same-width float cast (e.g. `cast f64 as f64`).
          (true, true) => {}
        }
      }

      // === STRUCTURED CONCURRENCY ===
      //
      // Each insn lowers to a `BL` placeholder plus an
      // extern-fixup record naming the runtime symbol.
      // The linker resolves these against
      // `libzo_runtime.dylib`. Arg-register marshaling
      // is minimal here — args already land in X0..X7
      // via the executor's value lowering.
      Insn::ChannelCreate {
        dst,
        elem_ty,
        capacity,
      } => {
        // ABI: `_zo_chan_new(elem_sz, capacity) -> *ZoChan`.
        // X0 = element size in bytes (known at compile
        // time from `elem_ty`), X1 = capacity (literal
        // from the SIR insn). Result pointer lands in
        // X0; `dst` captures the single chan handle.
        // The Tx/Rx distinction is ty-level only — the
        // subsequent TupleLiteral aliases the pointer
        // into two slots so `ch.0` and `ch.1` both
        // read the same runtime handle.
        let elem_sz = self.size_of_ty(*elem_ty);

        self.emit_mov_imm_64(X0, elem_sz as u64);
        self.emit_mov_imm_64(X1, *capacity as u64);

        self.emit_extern_call("_zo_chan_new");

        if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }
      Insn::ChannelSend { channel, value, .. } => {
        // ABI: `_zo_chan_send(chan, src: *const u8)`.
        // Values live in registers but the runtime
        // wants a pointer — spill to the scratch slot
        // reserved by the function prologue, pass its
        // address in X1.
        let slot = self.chan_scratch_base;

        let laid_out =
          self.emit_operand_copies(std::slice::from_ref(value), all_insns);

        if let Some(src_reg) = self.alloc_reg(*value) {
          self.emit_str_sp(src_reg, slot);
        }

        let channel_reg = self.alloc_reg(*channel);

        // A struct, tuple, fixed array or enum is the address of
        // a block in this frame. The receiver reads it from
        // another task, so the channel carries a copy on the
        // heap.
        //
        // The box comes back in X0, which may be where the
        // channel is: the channel waits in the second word of the
        // scratch, which a send does not use.
        if self.operand_copy(SEND_OPERAND).is_some() {
          let parked = slot + STACK_SLOT_SIZE;

          if let Some(ch_reg) = channel_reg {
            self.emit_str_sp(ch_reg, parked);
          }

          let flat = StructSource::Spilled(slot);

          if self.emit_operand_box(SEND_OPERAND as usize, &laid_out, flat) {
            self.emit_str_sp(X0, slot);
          }

          if channel_reg.is_some() {
            self.emit_ldr_sp(X0, parked);
          }
        } else if let Some(ch_reg) = channel_reg
          && ch_reg != X0
        {
          self.emitter.emit_mov_reg(X0, ch_reg);
        }

        self.emit_add_sp_offset(X1, slot);
        self.emit_extern_call("_zo_chan_send");
      }
      Insn::ChannelRecv {
        dst,
        channel,
        ty_id,
      } => {
        // ABI: `_zo_chan_recv(chan, dst: *mut u8)`.
        // The runtime writes `elem_sz` bytes into the
        // scratch slot, so the load is extended from that width.
        let slot = self.chan_scratch_base;

        if let Some(ch_reg) = self.alloc_reg(*channel)
          && ch_reg != X0
        {
          self.emitter.emit_mov_reg(X0, ch_reg);
        }

        self.emit_add_sp_offset(X1, slot);
        self.emit_extern_call("_zo_chan_recv");

        if let Some(dst_reg) = self.alloc_reg(*dst) {
          self.emit_ldr_sp(dst_reg, slot);
          self.emit_extend_memory_value(dst_reg, *ty_id);
        }
      }
      Insn::ChannelClose { channel } => {
        // ABI: `_zo_chan_close(chan)`. X0 carries the
        // channel handle. Wakes every parked waiter
        // runtime-side so they observe the closed
        // state on their next loop.
        if let Some(ch_reg) = self.alloc_reg(*channel)
          && ch_reg != X0
        {
          self.emitter.emit_mov_reg(X0, ch_reg);
        }

        self.emit_extern_call("_zo_chan_close");
      }
      Insn::FnAddr {
        dst,
        callee,
        callee_pack,
      } => {
        // Materialize the callee's code address into `dst`'s
        // register via an ADR placeholder, then record the
        // same user-function-address fixup `TaskSpawn` uses.
        // The fixup reads `rd` back from the emitted ADR, so
        // any destination register is preserved when patched.
        if let Some(dst_reg) = self.alloc_reg(*dst) {
          let adr_pos = self.emitter.current_offset();

          self.emitter.emit_address_placeholder(dst_reg);
          self
            .function_addr_fixups
            .push((adr_pos, (*callee, *callee_pack)));
        }
      }
      Insn::MakeClosure {
        dst,
        callee,
        callee_pack,
        captures,
      } => {
        // Box a first-class closure as `{ code_ptr, cap_0, … }`. The
        // box pointer IS the closure value; `CallIndirect` loads
        // `code_ptr` from the box and passes the box pointer as the
        // env.
        if let Some(dst_reg) = self.alloc_reg(*dst) {
          // Spill each capture to a scratch slot BEFORE the malloc.
          // `_malloc` clobbers the caller-saved bank, so a computed
          // capture (a `len`, a binop) held there would read garbage
          // once stored into the box after the call. A value the
          // allocator never parked in a register (a const, a load) is
          // re-emitted from its def; the rest spill from their live
          // register here while it is still valid.
          //
          // A capture with blocks under it is laid out in the frame
          // first, while its register still holds it.
          let laid_out = self.emit_operand_copies(captures, all_insns);
          let spill_base = self.struct_base + self.next_struct_slot;

          self.next_struct_slot += captures.len() as u32 * STACK_SLOT_SIZE;

          for (i, capture) in captures.iter().enumerate() {
            let off = spill_base + i as u32 * STACK_SLOT_SIZE;

            if self.materialize_value_into_x16(*capture, all_insns, 0) {
              self.emit_str_sp(X16, off);
            } else if let Some(reg) = self.alloc_reg(*capture) {
              self.emit_str_sp(reg, off);
            }
          }

          // A struct, tuple, fixed array or enum is the address of
          // a block in this frame. The closure may be called after
          // the frame is gone, so it captures a copy on the heap,
          // as it captures the value of a number.
          for position in 0..captures.len() {
            let off = spill_base + position as u32 * STACK_SLOT_SIZE;
            let flat = StructSource::Spilled(off);

            if self.emit_operand_box(position, &laid_out, flat) {
              self.emit_str_sp(X0, off);
            }
          }

          let size = closure_box::HEADER_SIZE as u64
            + (captures.len() as u64) * (STACK_SLOT_SIZE as u64);

          self.emit_mov_imm_64(X0, size);
          self.emit_extern_call("_malloc");
          self.emitter.emit_mov_reg(dst_reg, X0);

          // The code pointer (ADR placeholder + function fixup).
          let adr_pos = self.emitter.current_offset();

          self.emitter.emit_address_placeholder(X16);
          self
            .function_addr_fixups
            .push((adr_pos, (*callee, *callee_pack)));
          self.emitter.emit_str(
            X16,
            dst_reg,
            closure_box::CODE_PTR_OFFSET as i16,
          );

          // Each capture, reloaded from its scratch slot.
          for i in 0..captures.len() {
            let off = spill_base + i as u32 * STACK_SLOT_SIZE;

            self.emit_ldr_sp(X16, off);
            self.emitter.emit_str(
              X16,
              dst_reg,
              closure_box::capture_offset(i) as i16,
            );
          }

          // Tag the box so a call site tells it from a bare pointer.
          self.emitter.emit_mov_imm(X16, closure_box::TAG as u16);
          self.emitter.emit_orr(dst_reg, dst_reg, X16);
        }
      }
      Insn::TaskSpawn {
        dst,
        kind,
        callee,
        callee_pack,
        args,
        ..
      } => {
        if args.is_empty() {
          // ABI: `_zo_task_spawn(callee)`. `function_addr_fixups`
          // patches the ADR once the callee's final code offset
          // is known.
          let adr_pos = self.emitter.current_offset();

          self.emitter.emit_address_placeholder(X0);
          self
            .function_addr_fixups
            .push((adr_pos, (*callee, *callee_pack)));

          self.emit_extern_call(match kind {
            SpawnKind::Green => "_zo_task_spawn",
            SpawnKind::Thread => "_zo_task_spawn_thread",
          });
        } else {
          self.emit_spawn_with_args(SpawnSite {
            kind: *kind,
            callee: (*callee, *callee_pack),
            args,
            all_insns,
          });
        }

        // The handle is in X0. A program that never reads it can
        // never await the task, and only an await frees one, so
        // the runtime is told to free it when the task ends.
        let handle_is_read =
          self.value_use_counts.get(&dst.0).copied().unwrap_or(0) > 0;

        if !handle_is_read {
          self.emit_extern_call("_zo_task_detach");
        } else if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }
      Insn::TaskAwait { dst, task, .. } => {
        // ABI: `_zo_task_await(task: *ZoTask)` — X0
        // carries the task handle produced by a prior
        // `TaskSpawn`.
        if let Some(src) = self.alloc_reg(*task)
          && src != X0
        {
          self.emitter.emit_mov_reg(X0, src);
        }

        self.emit_extern_call("_zo_task_await");

        if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }
      // `nursery { body }` brackets a set of spawned
      // siblings. `NurseryBegin` is a no-op — the
      // scheduler queue is already in place. `NurseryEnd`
      // drains every ready task to completion so the
      // parent doesn't fall through the `}` leaving
      // orphaned green tasks in the queue. `supervise`
      // shares this drain path; the cascade semantics
      // are a runtime-side policy extension.
      Insn::NurseryBegin { .. } => {}
      Insn::NurseryEnd { .. } => {
        self.emit_extern_call("_zo_nursery_drain");
      }

      // Selective receive. Materializes the `chans`
      // array and output buffer in the function's
      // select-scratch area, loads the runtime ABI
      // registers, and calls `_zo_select_wait`. The arm
      // index (X0) lands in `out_which` for the arm
      // dispatch; the received value is read from the
      // scratch buffer by the companion `SelectRecv`
      // insn the executor emits immediately after.
      //
      // ABI: `_zo_select_wait(chans, nchans, out, sz)`.
      // Runtime loops polling each chan; first non-empty
      // wins and writes its value into `out`.
      Insn::SelectWait {
        out_which,
        chans,
        elem_ty,
      } => {
        let nchans = chans.len() as u32;
        let elem_sz = self.size_of_ty(*elem_ty);
        let chans_base = self.select_scratch_base;
        let out_base = chans_base + nchans * 8;

        // Spill each chan operand into the on-stack
        // array slot the runtime will index through.
        for (i, chan_vid) in chans.iter().enumerate() {
          if let Some(src) = self.alloc_reg(*chan_vid) {
            let off = chans_base + i as u32 * 8;

            self.emit_str_sp(src, off);
          }
        }

        // Zero the out buffer so the post-call LDR
        // reads any bytes the runtime didn't touch as
        // zero instead of stale stack contents. Wider
        // elem types (`elem_sz > 8`) are a later scope;
        // today the ABI tops out at 8-byte scalars and
        // pointer-backed 8-byte handles.
        self.emit_str_sp(XZR, out_base);

        // X0 = chans_array_ptr.
        self.emit_add_sp_offset(X0, chans_base);
        // X1 = nchans.
        self.emit_mov_imm_64(X1, nchans as u64);
        // X2 = out_value_ptr.
        self.emit_add_sp_offset(X2, out_base);
        // X3 = elem_sz.
        self.emit_mov_imm_64(X3, elem_sz as u64);

        self.emit_extern_call("_zo_select_wait");

        // X0 (arm index) → out_which reg.
        if let Some(dst_reg) = self.alloc_reg(*out_which)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }

      // Paired with the preceding `SelectWait`: loads
      // the runtime-written value from the scratch
      // buffer into the allocator-assigned `dst`
      // register. Split out so the register allocator
      // sees a single-dst insn per SIR entry.
      Insn::SelectRecv {
        dst,
        chans_len,
        ty_id,
        ..
      } => {
        let off = self.select_scratch_base + chans_len * 8;

        if let Some(dst_reg) = self.alloc_reg(*dst) {
          self.emit_ldr_sp(dst_reg, off);
          self.emit_extend_memory_value(dst_reg, *ty_id);
        }
      }

      // `t.cancelled()` method on `Task<T>` — reads the
      // shared cancel flag. ABI:
      // `_zo_task_is_cancelled(task) -> bool`, X0 = task
      // handle, X0 out = result.
      Insn::TaskCancelled { dst, task, .. } => {
        if let Some(ch_reg) = self.alloc_reg(*task)
          && ch_reg != X0
        {
          self.emitter.emit_mov_reg(X0, ch_reg);
        }

        self.emit_extern_call("_zo_task_is_cancelled");

        if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }

      // `t.cancel()` method on `Task<T>` — latches the
      // shared cancel flag. ABI: `_zo_task_cancel(task)`,
      // X0 = task handle. No result.
      Insn::TaskCancel { task } => {
        if let Some(ch_reg) = self.alloc_reg(*task)
          && ch_reg != X0
        {
          self.emitter.emit_mov_reg(X0, ch_reg);
        }

        self.emit_extern_call("_zo_task_cancel");
      }

      // Runtime `s[lo..hi]` when the bounds aren't
      // compile-time constants. ABI:
      // `_zo_str_slice(src, lo, hi) -> *str`; X0..X2
      // carry the args, result in X0.
      Insn::StrSlice {
        dst, src, lo, hi, ..
      } => {
        if let Some(src_reg) = self.alloc_reg(*src)
          && src_reg != X0
        {
          self.emitter.emit_mov_reg(X0, src_reg);
        }

        if let Some(lo_reg) = self.alloc_reg(*lo)
          && lo_reg != X1
        {
          self.emitter.emit_mov_reg(X1, lo_reg);
        }

        if let Some(hi_reg) = self.alloc_reg(*hi)
          && hi_reg != X2
        {
          self.emitter.emit_mov_reg(X2, hi_reg);
        }

        self.emit_extern_call("_zo_str_slice");

        if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }

      Insn::ToStr { dst, src, src_ty } => {
        if src_ty.0 == STR_TYPE_ID {
          let src_reg = self.alloc_reg(*src).unwrap_or(X0);
          let dst_reg = self.alloc_reg(*dst).unwrap_or(X0);

          if src_reg != dst_reg {
            self.emitter.emit_mov_reg(dst_reg, src_reg);
          }
        } else {
          let is_flt =
            src_ty.0 >= FLOAT_TYPE_ID_MIN && src_ty.0 <= FLOAT_TYPE_ID_MAX;

          if is_flt {
            if let Some(fp_src) = self.alloc_fp_reg(*src)
              && fp_src != D0
            {
              self.emitter.emit_fmov_fp(D0, fp_src);
            }

            self.emit_extern_call("_zo_float_to_str");
          } else if src_ty.0 == BOOL_TYPE_ID {
            if let Some(src_reg) = self.alloc_reg(*src)
              && src_reg != X0
            {
              self.emitter.emit_mov_reg(X0, src_reg);
            }

            self.emit_extern_call("_zo_bool_to_str");
          } else if src_ty.0 == CHAR_TYPE_ID {
            if let Some(src_reg) = self.alloc_reg(*src)
              && src_reg != X0
            {
              self.emitter.emit_mov_reg(X0, src_reg);
            }

            self.emit_extern_call("_zo_char_to_str");
          } else {
            if let Some(src_reg) = self.alloc_reg(*src)
              && src_reg != X0
            {
              self.emitter.emit_mov_reg(X0, src_reg);
            }

            self.emit_extern_call("_zo_int_to_str");
          }

          if let Some(dst_reg) = self.alloc_reg(*dst)
            && dst_reg != X0
          {
            self.emitter.emit_mov_reg(dst_reg, X0);
          }
        }
      }

      Insn::StringFormat { dst, segments, .. } => {
        let count = segments.len();
        let base = self.string_format_scratch_base;

        for (i, seg) in segments.iter().enumerate() {
          let off = base + (i as u32) * STACK_SLOT_SIZE;

          if let Some(slot) = self.stack_slot_of(*seg) {
            self.emit_ldr_sp(X16, slot);
            self.emit_str_sp(X16, off);
          } else if let Some(reg) = self.alloc_reg(*seg) {
            self.emit_str_sp(reg, off);
          }
        }

        self.emit_mov_imm_64(X0, count as u64);
        self.emit_add_sp_offset(X1, base);
        self.emit_extern_call("_zo_str_multi_concat");

        if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }

      // `any <Abstract>` boxing — lowers to
      // `_zo_dyn_box(src, vtable_ptr) -> fat_ptr`. X0
      // carries src, X1 the link-time-resolved vtable
      // address; the return fat-pointer is moved to dst.
      Insn::CoerceToDyn {
        dst,
        src,
        abstract_name,
        concrete_ty,
      } => 'arm: {
        let Some(vtable_sym) =
          self.resolve_vtable_sym(*abstract_name, *concrete_ty)
        else {
          break 'arm;
        };

        if let Some(src_reg) = self.alloc_reg(*src)
          && src_reg != X0
        {
          self.emitter.emit_mov_reg(X0, src_reg);
        }

        let adr_pos = self.emitter.current_offset();

        self.emitter.emit_address_placeholder(X1);
        self.vtable_addr_fixups.push((adr_pos, vtable_sym));

        self.emit_extern_call("_zo_dyn_box");

        if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }

      // Dynamic dispatch through a vtable. Receiver in
      // `recv` is a fat-pointer (heap-boxed 16 bytes:
      // data_ptr + vtable_ptr). Two LDRs unpack the
      // pair, a third LDR reads the method's address
      // out of the vtable, BLR jumps. Other args go in
      // X1..XN per the standard AAPCS.
      Insn::DynDispatch {
        dst,
        recv,
        method_index,
        args,
        ..
      } => {
        // Load recv (fat-pointer base) into a scratch.
        // Reuse X16 — the BL/BLR scratch register the
        // call ABI documents as caller-clobbered.
        if let Some(recv_reg) = self.alloc_reg(*recv)
          && recv_reg != X16
        {
          self.emitter.emit_mov_reg(X16, recv_reg);
        }

        // X0 ← data_ptr = [X16 + 0] (the `self`
        // argument for the dispatched method).
        self.emitter.emit_ldr(X0, X16, 0);

        // X16 ← vtable_ptr = [X16 + 8].
        self.emitter.emit_ldr(X16, X16, 8);

        // X17 ← slot_value = [X16 + 8 + idx*8]. The
        // `+ 8` skips the vtable's size_of_data slot;
        // each method slot is 8 bytes. The slot stores
        // `method_addr − vtable_addr` (a signed
        // 64-bit relative offset) so the value
        // survives ASLR — both ends slide by the same
        // load bias.
        self.emit_ldr_at(X17, X16, 8 + *method_index * 8);

        // X16 ← X16 (vtable_addr) + X17 (offset to
        // method) = absolute method address at the
        // CURRENT load base.
        self.emitter.emit_add(X16, X16, X17);

        // Place explicit args into X1..XN. Limited to
        // 7 regs (X1..X7) — extra args spill to stack
        // via the existing per-call helper. For now,
        // direct-register only; extension to spill is
        // a follow-up that mirrors `Insn::Call`'s arg
        // handling.
        // Explicit args go in X1..X7. AAPCS_ARG_REGS[0]
        // (X0) is already occupied by `self` (data_ptr).
        for (i, arg) in args.iter().enumerate() {
          let Some(&target) = AAPCS_ARG_REGS.get(i + 1) else {
            break;
          };

          if let Some(slot) = self.stack_slot_of(*arg) {
            self.emit_ldr_sp(target, slot);
          } else if let Some(arg_reg) = self.alloc_reg(*arg)
            && arg_reg != target
          {
            self.emitter.emit_mov_reg(target, arg_reg);
          }
        }

        self.emitter.emit_blr(X16);

        // Result lands in X0 per AAPCS — move to dst's
        // allocated register if different.
        if let Some(dst_reg) = self.alloc_reg(*dst)
          && dst_reg != X0
        {
          self.emitter.emit_mov_reg(dst_reg, X0);
        }
      }

      Insn::TestBegin { count } => {
        self.emitter.emit_mov_imm(X0, *count as u16);
        self.emit_extern_call("_zo_test_begin");
      }
      Insn::TestRun {
        callee,
        callee_pack,
      } => {
        // X0 = callee function address (same ADR+fixup
        // mechanism as TaskSpawn).
        let callee_adr = self.emitter.current_offset();

        self.emitter.emit_address_placeholder(X0);
        self
          .function_addr_fixups
          .push((callee_adr, (*callee, *callee_pack)));

        // X1 = name string pointer. Reuse the string
        // literal mechanism — emit a length-prefixed
        // string and an ADR fixup. The runtime reads
        // raw bytes via (ptr, len).
        let name_str = self.interner.get(*callee);
        let name_len = name_str.len();

        if !self.string_data_seen.contains(callee) {
          let mut buffer = Buffer::new();
          let len_bytes = (name_len as u64).to_le_bytes();

          buffer.bytes(&len_bytes);
          buffer.bytes(name_str.as_bytes());
          buffer.bytes(b"\0");
          self.string_data.push((*callee, buffer.finish()));
          self.string_data_seen.insert(*callee);
        }

        let name_adr = self.emitter.current_offset();

        self.string_fixups.push((name_adr, *callee));
        self.emitter.emit_address_placeholder(X1);
        // Skip the 8-byte length prefix — runtime
        // receives raw bytes, not the zo string layout.
        self.emitter.emit_add_imm(X1, X1, 8);

        // X2 = name length.
        self.emitter.emit_mov_imm(X2, name_len as u16);
        self.emit_extern_call("_zo_test_run_one");
      }
      Insn::TestSummary => {
        self.emit_extern_call("_zo_test_summary");
      }

      _ => {}
    }
  }

  /// Maps a `TyId` to the `Symbol` that identifies its
  /// concrete nominal type — the same key
  /// `abstract_impls` uses. Struct / enum return their
  /// own name. Unknown shapes return `None`.
  fn concrete_ty_sym(&self, ty_id: TyId) -> Option<Symbol> {
    let view = self.type_view?;
    let ty = *view.tys.get(ty_id.0 as usize)?;

    match ty {
      Ty::Struct(sid) => view.ty_table.struct_ty(sid).map(|s| s.name),
      Ty::Enum(eid) => view.ty_table.enum_ty(eid).map(|e| e.name),
      _ => None,
    }
  }

  /// Looks up the pre-interned `__zo_vtable_<Abs>__<Ty>`
  /// symbol for an `(abstract, concrete TyId)` pair.
  /// Returns `None` when the type doesn't name a nominal
  /// or no `apply Abstract for Type` impl is in scope —
  /// in both cases `Insn::CoerceToDyn` lowering bails
  /// out without emitting the call.
  fn resolve_vtable_sym(
    &self,
    abstract_name: Symbol,
    concrete_ty: TyId,
  ) -> Option<Symbol> {
    let concrete_sym = self.concrete_ty_sym(concrete_ty)?;
    self
      .abstract_impls
      .get(&(abstract_name, concrete_sym))
      .map(|im| im.vtable_sym)
  }

  /// Convert X0 (unsigned int) to decimal string on the
  /// stack and write it to file descriptor `fd`.
  ///
  /// Algorithm: repeatedly divide by 10, push ASCII digits
  /// onto a stack buffer in reverse, then write.
  /// Compile-time type dispatch for a single argument
  /// (Graydon style). Emits the appropriate write for
  /// str, int, or float to the given fd.
  fn emit_typed_write(&mut self, arg_vid: Option<ValueId>, fd: u16) {
    let is_str = arg_vid.is_some_and(|v| self.is_string_value(v));
    let is_flt = arg_vid.is_some_and(|v| self.is_float_value(v));
    let is_bool = arg_vid.is_some_and(|v| self.is_bool_value(v));
    let is_char = arg_vid.is_some_and(|v| self.is_char_value(v));
    let enum_ty = arg_vid.and_then(|v| self.is_enum_value(v));

    // Check if the most recent emitted instruction was a
    // math intrinsic (FSQRT, FRINTM, etc.). The result
    // is in D0 and should use the float showln path.
    let is_flt = is_flt || self.last_was_math_intrinsic;

    self.last_was_math_intrinsic = false;

    if is_flt {
      // FP regs are uniformly 64-bit internally (see
      // `ConstFloat` / `Cast`), so D0 already holds the f64
      // bit pattern even for an `f32`-typed value — no FCVT
      // is needed before the call. `_zo_float_to_str` takes
      // its f64 argument in D0 (AAPCS64) and returns a zo
      // `str` pointer in X0; `emit_extern_call` reloads only
      // X1..X15, leaving that return value intact.
      if let Some(fp_src) = arg_vid.and_then(|v| self.alloc_fp_reg(v))
        && fp_src != D0
      {
        self.emitter.emit_fmov_fp(D0, fp_src);
      }

      self.emit_extern_call("_zo_float_to_str");
      self.emit_zo_str_write(X0, fd);
    } else if is_bool && arg_vid.is_some() {
      if let Some(src) = arg_vid.and_then(|v| self.alloc_reg(v))
        && src != X0
      {
        self.emitter.emit_mov_reg(X0, src);
      }

      self.emit_bool_and_write(fd);
    } else if is_char && arg_vid.is_some() {
      if let Some(src) = arg_vid.and_then(|v| self.alloc_reg(v))
        && src != X0
      {
        self.emitter.emit_mov_reg(X0, src);
      }

      self.emit_char_and_write(fd);
    } else if let Some(ty_id) = enum_ty
      && let Some(vid) = arg_vid
    {
      // Enum scrutinee — dispatch into the pretty-printer
      // rather than leaking the pointer to `itoa`. Every
      // enum value in a register is now a pointer to
      // `[tag, f0, f1, ...]` on the stack (uniform repr);
      // `emit_enum_write` loads the tag and cmp-chains on
      // it.
      self.emit_enum_write(vid, ty_id, fd);
    } else if let Some(elem_ty) = arg_vid.and_then(|v| self.is_array_value(v))
      && let Some(vid) = arg_vid
    {
      // Dynamic array — walk `[len, cap, e0, e1, ...]` and
      // format each element via `emit_field_write`. Without
      // this branch the pointer falls through to `itoa` and
      // prints as a raw address.
      self.emit_array_write(vid, elem_ty, fd);
    } else if let Some((kf, vf)) = arg_vid.and_then(|v| self.is_map_value(v))
      && let Some(vid) = arg_vid
    {
      // HashMap — load `m.ptr` and hand the iteration off
      // to `_zo_map_show` in the runtime. The runtime walks
      // occupied slots and formats each `key: value` using
      // the `MapFmt` discriminants we passed; codegen never
      // sees the slot bytes itself.
      self.emit_map_write(vid, kf, vf, fd);
    } else if let Some(elem_fmt) = arg_vid.and_then(|v| self.is_vec_value(v))
      && let Some(vid) = arg_vid
    {
      // `Vec<$T>` — same shape as map: load `v.ptr`, hand
      // off to `_zo_vec_show` with the element kind.
      // Dispatched BEFORE `is_struct_value` because Vec is
      // structurally `struct Vec { ptr: int }` — the struct
      // walker would print `Vec { ptr: <int> }` instead of
      // the elements.
      self.emit_vec_write(vid, elem_fmt, fd);
    } else if let Some(key_fmt) = arg_vid.and_then(|v| self.is_set_value(v))
      && let Some(vid) = arg_vid
    {
      // `HashSet<$K>` — same shape as Vec, routed to
      // `_zo_set_show`. Same struct-walker shadowing
      // concern as Vec.
      self.emit_set_write(vid, key_fmt, fd);
    } else if let Some(elem_tys) = arg_vid.and_then(|v| self.is_tuple_value(v))
      && let Some(vid) = arg_vid
    {
      // Tuple — `(e0, e1, ...)`. Same memory layout as a
      // struct (8-byte slots in declaration order); we walk
      // and dispatch each slot through `emit_field_write`.
      self.emit_tuple_write(vid, &elem_tys, fd);
    } else if let Some(ty_id) = arg_vid.and_then(|v| self.is_struct_value(v))
      && let Some(vid) = arg_vid
    {
      // Struct — `Name { f0: v0, f1: v1, ... }`. Receiver
      // register holds the struct base pointer; field
      // labels and types come from the per-StructDef
      // `struct_metas` entry.
      self.emit_struct_write(vid, ty_id, fd);
    } else if !is_str && arg_vid.is_some() {
      if let Some(src) = arg_vid.and_then(|v| self.alloc_reg(v))
        && src != X0
      {
        self.emitter.emit_mov_reg(X0, src);
      }

      // SPARSE map: a missing entry means the literal is plain
      // decimal, so it never affects existing `showln(int)`.
      let base = arg_vid
        .and_then(|v| self.int_bases.get(&v.0).copied())
        .unwrap_or(Base::Decimal);

      let sign = arg_vid
        .and_then(|v| self.type_of(v))
        .map_or(IntSign::Signed, IntSign::of);

      self.emit_itoa_and_write(fd, base, sign);
    } else if is_str {
      // String: single pointer to [len: u64][bytes][null].
      let ptr = arg_vid.and_then(|v| self.alloc_reg(v)).unwrap_or(X1);

      self.emit_zo_str_write(ptr, fd);
    } else {
      // No argument — emit empty write.
      self.emitter.emit_mov_imm(X16, SYS_WRITE);
      self.emitter.emit_mov_imm(X0, fd);
      self.emitter.emit_svc(0);
    }
  }

  /// Record `Insn::EnumDef` metadata and pre-bake each
  /// variant's display string (`"EnumName::VariantName"`) into
  /// `string_data` under a synthetic symbol. Same technique as
  /// `emit_bool_and_write`'s "true" / "false" interning, scaled
  /// to one synthetic symbol per enum variant. Called once per
  /// enum at codegen time.
  fn register_enum_meta(
    &mut self,
    name: Symbol,
    ty_id: TyId,
    variants: &[(Symbol, u32, Vec<TyId>)],
  ) {
    if self.enum_metas.contains_key(&ty_id.0) {
      return;
    }

    let enum_str = self.interner.get(name).to_owned();
    let mut variant_metas = Vec::with_capacity(variants.len());

    for (vname, disc, fields) in variants {
      let var_str = self.interner.get(*vname);
      let display = format!("{enum_str}::{var_str}");
      let display_sym = Symbol(self.next_enum_sym);

      self.next_enum_sym += 1;

      let mut buf = Buffer::new();
      let bytes = display.as_bytes();

      buf.bytes(&(bytes.len() as u64).to_le_bytes());
      buf.bytes(bytes);
      buf.bytes(b"\0");

      self.string_data.push((display_sym, buf.finish()));
      self.string_data_seen.insert(display_sym);

      variant_metas.push(VariantMeta {
        discriminant: *disc,
        field_tys: fields.clone(),
        display_sym,
      });
    }

    let any_tuple = variant_metas.iter().any(|v| !v.field_tys.is_empty());

    if any_tuple {
      self.register_punctuation_sym(ENUM_OPEN_PAREN_SYM, b"(");
      self.register_punctuation_sym(ENUM_COMMA_SPACE_SYM, b", ");
      self.register_punctuation_sym(ENUM_CLOSE_PAREN_SYM, b")");
    }

    self.enum_metas.insert(
      ty_id.0,
      EnumMeta {
        variants: variant_metas,
      },
    );
  }

  fn register_punctuation_sym(&mut self, sym: Symbol, text: &[u8]) {
    if self.string_data_seen.contains(&sym) {
      return;
    }

    let mut buf = Buffer::new();

    buf.bytes(&(text.len() as u64).to_le_bytes());
    buf.bytes(text);
    buf.bytes(b"\0");

    self.string_data.push((sym, buf.finish()));
    self.string_data_seen.insert(sym);
  }

  /// Pretty-print an enum value. Unit variants leave the
  /// discriminant directly in the allocated register; tuple
  /// variants leave a pointer to `[tag, f0, f1, ...]` in the
  /// register. We can't statically tell the two shapes apart
  /// per call site, so we lower both through a shared cmp-chain
  /// on the discriminant. For tuple variants, the discriminant
  /// is fetched via `LDR [ptr, #0]`; for unit variants, the
  /// register already holds the discriminant. Since we
  /// dispatch by tag value and every enum's discriminants are
  /// densely packed, the cmp-chain is correct for both shapes
  /// as long as unit variants never share their discriminant
  /// with a tuple variant — which is guaranteed because unit
  /// and tuple variants inside one enum share one discriminant
  /// namespace.
  ///
  /// Payload printing is deferred to a follow-up: v1 just
  /// emits the variant name (`"Loot::Gold"`), not the fields.
  /// Users who need the fields access them individually until
  /// the recursive field print lands.
  fn emit_enum_write(&mut self, vid: ValueId, ty_id: TyId, fd: u16) {
    let Some(meta) = self.enum_metas.get(&ty_id.0) else {
      if let Some(src) = self.alloc_reg(vid)
        && src != X0
      {
        self.emitter.emit_mov_reg(X0, src);
      }

      self.emit_itoa_and_write(fd, Base::Decimal, IntSign::Signed);

      return;
    };

    let mut variants = meta.variants_view();

    // Substitute the construction-site payload types for the
    // matching variant. Generic enums register the template's
    // `Ty::Infer($T)` field types in `enum_metas`; without
    // this override the str payload of `Maybe<str>::Some("hi")`
    // would dispatch through the integer writer.
    if let Some((variant, concrete)) = self.value_enum_field_tys.get(&vid.0)
      && let Some(slot) =
        variants.iter_mut().find(|(disc, _, _)| disc == variant)
      && slot.2.len() == concrete.len()
    {
      slot.2 = concrete.clone();
    }

    let src = self.alloc_reg(vid).unwrap_or(X0);

    // Save enum pointer in X19 (callee-saved, outside
    // allocator pool) so it survives write syscalls.
    self.emitter.emit_mov_reg(Register::new(19), src);
    self.emit_enum_walk_from_x19(&variants, fd);
  }

  /// Body of the enum pretty-printer factored to assume the
  /// enum's pointer already lives in X19. This is the
  /// recursion entry point: when a struct or array element is
  /// itself an enum, `emit_field_write` pushes the outer
  /// X19..X22, moves X0 → X19, calls this, then pops.
  ///
  /// All enum values — unit and tuple — are heap/stack
  /// allocations laid out as `[disc:u64][f0:u64]...`, so X19
  /// is always a valid pointer to the discriminant slot.
  fn emit_enum_walk_from_x19(
    &mut self,
    variants: &[(u32, Symbol, Vec<TyId>)],
    fd: u16,
  ) {
    self.emitter.emit_ldr(X17, Register::new(19), 0);

    // Take the scratch vec out so we can mutate it while
    // also calling other `&mut self` methods (the
    // emitter, synth-str helpers) inside the loop. The
    // capacity is preserved across enum walks via the
    // restore at the end.
    let mut done_fixups = std::mem::take(&mut self.enum_walk_done_fixups);

    done_fixups.clear();

    for (disc, display_sym, field_tys) in variants {
      self.emit_cmp_discriminant(X17, *disc);

      let bne_pos = self.emitter.current_offset();
      self.emitter.emit_bne(0);

      self.emit_synthetic_str_write(*display_sym, fd);

      if !field_tys.is_empty() {
        self.emit_synthetic_str_write(ENUM_OPEN_PAREN_SYM, fd);

        for (i, field_ty) in field_tys.iter().enumerate() {
          let offset = (i as u32 + ENUM_PAYLOAD_BASE_SLOT) * STACK_SLOT_SIZE;

          self.emit_ldr_at(X0, Register::new(19), offset);

          self.emit_field_write(*field_ty, fd, true);

          if i + 1 < field_tys.len() {
            self.emit_synthetic_str_write(ENUM_COMMA_SPACE_SYM, fd);
          }
        }

        self.emit_synthetic_str_write(ENUM_CLOSE_PAREN_SYM, fd);
      }

      let done_pos = self.emitter.current_offset();
      self.emitter.emit_b(0);
      done_fixups.push(done_pos as usize);

      let after_body = self.emitter.current_offset() as i32;
      self
        .emitter
        .patch_bcond_at(bne_pos as usize, after_body - bne_pos as i32);
    }

    let done_label = self.emitter.current_offset() as i32;

    for &pos in &done_fixups {
      self.emitter.patch_b_at(pos, done_label - pos as i32);
    }

    // Restore the scratch vec so its capacity carries
    // over to the next enum walk.
    self.enum_walk_done_fixups = done_fixups;
  }

  fn emit_synthetic_str_write(&mut self, sym: Symbol, fd: u16) {
    let adr_pos = self.emitter.current_offset();

    self.string_fixups.push((adr_pos, sym));
    self.emitter.emit_address_placeholder(X16);
    self.emitter.emit_ldr(X2, X16, 0);
    self.emitter.emit_add_imm(X1, X16, 8);
    self.emitter.emit_mov_imm(X16, SYS_WRITE);
    self.emitter.emit_mov_imm(X0, fd);
    self.emitter.emit_svc(0);
  }

  fn emit_field_write(&mut self, ty_id: TyId, fd: u16, quoted: bool) {
    // Nested aggregates (array / struct / enum) all use the
    // same recursion shape: save outer X19..X22, move the
    // payload pointer X0 → X19, run the walker, restore. The
    // metadata lookups are lazy and mutually exclusive —
    // probing in order short-circuits before the next one
    // runs, and the enum branch only allocates its variants
    // snapshot when it actually fires.
    if let Some(elem_ty) = self.array_metas.get(&ty_id.0).map(|m| m.elem_ty) {
      self.emit_pp_state_push();
      self.emitter.emit_mov_reg(Register::new(19), X0);
      self.emit_array_walk_from_x19(elem_ty, fd);
      self.emit_pp_state_pop();

      return;
    }

    if self.struct_metas.contains_key(&ty_id.0) {
      self.emit_pp_state_push();
      self.emitter.emit_mov_reg(Register::new(19), X0);
      self.emit_struct_walk_from_x19(ty_id, fd);
      self.emit_pp_state_pop();

      return;
    }

    if let Some(meta) = self.enum_metas.get(&ty_id.0) {
      let variants = meta.variants_view();

      self.emit_pp_state_push();
      self.emitter.emit_mov_reg(Register::new(19), X0);
      self.emit_enum_walk_from_x19(&variants, fd);
      self.emit_pp_state_pop();

      return;
    }

    let is_str = ty_id.0 == STR_TYPE_ID;
    let is_float = ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX;
    let is_bool = ty_id.0 == BOOL_TYPE_ID;
    let is_char = ty_id.0 == CHAR_TYPE_ID;

    if is_str {
      // Mirror Rust Debug — strings nested inside an enum
      // / array / map carry surrounding `"`s; the top-level
      // `showln(s)` path passes `quoted = false`. The
      // payload pointer arrives in X0 from the caller's
      // load, so save it in a scratch outside the array /
      // enum writer's working set (X19..X22) across the
      // punctuation syscall, which trashes X0-X17.
      if quoted {
        self.register_punctuation_sym(STR_DQUOTE_SYM, b"\"");
        self.emitter.emit_mov_reg(Register::new(23), X0);
        self.emit_synthetic_str_write(STR_DQUOTE_SYM, fd);
        self.emitter.emit_mov_reg(X0, Register::new(23));
      }

      self.emitter.emit_ldr(X2, X0, 0);
      self.emitter.emit_add_imm(X1, X0, 8);
      self.emitter.emit_mov_imm(X16, SYS_WRITE);
      self.emitter.emit_mov_imm(X0, fd);
      self.emitter.emit_svc(0);

      if quoted {
        self.emit_synthetic_str_write(STR_DQUOTE_SYM, fd);
      }
    } else if is_float {
      // The field's raw 64-bit slot arrives in X0 as an f64
      // bit pattern; move it to D0 and hand off to the
      // shortest-round-trip formatter. `_zo_float_to_str`
      // returns a zo `str` pointer in X0 — same write shape
      // as the `is_str` arm above.
      self.emitter.emit_fmov_gp_to_fp(D0, X0);
      self.emit_extern_call("_zo_float_to_str");
      self.emit_zo_str_write(X0, fd);
    } else if is_bool {
      self.emit_bool_and_write(fd);
    } else if is_char {
      self.emit_char_and_write(fd);
    } else {
      self.emit_itoa_and_write(fd, Base::Decimal, IntSign::of(ty_id));
    }
  }

  /// Push the four pretty-printer state registers
  /// (X19 / X20 / X21 / X22) onto the stack ahead of a
  /// recursive `emit_*_walk_from_x19` call. Uses pre-indexed
  /// STP so each pair drops 16 bytes in one instruction. The
  /// peer `emit_pp_state_pop` undoes both pushes in reverse
  /// order with post-indexed LDP.
  fn emit_pp_state_push(&mut self) {
    self
      .emitter
      .emit_stp(Register::new(19), Register::new(20), SP, -16);
    self
      .emitter
      .emit_stp(Register::new(21), Register::new(22), SP, -16);
  }

  /// Pop the four pretty-printer state registers in the
  /// reverse order of `emit_pp_state_push`.
  fn emit_pp_state_pop(&mut self) {
    self
      .emitter
      .emit_ldp(Register::new(21), Register::new(22), SP, 16);
    self
      .emitter
      .emit_ldp(Register::new(19), Register::new(20), SP, 16);
  }

  /// Pretty-print a dynamic array value as `[e0, e1, ...]`.
  ///
  /// Layout (from `Insn::ArrayLiteral` codegen):
  /// `[len:u64][cap:u64][e0:u64][e1:u64]...`. Elements are
  /// uniform 8-byte slots regardless of element type — ints
  /// as-is, floats reinterpreted, strings/arrays as pointers.
  ///
  /// The loop keeps state in callee-saved regs so write
  /// syscalls (which trash X0-X17) don't lose it:
  /// - X19 = array base pointer
  /// - X20 = length
  /// - X21 = index `i`
  ///
  /// Element dispatch reuses `emit_field_write` — same
  /// per-type branching as the enum pretty-printer uses for
  /// payload fields.
  fn emit_array_write(&mut self, vid: ValueId, elem_ty: TyId, fd: u16) {
    let src = self.alloc_reg(vid).unwrap_or(X0);

    self.register_punctuation_sym(ARRAY_OPEN_BRACKET_SYM, b"[");
    self.register_punctuation_sym(ARRAY_CLOSE_BRACKET_SYM, b"]");
    self.register_punctuation_sym(ENUM_COMMA_SPACE_SYM, b", ");

    // Top-level entry: move the receiver into X19 so the
    // walk can use it as the base register. Recursive
    // entries (`emit_field_write` → array element that is
    // itself an array) call `emit_array_walk_from_x19`
    // directly after pushing the outer caller's X19..X22.
    self.emitter.emit_mov_reg(Register::new(19), src);
    self.emit_array_walk_from_x19(elem_ty, fd);
  }

  /// Body of the array pretty-printer factored to assume the
  /// array's base pointer already lives in X19. This shape is
  /// the recursion entry point: when an element is itself an
  /// array, `emit_field_write` pushes X19..X22 onto the stack,
  /// loads the inner base into X19, and re-enters here. The
  /// outer state survives because every level pushes and pops
  /// its own X19..X22 pair.
  fn emit_array_walk_from_x19(&mut self, elem_ty: TyId, fd: u16) {
    let r_base = Register::new(19);
    let r_len = Register::new(20);
    let r_idx = Register::new(21);
    let r_tmp = Register::new(22);

    // Load length from base[0], zero the index.
    self.emitter.emit_ldr(r_len, r_base, 0);
    self.emitter.emit_mov_imm(r_idx, 0);

    // Opening bracket.
    self.emit_synthetic_str_write(ARRAY_OPEN_BRACKET_SYM, fd);

    // loop_start:
    let loop_start = self.emitter.current_offset();

    // CMP X21, X20; B.GE loop_end (patch later).
    self.emitter.emit_cmp(r_idx, r_len);

    let bge_pos = self.emitter.current_offset();

    self.emitter.emit_bge(0);

    // CBZ X21, skip_sep (patch later) — if i == 0, don't
    // emit a leading ", ".
    let cbz_pos = self.emitter.current_offset();

    self.emitter.emit_cbz(r_idx, 0);

    self.emit_synthetic_str_write(ENUM_COMMA_SPACE_SYM, fd);

    // skip_sep:
    let skip_sep = self.emitter.current_offset() as i32;

    self
      .emitter
      .patch_cbz_at(cbz_pos as usize, (skip_sep - cbz_pos as i32) >> 2);

    // X22 = i * 8; X22 += 16; X22 += base.
    self.emitter.emit_lsl(r_tmp, r_idx, 3);
    self.emitter.emit_add_imm(r_tmp, r_tmp, ARRAY_HEADER_SIZE);
    self.emitter.emit_add(r_tmp, r_base, r_tmp);
    // LDR X0, [X22].
    self.emitter.emit_ldr(X0, r_tmp, 0);

    // Dispatch on element type.
    self.emit_field_write(elem_ty, fd, true);

    // Reload index into X21 — `emit_field_write` may have
    // recursed into another array / struct printer that
    // popped its own pushed X21 back, but the re-pop
    // restores the OUTER caller's X21 (this loop's index)
    // before this point in the sequence. No reload needed.

    // i++, B loop_start.
    self.emitter.emit_add_imm(r_idx, r_idx, 1);

    let back_pos = self.emitter.current_offset() as i32;

    self.emitter.emit_b(loop_start as i32 - back_pos);

    // loop_end:
    let loop_end = self.emitter.current_offset() as i32;

    self
      .emitter
      .patch_bcond_at(bge_pos as usize, loop_end - bge_pos as i32);

    // Closing bracket.
    self.emit_synthetic_str_write(ARRAY_CLOSE_BRACKET_SYM, fd);
  }

  /// Pretty-print a tuple value as `(e0, e1, ...)`.
  ///
  /// Layout matches `Insn::TupleLiteral` codegen: 8-byte
  /// slots in declaration order, base pointer in the
  /// receiver register. Element count is statically known
  /// from the construction-site override, so this is a
  /// straight-line unrolled walk — no loop, no length
  /// header to read.
  fn emit_tuple_write(&mut self, vid: ValueId, elem_tys: &[TyId], fd: u16) {
    self.register_punctuation_sym(TUPLE_OPEN_PAREN_SYM, b"(");
    self.register_punctuation_sym(TUPLE_CLOSE_PAREN_SYM, b")");
    self.register_punctuation_sym(ENUM_COMMA_SPACE_SYM, b", ");

    let src = self.alloc_reg(vid).unwrap_or(X0);

    // Save the tuple base in X19 (callee-saved, outside
    // the allocator pool) — every write syscall trashes
    // X0..X17, so the base must live somewhere stable for
    // the per-element load loop.
    self.emitter.emit_mov_reg(Register::new(19), src);

    self.emit_synthetic_str_write(TUPLE_OPEN_PAREN_SYM, fd);

    for (i, ty) in elem_tys.iter().enumerate() {
      let off = i as u32 * STACK_SLOT_SIZE;

      self.emit_ldr_at(X0, Register::new(19), off);
      self.emit_field_write(*ty, fd, true);

      if i + 1 < elem_tys.len() {
        self.emit_synthetic_str_write(ENUM_COMMA_SPACE_SYM, fd);
      }
    }

    self.emit_synthetic_str_write(TUPLE_CLOSE_PAREN_SYM, fd);
  }

  /// Record `Insn::StructDef` metadata and pre-bake the
  /// struct header (`"Name { "`) plus each field label
  /// (`"field: "`) into `string_data` under synthetic symbols.
  /// `emit_struct_write` consumes these to produce
  /// `Name { f0: v0, f1: v1, ... }` without any runtime
  /// formatting.
  fn register_struct_meta(
    &mut self,
    name: Symbol,
    ty_id: TyId,
    fields: &[(Symbol, TyId, bool)],
  ) {
    if self.struct_metas.contains_key(&ty_id.0) {
      return;
    }

    let struct_str = self.interner.get(name).to_owned();
    let header = format!("{struct_str} {{ ");
    let header_sym = Symbol(self.next_enum_sym);

    self.next_enum_sym += 1;

    self.intern_synthetic_str(header_sym, header.as_bytes());

    let mut field_metas = Vec::with_capacity(fields.len());

    for (fname, fty, _has_default) in fields {
      let fname_str = self.interner.get(*fname);
      let label = format!("{fname_str} = ");
      let label_sym = Symbol(self.next_enum_sym);

      self.next_enum_sym += 1;

      self.intern_synthetic_str(label_sym, label.as_bytes());

      field_metas.push(StructFieldMeta {
        label_sym,
        ty_id: *fty,
      });
    }

    self.register_punctuation_sym(STRUCT_CLOSE_BRACE_SYM, b" }");
    self.register_punctuation_sym(ENUM_COMMA_SPACE_SYM, b", ");

    self.struct_metas.insert(
      ty_id.0,
      StructMeta {
        header_sym,
        fields: field_metas,
      },
    );
  }

  /// Helper used by `register_struct_meta` to push a length-
  /// prefixed string into `string_data` under a synthetic
  /// symbol, matching the format `emit_synthetic_str_write`
  /// expects.
  fn intern_synthetic_str(&mut self, sym: Symbol, bytes: &[u8]) {
    let mut buf = Buffer::new();

    buf.bytes(&(bytes.len() as u64).to_le_bytes());
    buf.bytes(bytes);
    buf.bytes(b"\0");

    self.string_data.push((sym, buf.finish()));
    self.string_data_seen.insert(sym);
  }

  /// Pretty-print a struct value as `Name { f0: v0, ... }`.
  ///
  /// Layout matches `Insn::StructConstruct` codegen: fields
  /// in declaration order, 8-byte slots, base pointer in the
  /// receiver register. Field count and types are statically
  /// known from `struct_metas`, so this is an unrolled walk
  /// — no length header, no loop. Each field dispatches
  /// through `emit_field_write` (same per-type branching the
  /// enum / tuple / array printers already use).
  fn emit_struct_write(&mut self, vid: ValueId, ty_id: TyId, fd: u16) {
    if !self.struct_metas.contains_key(&ty_id.0) {
      if let Some(src) = self.alloc_reg(vid)
        && src != X0
      {
        self.emitter.emit_mov_reg(X0, src);
      }

      self.emit_itoa_and_write(fd, Base::Decimal, IntSign::Signed);

      return;
    }

    let src = self.alloc_reg(vid).unwrap_or(X0);

    // Top-level entry: move the receiver into X19 so the
    // walk can use it as the base register. Recursive
    // entries (`emit_field_write` → struct field that is
    // itself a struct) call `emit_struct_walk_from_x19`
    // directly after pushing the outer caller's X19..X22.
    self.emitter.emit_mov_reg(Register::new(19), src);
    self.emit_struct_walk_from_x19(ty_id, fd);
  }

  /// Body of the struct pretty-printer factored to assume the
  /// struct's base pointer already lives in X19. Same role as
  /// `emit_array_walk_from_x19`: recursion entry point for
  /// `emit_field_write` after the outer X19..X22 are saved.
  fn emit_struct_walk_from_x19(&mut self, ty_id: TyId, fd: u16) {
    let Some(meta) = self.struct_metas.get(&ty_id.0) else {
      return;
    };

    let header_sym = meta.header_sym;
    let fields: Vec<(Symbol, TyId)> =
      meta.fields.iter().map(|f| (f.label_sym, f.ty_id)).collect();

    self.emit_synthetic_str_write(header_sym, fd);

    for (i, (label_sym, fty)) in fields.iter().enumerate() {
      self.emit_synthetic_str_write(*label_sym, fd);

      let off = i as u32 * STACK_SLOT_SIZE;

      self.emit_ldr_at(X0, Register::new(19), off);
      self.emit_field_write(*fty, fd, true);

      if i + 1 < fields.len() {
        self.emit_synthetic_str_write(ENUM_COMMA_SPACE_SYM, fd);
      }
    }

    self.emit_synthetic_str_write(STRUCT_CLOSE_BRACE_SYM, fd);
  }

  /// Pretty-print a `HashMap<K, V>` as `{k0: v0, ...}`.
  ///
  /// The receiver register holds the map's struct
  /// address (`{ ptr }` shape, see `emit_map_new`); we
  /// load `m.ptr` from offset 0, set the runtime ABI
  /// args (X0=map, X1=fd, X2=key_fmt, X3=val_fmt), and
  /// hand the formatting to `_zo_map_show`. Iteration
  /// order is the map's bucket order — implementation-
  /// defined, identical to Rust's `HashMap` Debug.
  ///
  /// Doing the iteration in Rust rather than ASM keeps
  /// the codegen footprint flat: bucket walk, per-slot
  /// occupied check, and per-side scalar formatting all
  /// live in one place where they can share buffer
  /// state and emit a single `write` syscall.
  fn emit_map_write(
    &mut self,
    vid: ValueId,
    key_fmt: u32,
    val_fmt: u32,
    fd: u16,
  ) {
    let recv = self.alloc_reg(vid).unwrap_or(X0);

    // X0 = m.ptr; X1 = fd; X2 = key_fmt; X3 = val_fmt.
    self.emitter.emit_ldr(X0, recv, 0);
    self.emitter.emit_mov_imm(X1, fd);
    self.emitter.emit_mov_imm(X2, key_fmt as u16);
    self.emitter.emit_mov_imm(X3, val_fmt as u16);
    self.emit_extern_call("_zo_map_show");
  }

  /// Pretty-print a `Vec<$T>` as `[e0, e1, ...]`. Same shape
  /// as `emit_map_write` — receiver register holds the
  /// `Vec { ptr }` struct address; we load `v.ptr` and hand
  /// off to `_zo_vec_show` with the element kind. The
  /// runtime walks the live elements, formats each with
  /// `MapFmt::format_bytes`, and emits a single `write`
  /// syscall.
  fn emit_vec_write(&mut self, vid: ValueId, elem_fmt: u32, fd: u16) {
    let recv = self.alloc_reg(vid).unwrap_or(X0);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emitter.emit_mov_imm(X1, fd);
    self.emitter.emit_mov_imm(X2, elem_fmt as u16);
    self.emit_extern_call("_zo_vec_show");
  }

  /// Pretty-print a `HashSet<$K>` as `{k0, k1, ...}`. Same
  /// shape as `emit_vec_write` but routed through
  /// `_zo_set_show`, which walks the underlying `ZoMap`
  /// (sets reuse the map allocator) and prints just the
  /// keys — no `: value` per entry.
  fn emit_set_write(&mut self, vid: ValueId, key_fmt: u32, fd: u16) {
    let recv = self.alloc_reg(vid).unwrap_or(X0);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emitter.emit_mov_imm(X1, fd);
    self.emitter.emit_mov_imm(X2, key_fmt as u16);
    self.emit_extern_call("_zo_set_show");
  }

  /// Emit a newline write to the given fd.
  fn emit_newline(&mut self, fd: u16) {
    self.emitter.emit_mov_imm(X1, ASCII_NEWLINE);
    self.emitter.emit_sub_imm(X2, SP, NEWLINE_BUFFER_OFFSET);
    self.emitter.emit_strb(X1, X2, 0);
    self.emitter.emit_mov_reg(X1, X2);
    self.emitter.emit_mov_imm(X2, 1);
    self.emitter.emit_mov_imm(X16, SYS_WRITE);
    self.emitter.emit_mov_imm(X0, fd);
    self.emitter.emit_svc(0);
  }

  /// Write a single char (in X0) to fd.
  /// Stores the byte to a stack scratch slot, then writes 1
  /// byte via SYS_WRITE. Same technique as emit_newline.
  fn emit_char_and_write(&mut self, fd: u16) {
    // Inline UTF-8 encoder for `show(c: char)` — codepoint
    // in X0, branches on magnitude to emit 1/2/3/4 bytes.
    // Without this every non-ASCII char would silently
    // truncate to its low byte.
    self.emitter.emit_mov_reg(X9, X0); // X9 = codepoint
    self.emitter.emit_sub_imm(X1, SP, NEWLINE_BUFFER_OFFSET);

    self.emitter.emit_cmp_imm(X9, 0x80);
    let to_one = self.emitter.forward_blt();

    self.emit_mov_imm_64(X16, 0x800);
    self.emitter.emit_cmp(X9, X16);
    let to_two = self.emitter.forward_blt();

    self.emit_mov_imm_64(X16, 0x10000);
    self.emitter.emit_cmp(X9, X16);
    let to_three = self.emitter.forward_blt();

    // Fall-through: 4-byte encoding.
    self.emit_utf8_byte(X9, 18, 0xF0, X1, 0);
    self.emit_utf8_byte(X9, 12, 0x80, X1, 1);
    self.emit_utf8_byte(X9, 6, 0x80, X1, 2);
    self.emit_utf8_byte(X9, 0, 0x80, X1, 3);
    self.emitter.emit_mov_imm(X2, 4);
    let to_write_4 = self.emitter.forward_b();

    self.emitter.bind_here(to_three);
    self.emit_utf8_byte(X9, 12, 0xE0, X1, 0);
    self.emit_utf8_byte(X9, 6, 0x80, X1, 1);
    self.emit_utf8_byte(X9, 0, 0x80, X1, 2);
    self.emitter.emit_mov_imm(X2, 3);
    let to_write_3 = self.emitter.forward_b();

    self.emitter.bind_here(to_two);
    self.emit_utf8_byte(X9, 6, 0xC0, X1, 0);
    self.emit_utf8_byte(X9, 0, 0x80, X1, 1);
    self.emitter.emit_mov_imm(X2, 2);
    let to_write_2 = self.emitter.forward_b();

    // 1-byte (ASCII) — store low byte verbatim.
    self.emitter.bind_here(to_one);
    self.emitter.emit_strb(X9, X1, 0);
    self.emitter.emit_mov_imm(X2, 1);

    self.emitter.bind_here(to_write_4);
    self.emitter.bind_here(to_write_3);
    self.emitter.bind_here(to_write_2);
    self.emitter.emit_mov_imm(X16, SYS_WRITE);
    self.emitter.emit_mov_imm(X0, fd);
    self.emitter.emit_svc(0);
  }

  /// Emit one UTF-8 byte at `[buf_reg + buf_off]`.
  /// Continuation bytes (`tag == 0x80`) keep only the low 6
  /// bits of the shifted codepoint; leading bytes use `tag`
  /// directly. Clobbers X16/X17.
  fn emit_utf8_byte(
    &mut self,
    cp_reg: Register,
    shift: u8,
    tag: u16,
    buf_reg: Register,
    buf_off: i16,
  ) {
    if shift > 0 {
      self.emitter.emit_lsr(X16, cp_reg, shift);
    } else {
      self.emitter.emit_mov_reg(X16, cp_reg);
    }

    if tag == 0x80 {
      self.emitter.emit_mov_imm(X17, 0x3F);
      self.emitter.emit_and(X16, X16, X17);
    }

    self.emitter.emit_mov_imm(X17, tag);
    self.emitter.emit_orr(X16, X16, X17);
    self.emitter.emit_strb(X16, buf_reg, buf_off);
  }

  /// Write a zo `str` whose pointer lives in `ptr_reg` to
  /// file descriptor `fd`.
  ///
  /// @note — a zo `str` is a pointer to `[len: u64][bytes]
  /// [null]`. The pointer moves to X16 first so reusing X1 /
  /// X2 for the `write` syscall args cannot clobber it.
  fn emit_zo_str_write(&mut self, ptr_reg: Register, fd: u16) {
    if ptr_reg != X16 {
      self.emitter.emit_mov_reg(X16, ptr_reg);
    }

    // LDR X2, [X16, #0] — length header at offset 0.
    self.emitter.emit_ldr(X2, X16, 0);
    // ADD X1, X16, #8 — payload starts at offset 8.
    self.emitter.emit_add_imm(X1, X16, 8);
    self.emitter.emit_mov_imm(X16, SYS_WRITE);
    self.emitter.emit_mov_imm(X0, fd);
    self.emitter.emit_svc(0);
  }

  /// Emit bool-to-string write: prints "true" or "false".
  /// X0 holds the bool value (0 or 1).
  fn emit_bool_and_write(&mut self, fd: u16) {
    let sym_true = Symbol(0xFFFD);
    let sym_false = Symbol(0xFFFC);

    // Register "true" and "false" string data once.
    if !self.string_data_seen.contains(&sym_true) {
      let mut buf = Buffer::new();
      let len = 4u64; // "true".len()

      buf.bytes(&len.to_le_bytes());
      buf.bytes(b"true");
      buf.bytes(b"\0");

      self.string_data.push((sym_true, buf.finish()));
      self.string_data_seen.insert(sym_true);
    }

    if !self.string_data_seen.contains(&sym_false) {
      let mut buf = Buffer::new();
      let len = 5u64; // "false".len()

      buf.bytes(&len.to_le_bytes());
      buf.bytes(b"false");
      buf.bytes(b"\0");

      self.string_data.push((sym_false, buf.finish()));
      self.string_data_seen.insert(sym_false);
    }

    // CBZ X0, false_path — if 0, print "false".
    let cbz_pos = self.emitter.current_offset();

    self.emitter.emit_cbz(X0, 0);

    // True path: ADR X16 -> "true" string.
    let true_fixup = self.emitter.current_offset();

    self.string_fixups.push((true_fixup, sym_true));
    self.emitter.emit_address_placeholder(X16);
    // B past the false path's address load.
    self.emitter.emit_b(4 + ADDRESS_PLACEHOLDER_SIZE as i32);

    // False path.
    let false_start = self.emitter.current_offset();
    let cbz_offset = (false_start as i32 - cbz_pos as i32) >> 2;

    self.emitter.patch_cbz_at(cbz_pos as usize, cbz_offset);

    let false_fixup = self.emitter.current_offset();

    self.string_fixups.push((false_fixup, sym_false));
    self.emitter.emit_address_placeholder(X16);

    // Merge: unpack string struct and write.
    self.emitter.emit_ldr(X2, X16, 0);
    self.emitter.emit_add_imm(X1, X16, 8);
    self.emitter.emit_mov_imm(X16, SYS_WRITE);
    self.emitter.emit_mov_imm(X0, fd);
    self.emitter.emit_svc(0);
  }

  fn emit_itoa_and_write(&mut self, fd: u16, base: Base, sign: IntSign) {
    self.emitter.emit_sub_imm(SP, SP, ITOA_BUFFER_SIZE);

    // X1 = end of buffer (write pointer, works backward).
    self.emitter.emit_add_imm(X1, SP, ITOA_BUFFER_END);
    // X2 = 0 (length counter).
    self.emitter.emit_mov_imm(X2, 0);

    // Handle negative signed integers: if MSB set,
    // negate X0 and set X17 = 1 (neg flag) for later. A `u64`
    // with its top bit set is a large value, not a negative one.
    self.emitter.emit_mov_imm(X17, 0);

    if sign == IntSign::Signed {
      // CMP X0, #0 — sets flags.
      self.emitter.emit_cmp_imm(X0, 0);
      // B.GE +12 — skip the 3-insn neg block (3*4=12 bytes).
      self.emitter.emit_bge(12);
      // Negate: X0 = 0 - X0.
      self.emitter.emit_sub(X0, XZR, X0);
      // Mark as negative.
      self.emitter.emit_mov_imm(X17, 1);
    }

    // X3 = radix (divisor): 2 / 8 / 10 / 16. For `Decimal`
    // this is 10 — byte-identical to the prior fixed value.
    let x3 = Register::new(3);

    self.emitter.emit_mov_imm(x3, base.radix() as u16);

    let loop_start = self.emitter.current_offset();

    // X4 = X0 / 10.
    let x4 = Register::new(4);
    let x5 = Register::new(5);

    self.emitter.emit_udiv(x4, X0, x3);
    // X5 = X0 - X4 * radix (remainder = digit).
    self.emitter.emit_msub(x5, x4, x3, X0);
    // Digit → ASCII. For radix ≤ 10 the digit is always 0-9,
    // so `+ '0'` (0x30) is exact — emitted byte-for-byte as
    // before. Only hex digits reach 10-15 and must map to
    // `a-f`: `d < 10 ? d + 0x30 : d + 0x57` (97 - 10 = 87 =
    // 0x57). Branchless via CSEL on the unsigned comparison so
    // the loop's `cbnz` offset is the only control flow.
    if base == Base::Hexadecimal {
      let x6 = Register::new(6);
      // X6 = digit + '0' (low candidate, digits 0-9).
      self.emitter.emit_add_imm(x6, x5, ASCII_ZERO);
      // X16 = digit + 0x57 (high candidate, digits a-f).
      self.emitter.emit_add_imm(X16, x5, HEX_ALPHA_BIAS);
      // CMP X5, #10 — sets flags for the unsigned select.
      self.emitter.emit_cmp_imm(x5, HEX_DIGIT_SPLIT);
      // X5 = (digit < 10) ? X6 : X16. COND_CC = unsigned <.
      self.emitter.emit_csel(x5, x6, X16, COND_CC);
    } else {
      // X5 += '0'.
      self.emitter.emit_add_imm(x5, x5, ASCII_ZERO);
    }
    // Store byte at [X1], X1 -= 1.
    self.emitter.emit_strb_post_dec(x5, X1);
    // X2 += 1 (length).
    self.emitter.emit_add_imm(X2, X2, 1);
    // X0 = quotient.
    self.emitter.emit_mov_reg(X0, x4);
    // If X0 != 0, loop.
    let cbnz_offset = loop_start as i32 - self.emitter.current_offset() as i32;

    self.emitter.emit_cbnz(X0, cbnz_offset);

    // X1 points one past the first digit — adjust.
    self.emitter.emit_add_imm(X1, X1, 1);

    // If negative (X17 == 1), prepend '-' before first digit.
    self.emitter.emit_cmp_imm(X17, 0);
    // B.EQ +20 — skip the 4-insn sign block (4*4+4=20).
    self.emitter.emit_beq(20);
    let x5 = Register::new(5);
    self.emitter.emit_mov_imm(x5, b'-' as u16);
    self.emitter.emit_sub_imm(X1, X1, 1);
    // Store '-' at X1 (the position before the first digit).
    self.emitter.emit_strb(x5, X1, 0);
    self.emitter.emit_add_imm(X2, X2, 1);

    // Write syscall: write(fd, X1, X2).
    self.emitter.emit_mov_imm(X16, SYS_WRITE);
    self.emitter.emit_mov_imm(X0, fd);
    self.emitter.emit_svc(0);

    // Restore stack.
    self.emitter.emit_add_imm(SP, SP, ITOA_BUFFER_SIZE);
  }

  /// Runtime string concatenation: `a ++ b`.
  ///
  /// Both operands are pointers to `[len:u64][bytes][null]`.
  /// Result is a fresh heap-allocated zo str owned by the
  /// runtime (see `_zo_str_concat` in `zo-runtime/src/str`).
  ///
  /// @note — the previous inline body permanently lowered
  /// SP by a runtime-computed amount and relied on the
  /// epilogue's fixed-constant `ADD SP, SP, frame` to
  /// clean it up. SP stayed unbalanced, so the epilogue's
  /// `LDP X29, X30, [SP]` read garbage and `RET` jumped
  /// to a junk address — observed as a hang on any
  /// `literal ++ runtime_str` after an FFI call. Routing
  /// through the runtime keeps SP stable and matches the
  /// `_zo_str_slice` allocation model.
  fn emit_str_concat(&mut self, dst: Register, lhs: Register, rhs: Register) {
    self.emit_safe_int_arg_moves(&[(X0, lhs), (X1, rhs)]);
    self.emit_extern_call("_zo_str_concat");

    if dst != X0 {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// Clobber-safe int arg marshaling. Given (dst, src)
  /// pairs, emits a sequence of `mov` that always lands
  /// the right value in each `dst`, even if a later
  /// `dst` is some other move's `src`. Two scratch slots
  /// (X16, X17) cover up to a full 2-cycle (`X0←X1,
  /// X1←X0`). AAPCS declares both caller-saved, and no
  /// live value occupies them at a call-site boundary.
  fn emit_safe_int_arg_moves(&mut self, moves: &[(Register, Register)]) {
    let scratches = [X16, X17];
    let mut saved: Vec<(Register, Register)> = Vec::new();

    for j in 0..moves.len() {
      let (_, src) = moves[j];

      let is_clobbered = moves
        .iter()
        .enumerate()
        .any(|(k, (dst, _))| k != j && *dst == src);

      if is_clobbered
        && !saved.iter().any(|(orig, _)| *orig == src)
        && saved.len() < scratches.len()
      {
        let scratch = scratches[saved.len()];

        self.emitter.emit_mov_reg(scratch, src);
        saved.push((src, scratch));
      }
    }

    for &(dst, src) in moves {
      let actual_src = saved
        .iter()
        .find(|(orig, _)| *orig == src)
        .map(|(_, scratch)| *scratch)
        .unwrap_or(src);

      if dst != actual_src {
        self.emitter.emit_mov_reg(dst, actual_src);
      }
    }
  }

  // ================================================================
  // AAPCS marshaling primitives shared by `emit_ffi_call`
  // (the generic FFI path). FP register moves use the same
  // clobber-safe pattern as `emit_safe_int_arg_moves` —
  // stash through D16 when a destination would overwrite a
  // still-needed source.
  // ================================================================

  /// Clobber-safe FP register marshaling — mirrors
  /// `emit_safe_int_arg_moves`. Stashes through D16 when a
  /// later destination would overwrite a still-needed
  /// source. AAPCS uses D0-D7 for FP args (caller-saved);
  /// D16-D31 are also caller-saved, so D16 is a free
  /// scratch slot during call-site marshaling.
  fn emit_safe_fp_arg_moves(&mut self, moves: &[(FpRegister, FpRegister)]) {
    let mut saved_reg: Option<FpRegister> = None;

    for j in 0..moves.len() {
      let (_, src) = moves[j];

      let is_clobbered = moves
        .iter()
        .enumerate()
        .any(|(k, (dst, _))| k != j && *dst == src);

      if is_clobbered && saved_reg.is_none() {
        self.emitter.emit_fmov_fp(D16, src);
        saved_reg = Some(src);
      }
    }

    for &(dst, src) in moves {
      let actual_src = if Some(src) == saved_reg { D16 } else { src };

      if dst != actual_src {
        self.emitter.emit_fmov_fp(dst, actual_src);
      }
    }
  }

  // ================================================================
  // Generic AAPCS-driven FFI call.
  //
  // Consumes an `AbiCall` produced by `abi::classify` and
  // emits the entire marshaling sequence. Drives codegen
  // from the `pub ffi` declaration's type signature
  // instead of a per-symbol handler.
  //
  // Ordering rationale:
  //   1. Stack reservation (if any indirect args / return
  //      slot).
  //   2. HFA / Composite loads first — these READ from
  //      struct-base GP regs but WRITE to FP regs and
  //      composite-arg GP regs. Doing them first means a
  //      later step that overwrites the struct-base reg
  //      can't trip on a still-pending load.
  //   3. Clobber-safe GP moves for plain `Gp` args —
  //      `emit_safe_int_arg_moves` handles cross-class
  //      cycles via the X16 scratch.
  //   4. FCVT-narrow per `Fp { narrow: true }` arg. Each
  //      narrow is in-place (S writes the low half of V),
  //      so this never clobbers a sibling FP arg.
  //   5. `BL c_sym`.
  //   6. Return-value placement.
  //   7. Stack restore.
  // ================================================================

  /// Emit a C call described by `abi`. `args` aligns
  /// 1:1 with `abi.args`; `idx` is the SIR instruction
  /// index, used to look up the destination register
  /// via `reg_for_insn` / `fp_reg_for_insn`.
  fn emit_ffi_call(
    &mut self,
    c_sym: &str,
    abi: &crate::abi::AbiCall,
    args: &[ValueId],
    idx: usize,
    all_insns: &[Insn],
  ) {
    use crate::abi::{AbiArg, AbiRet, GpExtend};

    if abi.stack_bytes > 0 {
      self.emitter.emit_sub_imm(SP, SP, abi.stack_bytes as u16);
    }

    let mut gp_moves: Vec<(Register, Register)> = Vec::new();
    let mut fp_moves: Vec<(FpRegister, FpRegister)> = Vec::new();
    // Composite-arg loads have to run AFTER `gp_moves`
    // (`v_base` is queued there for safe relocation to the
    // arg's first dst-reg). Each tuple records the dst
    // registers and the field count so the post-move pass
    // emits the right `ldr` sequence in reverse field order.
    let mut composite_loads: Vec<Vec<Register>> = Vec::new();
    // Scalar FP args whose source value isn't in an FP
    // register: materialized from memory AFTER the
    // register-resident FP moves (Step 3b) so a still-live
    // FP-move source can't be clobbered by a materialize
    // that writes the same physical register first.
    let mut fp_materializes: Vec<(FpRegister, ValueId)> = Vec::new();
    // Arguments the allocator left in a spill slot, as
    // (destination, frame offset). Loaded after the register
    // moves of their file, when no destination is still needed
    // as a source. SP is already lowered by `abi.stack_bytes`,
    // so each offset carries that bias.
    let mut gp_slot_loads: Vec<(Register, u32)> = Vec::new();
    let mut fp_slot_loads: Vec<(FpRegister, u32)> = Vec::new();

    for (i, abi_arg) in abi.args.iter().enumerate() {
      let arg_value = args[i];
      let slot = self
        .stack_slot_of(arg_value)
        .map(|offset| offset + abi.stack_bytes);

      match abi_arg {
        AbiArg::Gp(dst_reg) => match slot {
          Some(offset) => gp_slot_loads.push((*dst_reg, offset)),
          None => {
            let src = self.alloc_reg(arg_value).unwrap_or(*dst_reg);

            gp_moves.push((*dst_reg, src));
          }
        },

        AbiArg::Fp { reg: dst_reg, .. } => {
          // When the value is already in an FP register, queue
          // a clobber-safe move. Otherwise defer a load from
          // its stable home (constant pool, struct base, spill
          // / param slot) to run AFTER the register-resident
          // moves — the old no-op `(dst, dst)` fallback left
          // the arg register holding garbage.
          if let Some(src) = self.alloc_fp_reg(arg_value) {
            fp_moves.push((*dst_reg, src));
          } else if let Some(offset) = slot {
            fp_slot_loads.push((*dst_reg, offset));
          } else {
            fp_materializes.push((*dst_reg, arg_value));
          }
        }

        AbiArg::Hfa { regs, .. } => {
          // zo stores struct fields at successive
          // 8-byte slots. The argument's source register
          // holds the struct's base address.
          let v_base = match slot {
            Some(offset) => {
              self.emit_ldr_sp(X16, offset);

              X16
            }
            None => self.alloc_reg(arg_value).unwrap_or(X0),
          };
          let narrow = matches!(
            abi_arg,
            AbiArg::Hfa {
              width: zo_ty::FloatWidth::F32,
              ..
            }
          );
          for (j, reg) in regs.iter().enumerate() {
            self.emitter.emit_ldr_fp(
              *reg,
              v_base,
              (j as u32 * STACK_SLOT_SIZE) as u16,
            );
            if narrow {
              self.emitter.emit_fcvt_d_to_s(*reg, *reg);
            }
          }
        }

        AbiArg::Composite { regs, .. } => {
          // Route the struct base through the safe-move
          // pass: queue `v_base → regs[0]` so any cross-arg
          // register conflict (regalloc put one arg's
          // v_base in another arg's dst-reg) gets resolved
          // by `emit_safe_int_arg_moves`. The actual field
          // loads then run AFTER the moves with `regs[0]`
          // as the base; emitting them in reverse field
          // order so the final `ldr regs[0], [regs[0], 0]`
          // safely overwrites the base after every other
          // field has been read.
          match slot {
            Some(offset) => gp_slot_loads.push((regs[0], offset)),
            None => {
              let v_base = self.alloc_reg(arg_value).unwrap_or(regs[0]);

              gp_moves.push((regs[0], v_base));
            }
          }

          composite_loads.push(regs.clone());
        }

        AbiArg::Indirect { .. } => {
          // > 16B composite — caller memcpys onto the
          // reserved stack slot and passes a pointer to
          // it. Not exercised by any current FFI; will
          // implement when a `pub ffi` introduces a
          // `Camera3D`-by-value parameter.
          todo!(
            "AAPCS Indirect arg marshaling — \
             needed when an FFI declares a > 16B \
             struct param (e.g. raylib Camera3D)"
          );
        }

        AbiArg::Stack { .. } => {
          // > 8 same-class args — overflows to stack.
          // No current FFI hits this.
          todo!(
            "AAPCS Stack arg marshaling — \
             needed when an FFI has > 8 GP or > 8 FP args"
          );
        }
      }
    }

    // Step 3: clobber-safe GP moves all at once.
    if !gp_moves.is_empty() {
      self.emit_safe_int_arg_moves(&gp_moves);
    }

    for (dst, offset) in gp_slot_loads {
      self.emit_ldr_sp(dst, offset);
    }

    // Step 3a: composite-arg field loads. `regs[0]` now
    // holds `v_base` (placed there by the safe-move pass).
    // Load fields in reverse order so the final write to
    // `regs[0]` happens last, after every other field has
    // been read.
    for regs in &composite_loads {
      for j in (0..regs.len()).rev() {
        self.emitter.emit_ldr(regs[j], regs[0], (j as i16) * 8);
      }
    }

    // Step 3b: clobber-safe FP moves all at once.
    if !fp_moves.is_empty() {
      self.emit_safe_fp_arg_moves(&fp_moves);
    }

    for (dst, offset) in fp_slot_loads {
      self.emit_ldr_fp_sp(dst, offset);
    }

    // Step 3c: memory-sourced FP args. Runs after the
    // register moves so a still-live FP-move source can't be
    // overwritten by a load into the same physical register.
    for (dst_fp, value) in std::mem::take(&mut fp_materializes) {
      self.materialize_fp_value_into(dst_fp, value, all_insns);
    }

    // Step 4: per-arg post-marshaling narrow.
    for abi_arg in abi.args.iter() {
      if let AbiArg::Fp { reg, narrow: true } = abi_arg {
        self.emitter.emit_fcvt_d_to_s(*reg, *reg);
      }
    }

    // Step 5 + 6: call + return. Composite returns share
    // their result with the caller-save GP set (X0/X1), so
    // the lift must run BETWEEN `BL` and the GP reload — a
    // monolithic `emit_extern_call` would clobber X1 before
    // we could read it.
    let composite_ret = matches!(abi.ret, AbiRet::Composite { .. });

    if composite_ret {
      self.emit_caller_save_spill();
      self.emit_extern_bl(c_sym);
    } else {
      self.emit_extern_call(c_sym);
    }

    match &abi.ret {
      AbiRet::Void => {}

      AbiRet::Gp { reg, extend } => {
        match extend {
          Some(GpExtend {
            bits,
            is_signed: true,
          }) => self.emitter.emit_sign_extend(*reg, *reg, *bits),
          Some(GpExtend {
            bits,
            is_signed: false,
          }) => self.emitter.emit_zero_extend(*reg, *reg, *bits),
          None => {}
        }

        if let Some(dst) = self.reg_for_insn(idx)
          && dst != *reg
        {
          self.emitter.emit_mov_reg(dst, *reg);
        }
      }

      AbiRet::Fp { reg, widen } => {
        if *widen {
          self.emitter.emit_fcvt_s_to_d(*reg, *reg);
        }
        if let Some(dst) = self.fp_reg_for_insn(idx)
          && dst != *reg
        {
          self.emitter.emit_fmov_fp(dst, *reg);
        }
      }

      AbiRet::Hfa { regs, width } => {
        // raylib returns an HFA in the same regs the call
        // sites uses to PASS one. Widen back to zo's f64
        // (in place) and stash into a fresh struct slot.
        let widen = matches!(width, zo_ty::FloatWidth::F32);
        let base = self.struct_base + self.next_struct_slot;

        for (i, reg) in regs.iter().enumerate() {
          if widen {
            self.emitter.emit_fcvt_s_to_d(*reg, *reg);
          }
          self.emit_str_fp_sp(*reg, base + i as u32 * STACK_SLOT_SIZE);
        }
        self.next_struct_slot += regs.len() as u32 * STACK_SLOT_SIZE;

        if let Some(dst) = self.reg_for_insn(idx) {
          self.emit_add_sp_offset(dst, base);
        }
      }

      AbiRet::Composite { regs, .. } => {
        // Inverse of `AbiArg::Composite` marshal: each
        // successive GP return register holds an 8-byte
        // field; stash into a fresh struct slot before the
        // caller-save reload clobbers them.
        let base = self.struct_base + self.next_struct_slot;

        for (i, reg) in regs.iter().enumerate() {
          self.emit_str_sp(*reg, base + i as u32 * STACK_SLOT_SIZE);
        }
        self.next_struct_slot += regs.len() as u32 * STACK_SLOT_SIZE;

        self.emit_caller_save_reload();

        if let Some(dst) = self.reg_for_insn(idx) {
          self.emit_add_sp_offset(dst, base);
        }
      }

      AbiRet::Indirect { .. } => {
        // > 16B return — X8 was set before the call.
        // The slot is already at `slot_offset` on the
        // current stack frame. Not exercised today.
        todo!(
          "AAPCS Indirect return — \
           needed when an FFI returns a > 16B struct"
        );
      }
    }

    // Step 7: restore stack.
    if abi.stack_bytes > 0 {
      self.emitter.emit_add_imm(SP, SP, abi.stack_bytes as u16);
    }
  }

  // ================================================================
  // IO builtins — ARM64 syscall implementations.
  // macOS convention: carry flag set = error, X0 = errno.
  // ================================================================

  /// `exists(path: str) -> bool` — access(path, F_OK).
  fn emit_io_exists(&mut self, args: &[ValueId], idx: usize) {
    let path = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);

    self.emitter.emit_add_imm(X0, path, 8);
    self.emitter.emit_mov_imm(X1, 0);
    self.emitter.emit_mov_imm(X16, SYS_ACCESS);
    self.emitter.emit_svc(0);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emitter.emit_cmp_imm(X0, 0);
      self.emitter.emit_cset(dst, COND_EQ);
    }
  }

  /// `read_file(path: str) -> Result<str, int>`
  /// open → read → close → construct Result on stack.
  fn emit_io_read_file(&mut self, args: &[ValueId], idx: usize) {
    let path = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    // The shared buffer must be reserved before the
    // Result frame so they never alias when this is the
    // first IO read in the function.
    let buf_off = self.allocate_io_shared_buf();
    let result_base = self.struct_base + self.next_struct_slot;

    // Per-call frame (relative to result_base):
    //   [+0]  Result tag
    //   [+8]  Result field (heap str ptr or errno)
    //   [+16] scratch (saved bytes_read)
    //
    // Read buffer at `buf_off` is shared across every
    // IO read in this function.
    let scratch_off = result_base + 2 * STACK_SLOT_SIZE;

    // --- open ---
    self.emitter.emit_add_imm(X0, path, 8);
    self.emitter.emit_mov_imm(X1, O_READ_ONLY);
    self.emitter.emit_mov_imm(X2, 0);
    self.emitter.emit_mov_imm(X16, SYS_OPEN);
    self.emitter.emit_svc(0);

    let open_err = self.emitter.forward_bcs();

    // --- read ---
    self.emitter.emit_mov_reg(X17, X0);
    self.emitter.emit_mov_reg(X0, X17);
    self.emit_add_sp_offset(X1, buf_off);
    self.emitter.emit_mov_imm(X2, READ_FILE_BUF_SIZE);
    self.emitter.emit_mov_imm(X16, SYS_READ);
    self.emitter.emit_svc(0);
    self.emit_str_sp(X0, scratch_off);

    // --- close ---
    self.emitter.emit_mov_reg(X0, X17);
    self.emitter.emit_mov_imm(X16, SYS_CLOSE);
    self.emitter.emit_svc(0);

    self.emit_ldr_sp(X2, scratch_off);

    self.finalize_io_result_str(idx, result_base, buf_off, open_err, false);
  }

  /// `args() -> []str` — call `_zo_args` which builds the
  /// array on the heap and returns its base pointer in X0.
  /// Codegen treats the return value like any other heap
  /// `[]str`; no on-stack scratch frame.
  fn emit_io_args(&mut self, idx: usize) {
    self.emit_extern_call("_zo_args");

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `remove_file(path: str) -> bool` via inline SYS_unlink.
  ///
  /// @note — `path + 8` skips the zo str header so the
  /// kernel sees the NUL-terminated payload directly.
  fn emit_io_remove(&mut self, args: &[ValueId], idx: usize) {
    let path = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);

    self.emitter.emit_add_imm(X0, path, 8);
    self.emitter.emit_mov_imm(X16, SYS_UNLINK);
    self.emitter.emit_svc(0);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emitter.emit_cmp_imm(X0, 0);
      self.emitter.emit_cset(dst, COND_EQ);
    }
  }

  /// `read_dir(path: str) -> []str` via `_zo_io_read_dir`.
  ///
  /// @note — `path + 8` skips the zo str header so the
  /// runtime receives the NUL-terminated payload directly.
  fn emit_io_read_dir(&mut self, args: &[ValueId], idx: usize) {
    let path = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);

    self.emitter.emit_add_imm(X0, path, 8);
    self.emit_extern_call("_zo_io_read_dir");

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `readln() -> Result<str, int>` and `read() -> Result<str,
  /// int>` lower through one runtime helper each
  /// (`_zo_io_readln` / `_zo_io_read`), which returns the byte
  /// count (`>= 0`) or `-errno` (`< 0`) in `X0`.
  fn emit_io_read_stdin(&mut self, idx: usize, helper_sym: &str) {
    let buf_off = self.allocate_io_shared_buf();
    let result_base = self.struct_base + self.next_struct_slot;
    let scratch_off = result_base + 2 * STACK_SLOT_SIZE;

    self.emit_add_sp_offset(X0, buf_off);
    self.emit_mov_imm_64(X1, READ_FILE_BUF_SIZE as u64);
    self.emit_extern_call(helper_sym);
    self.emit_str_sp(X0, scratch_off);

    self.emitter.emit_cmp_imm(X0, 0);

    let err_branch = self.emitter.forward_blt();

    self.emit_ldr_sp(X2, scratch_off);

    self.finalize_io_result_str(idx, result_base, buf_off, err_branch, true);
  }

  /// Reserve the shared 4096-byte IO read buffer if this
  /// function hasn't allocated one yet, returning its
  /// SP-relative offset. Subsequent calls return the
  /// memoized offset.
  ///
  /// The buffer is sized to cover the longest single
  /// `read()` syscall response; the str payload is
  /// heap-copied via `_zo_str_alloc` so the buffer can
  /// be safely reused by the next IO call.
  fn allocate_io_shared_buf(&mut self) -> u32 {
    if let Some(off) = self.io_shared_buf_offset {
      return off;
    }

    let off = self.struct_base + self.next_struct_slot;

    self.next_struct_slot += IO_SHARED_BUF_SLOTS * STACK_SLOT_SIZE;
    self.io_shared_buf_offset = Some(off);

    off
  }

  /// Build `Result<str, int>` on the stack from a length in
  /// `X2` (already loaded) and an errno path branched to from
  /// `err_branch_pos`. Shared by `emit_io_read_file` and
  /// `emit_io_read_stdin` — same layout, same Ok/Err merge,
  /// same `next_struct_slot` accounting.
  ///
  /// `negate_errno = true` rebuilds errno as `-X0` from the
  /// scratch slot (stdin helpers return `-errno` as a signed
  /// int); `false` uses `X0` directly (the syscall path).
  fn finalize_io_result_str(
    &mut self,
    idx: usize,
    result_base: u32,
    buf_off: u32,
    err_branch: PatchSite,
    negate_errno: bool,
  ) {
    // Ok path: heap-copy the buffer payload via
    // `_zo_str_alloc(buf, n)` so the next IO call can
    // overwrite the shared buffer without aliasing this
    // result's str.
    self.emit_add_sp_offset(X0, buf_off);
    self.emitter.emit_mov_reg(X1, X2);
    self.emit_extern_call("_zo_str_alloc");

    self.emit_str_sp(XZR, result_base);
    self.emit_str_sp(X0, result_base + STACK_SLOT_SIZE);

    let ok_done = self.emitter.forward_b();

    self.emitter.bind_here(err_branch);

    self.emitter.emit_mov_imm(X16, 1);
    self.emit_str_sp(X16, result_base);

    if negate_errno {
      let scratch_off = result_base + 2 * STACK_SLOT_SIZE;

      self.emit_ldr_sp(X0, scratch_off);
      self.emitter.emit_sub(X0, XZR, X0);
    }

    self.emit_str_sp(X0, result_base + STACK_SLOT_SIZE);

    self.emitter.bind_here(ok_done);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, result_base);
    }

    self.next_struct_slot += IO_RESULT_FRAME_SLOTS * STACK_SLOT_SIZE;
  }

  /// `write_file(path, content) -> Result<int, int>`
  fn emit_io_write_file(&mut self, args: &[ValueId], idx: usize) {
    self.emit_io_write_impl(args, idx, O_WRITE_ONLY_CREATE_TRUNCATE);
  }

  /// `append_file(path, content) -> Result<int, int>`
  fn emit_io_append_file(&mut self, args: &[ValueId], idx: usize) {
    self.emit_io_write_impl(args, idx, O_WRITE_ONLY_CREATE_APPEND);
  }

  /// Shared write implementation.
  fn emit_io_write_impl(
    &mut self,
    args: &[ValueId],
    idx: usize,
    open_flags: u16,
  ) {
    let path = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let content = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);
    let result_base = self.struct_base + self.next_struct_slot;

    // Save content pointer before open clobbers regs.
    self.emit_str_sp(content, result_base + 4 * STACK_SLOT_SIZE);

    // --- open ---
    self.emitter.emit_add_imm(X0, path, 8);
    self.emitter.emit_mov_imm(X1, open_flags);
    self.emitter.emit_mov_imm(X2, FILE_MODE_644);
    self.emitter.emit_mov_imm(X16, SYS_OPEN);
    self.emitter.emit_svc(0);

    let open_err_pos = self.emitter.current_offset();
    self.emitter.emit_bcs(0);

    // --- write ---
    self.emitter.emit_mov_reg(X17, X0);
    // Reload saved content pointer.
    self.emit_ldr_sp(X1, result_base + 4 * STACK_SLOT_SIZE);
    self.emitter.emit_ldr(X2, X1, 0);
    self.emitter.emit_add_imm(X1, X1, 8);
    self.emitter.emit_mov_reg(X0, X17);
    self.emitter.emit_mov_imm(X16, SYS_WRITE);
    self.emitter.emit_svc(0);
    self.emitter.emit_mov_reg(X2, X0);

    // --- close ---
    self.emitter.emit_mov_reg(X0, X17);
    self.emitter.emit_mov_imm(X16, SYS_CLOSE);
    self.emitter.emit_svc(0);

    // --- Ok path ---
    self.emit_str_sp(XZR, result_base);
    self.emit_str_sp(X2, result_base + STACK_SLOT_SIZE);
    let ok_done_pos = self.emitter.current_offset();
    self.emitter.emit_b(0);

    // --- Err path ---
    let err_label = self.emitter.current_offset();
    self.emitter.patch_bcond_at(
      open_err_pos as usize,
      err_label as i32 - open_err_pos as i32,
    );
    self.emitter.emit_mov_imm(X16, 1);
    self.emit_str_sp(X16, result_base);
    self.emit_str_sp(X0, result_base + STACK_SLOT_SIZE);

    // --- merge ---
    let done_label = self.emitter.current_offset();
    self
      .emitter
      .patch_b_at(ok_done_pos as usize, done_label as i32 - ok_done_pos as i32);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, result_base);
    }

    self.next_struct_slot += 5 * STACK_SLOT_SIZE;
  }

  fn emit_check_fail(&mut self) {
    // CBNZ X0, +ok_label → if true, skip fail.
    let ok_label = 0x80000000 | self.emitter.current_offset();

    self
      .branch_fixups
      .push((self.emitter.current_offset(), ok_label));

    self.emitter.emit_cbnz(X0, 0);

    // Fail path: panic via runtime. `catch_unwind` in
    // `task_shim` captures the panic so a failed check
    // inside a green task doesn't kill the process.
    self.emit_extern_call("_zo_check_fail");

    // Ok label: continue execution.
    self.labels.insert(ok_label, self.emitter.current_offset());
  }

  /// `HashMap<K, V>::new()` — emit `BL _zo_map_new`
  /// and stash the returned `ZoMap*` in a freshly
  /// allocated struct slot. The dst register holds the
  /// struct address (`{ ptr }` shape: a single 8-byte
  /// field at offset 0).
  ///
  /// K / V types are inferred from the call's binding
  /// site: `imu m: HashMap<int, int> = HashMap::new();`
  /// — the executor's mono pass propagates the
  /// annotated args through `value_types[dst]` for
  /// later method calls. This handler hardcodes
  /// 4-byte / 4-byte for MVP; mixed-size tables (str
  /// keys, larger values) ride on per-call K/V type
  /// derivation that lives at insert/get time. Future
  /// work threads K/V into the new() handler too.
  fn emit_map_new(&mut self, args: &[ValueId], idx: usize) {
    // Allocate the struct (one ptr field).
    let struct_base = self.struct_base + self.next_struct_slot;

    self.next_struct_slot += STACK_SLOT_SIZE;

    // The executor prepends three `ConstInt`s carrying
    // `(key_kind, key_sz, val_sz)` derived from the
    // binding's `HashMap<K, V>` annotation. Move them into
    // X0/X1/X2; default to the legacy MVP triple
    // `(0, 4, 4)` for any program that compiles without
    // those args.
    let kk = args.first().and_then(|v| self.alloc_reg(*v));
    let ks = args.get(1).and_then(|v| self.alloc_reg(*v));
    let vs = args.get(2).and_then(|v| self.alloc_reg(*v));

    if let Some(r) = kk {
      if r != X0 {
        self.emitter.emit_mov_reg(X0, r);
      }
    } else {
      self.emitter.emit_mov_imm(X0, 0);
    }

    if let Some(r) = ks {
      if r != X1 {
        self.emitter.emit_mov_reg(X1, r);
      }
    } else {
      self.emitter.emit_mov_imm(X1, 4);
    }

    if let Some(r) = vs {
      if r != X2 {
        self.emitter.emit_mov_reg(X2, r);
      }
    } else {
      self.emitter.emit_mov_imm(X2, 4);
    }

    self.emitter.emit_mov_imm(X3, 16);
    self.emit_extern_call("_zo_map_new");

    // Store the returned pointer into the struct's ptr
    // slot, hand the struct's address back as dst.
    self.emit_str_sp(X0, struct_base);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, struct_base);
    }
  }

  /// `m.insert(k, v)` — spill k and v to scratch, load
  /// `m.ptr` (offset 0 of the struct), call
  /// `_zo_map_insert`. K / V sizes derive from the
  /// arg types at this call site.
  fn emit_map_insert(&mut self, args: &[ValueId], _idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let k = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);
    let v = args.get(2).and_then(|v| self.alloc_reg(*v)).unwrap_or(X2);

    let scratch_base = self.struct_base + self.next_struct_slot;
    let k_off = scratch_base;
    let v_off = scratch_base + STACK_SLOT_SIZE;

    self.next_struct_slot += 2 * STACK_SLOT_SIZE;

    // Spill k and v to their scratch slots.
    self.emit_str_sp(k, k_off);
    self.emit_str_sp(v, v_off);

    // X0 = m.ptr, X1 = &k, X2 = &v.
    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emit_add_sp_offset(X2, v_off);
    self.emit_extern_call("_zo_map_insert");
  }

  /// `m.get(k)` — spill k, allocate a value-output
  /// scratch, call `_zo_map_get`, then construct the
  /// `Option<V>` Result-style aggregate the executor
  /// expects on the stack. For MVP the aggregate is a
  /// 2-slot `{ tag, val }` block — `tag = 0` (Some) on
  /// hit, `tag = 1` (None) on miss.
  fn emit_map_get(&mut self, args: &[ValueId], idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let k = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let scratch_base = self.struct_base + self.next_struct_slot;
    let k_off = scratch_base;
    let v_out_off = scratch_base + STACK_SLOT_SIZE;
    let opt_base = scratch_base + 2 * STACK_SLOT_SIZE;

    self.next_struct_slot += 4 * STACK_SLOT_SIZE;

    self.emit_str_sp(k, k_off);
    // Pre-zero v_out (the runtime only writes on hit).
    self.emit_str_sp(XZR, v_out_off);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emit_add_sp_offset(X2, v_out_off);
    self.emit_extern_call("_zo_map_get");

    // X0 = bool found. Construct Option<V> at opt_base:
    //   tag = found ? 0 : 1
    //   val = *v_out
    self.emitter.emit_mov_imm(X16, 1);
    self.emitter.emit_eor(X16, X16, X0); // X16 = !found
    self.emit_str_sp(X16, opt_base);

    self.emit_ldr_sp(X16, v_out_off);
    self.emit_str_sp(X16, opt_base + STACK_SLOT_SIZE);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, opt_base);
    }
  }

  /// `m.contains_key(k)` — spill k, call `_zo_map_
  /// contains`. Returns bool in dst.
  fn emit_map_contains(&mut self, args: &[ValueId], idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let k = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let scratch_base = self.struct_base + self.next_struct_slot;
    let k_off = scratch_base;

    self.next_struct_slot += STACK_SLOT_SIZE;

    self.emit_str_sp(k, k_off);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emit_extern_call("_zo_map_contains");

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X0
    {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `m.remove(k)` — same shape as `m.get(k)` plus a
  /// runtime-side tombstone. Returns `Option<V>`.
  fn emit_map_remove(&mut self, args: &[ValueId], idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let k = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let scratch_base = self.struct_base + self.next_struct_slot;
    let k_off = scratch_base;
    let v_out_off = scratch_base + STACK_SLOT_SIZE;
    let opt_base = scratch_base + 2 * STACK_SLOT_SIZE;

    self.next_struct_slot += 4 * STACK_SLOT_SIZE;

    self.emit_str_sp(k, k_off);
    self.emit_str_sp(XZR, v_out_off);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emit_add_sp_offset(X2, v_out_off);
    self.emit_extern_call("_zo_map_remove");

    self.emitter.emit_mov_imm(X16, 1);
    self.emitter.emit_eor(X16, X16, X0);
    self.emit_str_sp(X16, opt_base);

    self.emit_ldr_sp(X16, v_out_off);
    self.emit_str_sp(X16, opt_base + STACK_SLOT_SIZE);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, opt_base);
    }
  }

  /// `zo_map_len_raw(ptr)` — pass-through to
  /// `_zo_map_len`. Caller already loaded the
  /// `*mut ZoMap` into the arg register; we just
  /// route it to X0 and emit the BL.
  fn emit_map_len_raw(&mut self, args: &[ValueId], idx: usize) {
    if let Some(src) = args.first().and_then(|v| self.alloc_reg(*v))
      && src != X0
    {
      self.emitter.emit_mov_reg(X0, src);
    }

    self.emit_extern_call("_zo_map_len");

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X0
    {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `zo_str_replace(src, needle, with) -> str` — direct
  /// pass-through to the runtime helper. Three pointer args
  /// in X0..X2; result pointer in X0.
  fn emit_str_replace_raw(&mut self, args: &[ValueId], idx: usize) {
    let arg_regs = [X0, X1, X2];

    for (i, dst) in arg_regs.iter().enumerate() {
      if let Some(src) = args.get(i).and_then(|v| self.alloc_reg(*v))
        && src != *dst
      {
        self.emitter.emit_mov_reg(*dst, src);
      }
    }

    self.emit_extern_call("_zo_str_replace");

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X0
    {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `zo_map_free_raw(ptr)` — pass-through to
  /// `_zo_map_free`. No return value.
  fn emit_map_free_raw(&mut self, args: &[ValueId], _idx: usize) {
    if let Some(src) = args.first().and_then(|v| self.alloc_reg(*v))
      && src != X0
    {
      self.emitter.emit_mov_reg(X0, src);
    }

    self.emit_extern_call("_zo_map_free");
  }

  /// `Vec::new()` — allocate the runtime ZoVec, store its
  /// pointer into the surface struct's only field.
  ///
  /// Element kind is reserved for future use (the
  /// runtime treats slots as opaque bytes today); element
  /// size hardcoded to 8 covers `int`, `str` (pointer),
  /// `char` (zero-extended), `bool` (zero-extended). A
  /// follow-up phase derives both per-call from `$T`.
  fn emit_vec_new(&mut self, args: &[ValueId], idx: usize) {
    let struct_base = self.struct_base + self.next_struct_slot;

    self.next_struct_slot += STACK_SLOT_SIZE;

    // Executor-injected `(elem_kind, elem_sz, _val_sz)`
    // triple. Vec ignores `val_sz` (it's always passed as
    // `0`) but accepts the third arg for ABI symmetry with
    // HashMap/HashSet's prepend.
    let ek = args.first().and_then(|v| self.alloc_reg(*v));
    let es = args.get(1).and_then(|v| self.alloc_reg(*v));

    if let Some(r) = ek {
      if r != X0 {
        self.emitter.emit_mov_reg(X0, r);
      }
    } else {
      self.emitter.emit_mov_imm(X0, 0);
    }

    if let Some(r) = es {
      if r != X1 {
        self.emitter.emit_mov_reg(X1, r);
      }
    } else {
      self.emitter.emit_mov_imm(X1, 8);
    }

    self.emitter.emit_mov_imm(X2, 8);
    self.emit_extern_call("_zo_vec_new");

    self.emit_str_sp(X0, struct_base);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, struct_base);
    }
  }

  /// Number of top-level fields of a struct type — the slot
  /// width of its live outer layout. `0` when `ty` isn't a
  /// struct. Allocation-free; prefer over
  /// `struct_field_tys(..).len()` when only the count is
  /// needed.
  fn struct_field_count(&self, ty: TyId) -> u32 {
    self
      .type_view
      .and_then(|view| {
        let Ty::Struct(sid) = resolve_ty(view.tys, ty) else {
          return None;
        };
        let st = view.ty_table.struct_ty(sid)?;

        Some(view.ty_table.struct_fields(st).len() as u32)
      })
      .unwrap_or(0)
  }

  /// Top-level field types of a struct type, in
  /// declaration order. Empty when `ty` isn't a struct or
  /// the type view is unavailable — callers treat an empty
  /// list as "not a struct element" and stay on the scalar
  /// path.
  fn struct_field_tys(&self, ty: TyId) -> Vec<TyId> {
    self
      .type_view
      .and_then(|view| {
        let Ty::Struct(sid) = resolve_ty(view.tys, ty) else {
          return None;
        };
        let st = view.ty_table.struct_ty(sid)?;

        Some(
          view
            .ty_table
            .struct_fields(st)
            .iter()
            .map(|f| f.ty_id)
            .collect(),
        )
      })
      .unwrap_or_default()
  }

  /// Serialized leaf-word count of a vec element type — the
  /// number of 8-byte words the runtime stores per slot.
  /// Mirrors the executor's `Vec::new` `elem_sz`
  /// computation (both route through `struct_leaf_words`).
  fn vec_elem_leaf_words(&self, ty: TyId) -> u32 {
    self
      .type_view
      .map(|view| struct_leaf_words(ty, view.tys, view.ty_table))
      .unwrap_or(1)
      .max(1)
  }

  /// Concrete element type of a vec read, from the executor's
  /// `vec_elem_tys` record. The generic `Option<$T>` return
  /// carries none, so struct elements need the side channel;
  /// scalars fall back to the `Option` payload.
  fn vec_read_elem_ty(&self, call_dst: ValueId, option_ty: TyId) -> TyId {
    self
      .vec_elem_tys
      .get(&call_dst.0)
      .copied()
      .unwrap_or_else(|| self.vec_elem_of_option(option_ty))
  }

  /// Payload type of the `Some` variant of an `Option<T>`;
  /// `TyId(0)` (scalar path) when unresolvable.
  fn vec_elem_of_option(&self, option_ty: TyId) -> TyId {
    self
      .type_view
      .and_then(|view| {
        let Ty::Enum(eid) = resolve_ty(view.tys, option_ty) else {
          return None;
        };
        let e = view.ty_table.enum_ty(eid)?;

        view
          .ty_table
          .enum_variants(e)
          .iter()
          .find_map(|v| view.ty_table.variant_fields(v).first().copied())
      })
      .unwrap_or(TyId(0))
  }

  /// Serialize the live struct at `[X17]` into a flat leaf
  /// buffer at `SP + dst_off`; returns the end offset. `X16`
  /// is transfer scratch.
  ///
  /// A nested walk reloads `X17`, so each recursing level
  /// first saves its base to a stack slot — keeps the walk
  /// correct at any nesting depth.
  fn emit_vec_flatten_struct(&mut self, ty: TyId, dst_off: u32) -> u32 {
    let field_tys = self.struct_field_tys(ty);
    let mut cursor = dst_off;
    let mut save_slot: Option<u32> = None;

    for (i, field_ty) in field_tys.iter().enumerate() {
      let off_i = i as u32 * STACK_SLOT_SIZE;

      if self.is_struct_ty(*field_ty) {
        if save_slot.is_none() {
          save_slot = Some(self.struct_base + self.next_struct_slot);
          self.next_struct_slot += STACK_SLOT_SIZE;
        }

        let slot = save_slot.unwrap();

        self.emit_str_sp(X17, slot);
        self.emit_ldr_at(X17, X17, off_i);
        cursor = self.emit_vec_flatten_struct(*field_ty, cursor);
        self.emit_ldr_sp(X17, slot);
      } else {
        self.emit_ldr_at(X16, X17, off_i);
        self.emit_str_sp(X16, cursor);
        cursor += STACK_SLOT_SIZE;
      }
    }

    cursor
  }

  /// Rebuild the live pointer layout of `ty` at
  /// `SP + out_base` from the flat buffer at `SP + flat_off`
  /// (leaf order matches `emit_vec_flatten_struct`).
  /// `inner_cursor` is the next free slot for nested blocks;
  /// returns it advanced. The flat source is contiguous and
  /// statically shaped, so every address is an SP offset —
  /// no base register or pointer-following. `X16` scratch.
  fn emit_vec_rematerialize_struct(
    &mut self,
    ty: TyId,
    flat_off: u32,
    out_base: u32,
    mut inner_cursor: u32,
  ) -> u32 {
    let field_tys = self.struct_field_tys(ty);
    let mut flat_cursor = flat_off;

    for (i, field_ty) in field_tys.iter().enumerate() {
      let out_slot = out_base + i as u32 * STACK_SLOT_SIZE;

      if self.is_struct_ty(*field_ty) {
        let inner_block = inner_cursor;
        let inner_outer = self.struct_field_count(*field_ty);

        inner_cursor += inner_outer * STACK_SLOT_SIZE;
        inner_cursor = self.emit_vec_rematerialize_struct(
          *field_ty,
          flat_cursor,
          inner_block,
          inner_cursor,
        );
        flat_cursor += self.vec_elem_leaf_words(*field_ty) * STACK_SLOT_SIZE;

        self.emit_add_sp_offset(X16, inner_block);
        self.emit_str_sp(X16, out_slot);
      } else {
        self.emit_ldr_sp(X16, flat_cursor);
        self.emit_str_sp(X16, out_slot);
        flat_cursor += STACK_SLOT_SIZE;
      }
    }

    inner_cursor
  }

  /// Build the `Option<T>` aggregate at `SP + opt_base` after
  /// a vec read: success bool in `X0`, value bytes at
  /// `SP + val_off`. A struct payload is re-materialized at
  /// `SP + live_base` and stored as a pointer — the by-pointer
  /// convention `EnumConstruct` uses for struct payloads; a
  /// scalar payload is stored inline.
  fn emit_vec_option_tail(
    &mut self,
    elem_ty: TyId,
    val_off: u32,
    opt_base: u32,
    live_base: u32,
    idx: usize,
  ) {
    self.emitter.emit_mov_imm(X16, 1);
    self.emitter.emit_eor(X16, X16, X0);
    self.emit_str_sp(X16, opt_base);

    if self.is_struct_ty(elem_ty) {
      let outer = self.struct_field_count(elem_ty);
      let inner_cursor = live_base + outer * STACK_SLOT_SIZE;

      self.emit_vec_rematerialize_struct(
        elem_ty,
        val_off,
        live_base,
        inner_cursor,
      );
      self.emit_add_sp_offset(X16, live_base);
      self.emit_str_sp(X16, opt_base + STACK_SLOT_SIZE);
    } else {
      self.emit_ldr_sp(X16, val_off);
      self.emit_str_sp(X16, opt_base + STACK_SLOT_SIZE);
    }

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, opt_base);
    }
  }

  /// Reserve the scratch a vec read needs: the flat value
  /// buffer (`elem` leaf words), the 2-word `Option`
  /// aggregate, and — for a struct element — the live
  /// layout the payload pointer targets. Zeroes the flat
  /// buffer so a miss leaves a deterministic payload.
  /// Returns `(val_off, opt_base, live_base)`.
  fn reserve_vec_read_scratch(&mut self, elem_ty: TyId) -> (u32, u32, u32) {
    let is_struct = self.is_struct_ty(elem_ty);
    let val_words = if is_struct {
      self.vec_elem_leaf_words(elem_ty)
    } else {
      1
    };

    let val_off = self.struct_base + self.next_struct_slot;
    self.next_struct_slot += val_words * STACK_SLOT_SIZE;

    let opt_base = self.struct_base + self.next_struct_slot;
    self.next_struct_slot += 2 * STACK_SLOT_SIZE;

    let live_base = self.struct_base + self.next_struct_slot;

    if is_struct {
      let live_words = self
        .type_view
        .and_then(|view| aggregate_words(elem_ty, view.tys, view.ty_table))
        .unwrap_or(val_words);

      self.next_struct_slot += live_words * STACK_SLOT_SIZE;
    }

    for j in 0..val_words {
      self.emit_str_sp(XZR, val_off + j * STACK_SLOT_SIZE);
    }

    (val_off, opt_base, live_base)
  }

  /// `v.push(value)` — pass the element bytes to
  /// `_zo_vec_push`. A struct is flattened so the runtime
  /// stores no stack pointers; a scalar spills one word.
  fn emit_vec_push(&mut self, args: &[ValueId], _idx: usize, elem_ty: TyId) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let v = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let val_off = if self.is_struct_ty(elem_ty) {
      let words = self.vec_elem_leaf_words(elem_ty);
      let flat_base = self.struct_base + self.next_struct_slot;

      self.next_struct_slot += words * STACK_SLOT_SIZE;

      if v != X17 {
        self.emitter.emit_mov_reg(X17, v);
      }

      self.emit_vec_flatten_struct(elem_ty, flat_base);

      flat_base
    } else {
      let v_off = self.struct_base + self.next_struct_slot;

      self.next_struct_slot += STACK_SLOT_SIZE;
      self.emit_str_sp(v, v_off);

      v_off
    };

    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, val_off);
    self.emit_extern_call("_zo_vec_push");
  }

  /// `v.pop()` — call `_zo_vec_pop` into a flat scratch,
  /// then build the `Option<T>` aggregate.
  fn emit_vec_pop(&mut self, args: &[ValueId], idx: usize, elem_ty: TyId) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);

    let (val_off, opt_base, live_base) = self.reserve_vec_read_scratch(elem_ty);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, val_off);
    self.emit_extern_call("_zo_vec_pop");

    self.emit_vec_option_tail(elem_ty, val_off, opt_base, live_base, idx);
  }

  /// Lower a `Vec<T>` apply-method that follows the
  /// runtime's `(ptr, idx, val_out_ptr) -> bool` ABI and
  /// reports its result as `Option<T>`. Today: `Vec::get`
  /// (read-only) and `Vec::remove` (read + shift-down +
  /// `len--`). From codegen's POV the contract is
  /// identical — only the runtime entry point and its
  /// side effects on the vec differ.
  fn emit_vec_option_idx_call(
    &mut self,
    args: &[ValueId],
    idx: usize,
    runtime_call: &str,
    elem_ty: TyId,
  ) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let i = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let (val_off, opt_base, live_base) = self.reserve_vec_read_scratch(elem_ty);

    self.emitter.emit_ldr(X0, recv, 0);

    if i != X1 {
      self.emitter.emit_mov_reg(X1, i);
    }

    self.emit_add_sp_offset(X2, val_off);
    self.emit_extern_call(runtime_call);

    self.emit_vec_option_tail(elem_ty, val_off, opt_base, live_base, idx);
  }

  /// `v.get(idx)` — read-only lookup, returns `Option<T>`.
  fn emit_vec_get(&mut self, args: &[ValueId], idx: usize, elem_ty: TyId) {
    self.emit_vec_option_idx_call(args, idx, "_zo_vec_get", elem_ty);
  }

  /// `v.remove(idx)` — same shape as `get` plus the
  /// runtime shifts the tail down by one and decrements
  /// `len`.
  fn emit_vec_remove(&mut self, args: &[ValueId], idx: usize, elem_ty: TyId) {
    self.emit_vec_option_idx_call(args, idx, "_zo_vec_remove", elem_ty);
  }

  /// `v.set(idx, value)` — hand the element bytes to
  /// `_zo_vec_set` as `(ptr, idx, &val)`. Scalars spill one
  /// word; structs flatten like `push`. Returns the
  /// runtime's `bool` (true on hit, false on OOB).
  fn emit_vec_set(&mut self, args: &[ValueId], idx: usize, elem_ty: TyId) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let i = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);
    let v = args.get(2).and_then(|v| self.alloc_reg(*v)).unwrap_or(X2);

    let val_off = if self.is_struct_ty(elem_ty) {
      let words = self.vec_elem_leaf_words(elem_ty);
      let flat_base = self.struct_base + self.next_struct_slot;

      self.next_struct_slot += words * STACK_SLOT_SIZE;

      if v != X17 {
        self.emitter.emit_mov_reg(X17, v);
      }

      self.emit_vec_flatten_struct(elem_ty, flat_base);

      flat_base
    } else {
      let v_off = self.struct_base + self.next_struct_slot;

      self.next_struct_slot += STACK_SLOT_SIZE;
      self.emit_str_sp(v, v_off);

      v_off
    };

    self.emitter.emit_ldr(X0, recv, 0);

    if i != X1 {
      self.emitter.emit_mov_reg(X1, i);
    }

    self.emit_add_sp_offset(X2, val_off);
    self.emit_extern_call("_zo_vec_set");

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X0
    {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `zo_vec_len_raw(ptr)` — pass-through to
  /// `_zo_vec_len`.
  fn emit_vec_len_raw(&mut self, args: &[ValueId], idx: usize) {
    if let Some(src) = args.first().and_then(|v| self.alloc_reg(*v))
      && src != X0
    {
      self.emitter.emit_mov_reg(X0, src);
    }

    self.emit_extern_call("_zo_vec_len");

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X0
    {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `zo_vec_free_raw(ptr)` — pass-through to
  /// `_zo_vec_free`.
  fn emit_vec_free_raw(&mut self, args: &[ValueId], _idx: usize) {
    if let Some(src) = args.first().and_then(|v| self.alloc_reg(*v))
      && src != X0
    {
      self.emitter.emit_mov_reg(X0, src);
    }

    self.emit_extern_call("_zo_vec_free");
  }

  /// `HashSet::new()` — allocate a `ZoMap` with
  /// `val_sz = 0`. The runtime stores a zero-length
  /// `Vec<u8>` per slot value; presence is fully encoded
  /// by the slot's occupancy state.
  fn emit_set_new(&mut self, args: &[ValueId], idx: usize) {
    let struct_base = self.struct_base + self.next_struct_slot;

    self.next_struct_slot += STACK_SLOT_SIZE;

    // Executor-injected `(key_kind, key_sz, val_sz)` —
    // HashSet always passes `val_sz = 0` so the runtime's
    // value-byte path is a no-op. The first two come from
    // the binding's `HashSet<K>` annotation.
    let kk = args.first().and_then(|v| self.alloc_reg(*v));
    let ks = args.get(1).and_then(|v| self.alloc_reg(*v));
    let vs = args.get(2).and_then(|v| self.alloc_reg(*v));

    if let Some(r) = kk {
      if r != X0 {
        self.emitter.emit_mov_reg(X0, r);
      }
    } else {
      self.emitter.emit_mov_imm(X0, 0);
    }

    if let Some(r) = ks {
      if r != X1 {
        self.emitter.emit_mov_reg(X1, r);
      }
    } else {
      self.emitter.emit_mov_imm(X1, 4);
    }

    if let Some(r) = vs {
      if r != X2 {
        self.emitter.emit_mov_reg(X2, r);
      }
    } else {
      self.emitter.emit_mov_imm(X2, 0);
    }

    self.emitter.emit_mov_imm(X3, 16);
    self.emit_extern_call("_zo_map_new");

    self.emit_str_sp(X0, struct_base);

    if let Some(dst) = self.reg_for_insn(idx) {
      self.emit_add_sp_offset(dst, struct_base);
    }
  }

  /// `s.insert(k)` — spill `k`, call `_zo_map_insert`
  /// with a null val pointer (val_sz is 0, so the
  /// runtime never dereferences). Returns
  /// `true` if the key was new — derived by checking
  /// whether `_zo_map_contains` was false BEFORE the
  /// insert. The simplest path is to call contains
  /// first, then unconditional insert.
  fn emit_set_insert(&mut self, args: &[ValueId], idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let k = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let scratch_base = self.struct_base + self.next_struct_slot;
    let k_off = scratch_base;
    let was_new_off = scratch_base + STACK_SLOT_SIZE;

    self.next_struct_slot += 2 * STACK_SLOT_SIZE;

    self.emit_str_sp(k, k_off);

    // Probe first: was the key absent?
    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emit_extern_call("_zo_map_contains");

    // !contains == was_new.
    self.emitter.emit_mov_imm(X16, 1);
    self.emitter.emit_eor(X16, X16, X0);
    self.emit_str_sp(X16, was_new_off);

    // Insert (val_ptr = SP, runtime never reads since
    // val_sz=0).
    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emitter.emit_mov_reg(X2, SP);
    self.emit_extern_call("_zo_map_insert");

    self.emit_ldr_sp(X16, was_new_off);

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X16
    {
      self.emitter.emit_mov_reg(dst, X16);
    }
  }

  /// `s.contains(k)` — spill k, call `_zo_map_contains`.
  fn emit_set_contains(&mut self, args: &[ValueId], idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let k = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let scratch_base = self.struct_base + self.next_struct_slot;
    let k_off = scratch_base;

    self.next_struct_slot += STACK_SLOT_SIZE;

    self.emit_str_sp(k, k_off);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emit_extern_call("_zo_map_contains");

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X0
    {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `s.remove(k)` — spill k, call `_zo_map_remove`
  /// with `val_out` pointing at scratch (runtime
  /// writes 0 bytes when `val_sz=0`).
  fn emit_set_remove(&mut self, args: &[ValueId], idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);
    let k = args.get(1).and_then(|v| self.alloc_reg(*v)).unwrap_or(X1);

    let scratch_base = self.struct_base + self.next_struct_slot;
    let k_off = scratch_base;

    self.next_struct_slot += STACK_SLOT_SIZE;

    self.emit_str_sp(k, k_off);

    self.emitter.emit_ldr(X0, recv, 0);
    self.emit_add_sp_offset(X1, k_off);
    self.emitter.emit_mov_reg(X2, SP);
    self.emit_extern_call("_zo_map_remove");

    if let Some(dst) = self.reg_for_insn(idx)
      && dst != X0
    {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// `zo_set_len_raw` and `zo_set_free_raw` route
  /// directly to the shared map exports — sets reuse
  /// the map allocator wholesale.
  fn emit_set_len_raw(&mut self, args: &[ValueId], idx: usize) {
    self.emit_map_len_raw(args, idx);
  }

  fn emit_set_free_raw(&mut self, args: &[ValueId], idx: usize) {
    self.emit_map_free_raw(args, idx);
  }

  /// `arr.sort()` for `[]int` — in-place ascending sort
  /// via `_zo_arr_sort_i32`. Array layout is
  /// `[len:8][cap:8][i32 data...]`; pass the data pointer
  /// (`arr + 16`) as `X0` and the length (`*(arr + 0)`)
  /// as `X1`.
  fn emit_arr_sort_int(&mut self, args: &[ValueId], _idx: usize) {
    let recv = args.first().and_then(|v| self.alloc_reg(*v)).unwrap_or(X0);

    // Stash `recv` in X16 first. If the register allocator
    // placed it in X1, the `LDR X1, [recv, #0]` step below
    // would overwrite it before the `ADD X0, recv, #16`
    // could run — sort then gets `X0 = len + 16` (a bogus
    // low address) instead of the data pointer. X16 is the
    // intra-procedure scratch (AAPCS), unreachable by
    // allocator placement.
    self.emitter.emit_mov_reg(X16, recv);
    self.emitter.emit_ldr(X1, X16, 0);
    self.emitter.emit_add_imm(X0, X16, 16u16);

    self.emit_extern_call("_zo_arr_sort_i32");
  }

  /// Marshal a call's argument values into the positional
  /// ABI slots — X0-X7 (GP) / D0-D7 (FP) plus the overflow
  /// stack region for args beyond 8. Returns the aligned
  /// byte count SP was lowered by (0 when ≤8 args); the
  /// caller restores SP by the same amount after the branch.
  ///
  /// Shared by `Insn::Call` (direct `BL`) and
  /// `Insn::CallIndirect` (`BLR x16`). The callee pointer of
  /// an indirect call is loaded into X16 *after* this returns
  /// so the move-scratch use of X16/X17 here can't clobber it.
  fn marshal_user_call_args(&mut self, args: &[ValueId]) -> u32 {
    let stack_arg_count = args.len().saturating_sub(MAX_REG_ARGS);
    let stack_arg_bytes = if stack_arg_count > 0 {
      let bytes = stack_arg_count as u32 * STACK_SLOT_SIZE;
      (bytes + 15) & !15
    } else {
      0
    };

    // Stage overflow arg values into dedicated caller-save
    // area slots (past the X1..X15 region) BEFORE register
    // moves clobber their source registers. The staging slots
    // survive across register moves AND caller-save spill.
    let overflow_staging_base =
      self.caller_save_base + (CALLER_SAVE_COUNT as u32 + 1) * STACK_SLOT_SIZE;

    for (i, arg) in args.iter().enumerate() {
      if i < MAX_REG_ARGS {
        continue;
      }

      let stage_off =
        overflow_staging_base + (i - MAX_REG_ARGS) as u32 * STACK_SLOT_SIZE;

      // The callee reads an overflow parameter as 8 raw bytes,
      // so a float is staged from its own register file.
      match self.operand_loc(*arg) {
        Some(OperandLoc::Fp(src)) => self.emit_str_fp_sp(src, stage_off),
        Some(OperandLoc::Gp(src)) => self.emit_str_sp(src, stage_off),
        Some(OperandLoc::Slot(offset)) => {
          self.emit_ldr_sp(X16, offset);
          self.emit_str_sp(X16, stage_off);
        }
        None => {}
      }
    }

    // Collect register moves for args 0..7.
    let mut gp_moves: [(Register, Register); MAX_REG_ARGS] =
      [(X0, X0); MAX_REG_ARGS];
    let mut gp_moves_len: usize = 0;
    // Register arguments that sit in a spill slot: (position,
    // frame offset). Loaded after every register move, when no
    // argument register is still needed as a source.
    let mut slot_args: [(usize, u32); MAX_REG_ARGS] = [(0, 0); MAX_REG_ARGS];
    let mut slot_args_len: usize = 0;

    for (i, arg) in args.iter().enumerate() {
      if i >= MAX_REG_ARGS {
        continue;
      }

      match self.operand_loc(*arg) {
        Some(OperandLoc::Fp(fp_src)) => {
          let fp_dst = FpRegister::new(i as u8);

          if fp_src != fp_dst {
            self.emitter.emit_fmov_fp(fp_dst, fp_src);
          }
        }
        Some(OperandLoc::Gp(src_reg)) => {
          let dst_reg = Register::new(i as u8);

          if src_reg != dst_reg {
            gp_moves[gp_moves_len] = (dst_reg, src_reg);
            gp_moves_len += 1;
          }
        }
        Some(OperandLoc::Slot(offset)) => {
          slot_args[slot_args_len] = (i, offset);
          slot_args_len += 1;
        }
        None => {}
      }
    }

    let gp_moves = &gp_moves[..gp_moves_len];

    // Pre-save: if any move's src is also another move's dst,
    // save the src to a scratch register before any moves
    // happen. X16 and X17 handle up to two simultaneous
    // clobbers.
    let mut saved: [(Register, Register); 2] = [(X0, X0); 2];
    let mut saved_count = 0usize;

    for j in 0..gp_moves.len() {
      let (_, src) = gp_moves[j];

      let is_clobbered = gp_moves
        .iter()
        .enumerate()
        .any(|(k, (dst, _))| k != j && *dst == src);

      if is_clobbered
        && saved_count < 2
        && !saved[..saved_count].iter().any(|(s, _)| *s == src)
      {
        let scratch = if saved_count == 0 { X16 } else { X17 };

        self.emitter.emit_mov_reg(scratch, src);
        saved[saved_count] = (src, scratch);
        saved_count += 1;
      }
    }

    for (dst, src) in gp_moves {
      let actual_src = saved[..saved_count]
        .iter()
        .find(|(s, _)| *s == *src)
        .map(|(_, scratch)| *scratch)
        .unwrap_or(*src);

      self.emitter.emit_mov_reg(*dst, actual_src);
    }

    // zo passes parameter `i` in X_i or D_i by position and the
    // callee reads the one its type selects, so a slot's 8 bytes
    // go to both: the class of the value is not needed here.
    for &(position, offset) in &slot_args[..slot_args_len] {
      self.emit_ldr_sp(Register::new(position as u8), offset);
      self.emit_ldr_fp_sp(FpRegister::new(position as u8), offset);
    }

    // No blanket caller-save here. The register allocator
    // already spilled every value live across this call into
    // its own slot via `spill_ops` (emitted by
    // `emit_spills(Before)`) and reloads them after, so the
    // flat X1..X15 store/reload that used to bracket the
    // branch only ever saved dead registers — pure frame
    // bloat that overflowed the stack on deep zo→zo chains.

    // Adjust SP and copy overflow args from staging slots to
    // the stack arg region.
    if stack_arg_bytes > 0 {
      self.emitter.emit_sub_imm(SP, SP, stack_arg_bytes as u16);

      for i in 0..stack_arg_count {
        let stage_off =
          stack_arg_bytes + overflow_staging_base + i as u32 * STACK_SLOT_SIZE;
        let dest_off = i as u32 * STACK_SLOT_SIZE;

        self.emit_ldr_sp(X16, stage_off);
        self.emitter.emit_str(X16, SP, dest_off as i16);
      }
    }

    stack_arg_bytes
  }

  /// Materialize a value into X16 by re-emitting the
  /// producing instruction's load / constant.
  ///
  /// Returns `true` when X16 holds the value and the caller
  /// can `STR X16, [...]`. Returns `false` for computed
  /// values (BinOp, Call, etc.) — caller falls back to the
  /// register allocator's reg.
  ///
  /// Why: above 14 simultaneously-live element values the
  /// allocator's forward-pass spill semantics break down.
  /// The eviction picks a victim that's still consumed at
  /// the aggregate instruction, the victim's register gets
  /// reassigned, and the spill captures a register that the
  /// codegen has already overwritten with someone else's
  /// def. Symptoms: pointer-shaped garbage in the aggregate
  /// slots, sometimes hangs (sort follows on garbage data).
  ///
  /// Bypass: re-emit the def at the consumption point —
  /// constants reload into X16 directly, locals/params
  /// reload from their stable stack slot. Both sources are
  /// stable across register clobbers because they live in
  /// memory or are immediately materializable. Computed
  /// values still need the allocator (rare in aggregate
  /// literals; users typically pre-bind to locals first).
  ///
  /// X16 is the AAPCS intra-procedure scratch — outside the
  /// allocator pool, so the bypass never conflicts with a
  /// live value.
  ///
  /// Used by `ArrayLiteral`, `StructConstruct`,
  /// `TupleLiteral`, and `EnumConstruct` — all four hit the
  /// same regalloc bug at high arity.
  ///
  /// `sp_bias` is added to every SP-relative load this emits.
  /// The frame slot offsets are computed against the function's
  /// resting SP, but `Insn::CallIndirect` with 8+ args lowers
  /// SP by `stack_arg_bytes` (overflow args) BEFORE loading the
  /// callee pointer. Without the bias the load reads
  /// `[lowered_sp + offset]` — the wrong address. Callers whose
  /// SP is at its resting position (array/struct/tuple/enum
  /// element stores) pass `0`.
  fn materialize_value_into_x16(
    &mut self,
    elem: ValueId,
    all_insns: &[Insn],
    sp_bias: u32,
  ) -> bool {
    // The allocator left this operand in its spill slot: the
    // slot is the one place that holds its value right now.
    if let Some(offset) = self.stack_slot_of(elem) {
      self.emit_ldr_sp(X16, offset + sp_bias);

      return true;
    }

    let Some(InsnIdx(def_pos)) = self.value_def_idx.get(elem) else {
      return false;
    };

    match &all_insns[def_pos as usize] {
      Insn::ConstInt { value, .. } => {
        self.emit_mov_imm_64(X16, *value);

        true
      }
      Insn::ConstFloat { value, .. } => {
        self.emit_mov_imm_64(X16, value.to_bits());

        true
      }
      Insn::ConstBool { value, .. } => {
        self.emit_mov_imm_64(X16, u64::from(*value));

        true
      }
      // A bare function address (a non-capturing closure / `fun`
      // reference). Re-emit the ADR + fixup so the value survives
      // an intervening call (e.g. boxed as a closure capture after
      // `_malloc`) — its producing register may have been clobbered.
      Insn::FnAddr {
        callee,
        callee_pack,
        ..
      } => {
        let adr_pos = self.emitter.current_offset();

        self.emitter.emit_address_placeholder(X16);
        self
          .function_addr_fixups
          .push((adr_pos, (*callee, *callee_pack)));

        true
      }
      Insn::Load { src, ty_id, .. } => match src {
        LoadSource::Local(sym) => {
          let slot = sym.as_u32();
          // This read stands in for the load, so it extends as
          // the load would.
          let extends = self.low_words.extends_load(elem);

          // Promoted local: its value lives in a callee-saved
          // register, not on the stack. Copy it into X16.
          if let Some(reg) = self.promotion.reg_of(*sym) {
            self.emitter.emit_mov_reg(X16, reg);

            if extends {
              self.emit_wrap_to_type(X16, *ty_id);
            }

            return true;
          }

          if let Some(&offset) = self.mutable_slots.get(&slot) {
            self.emit_ldr_sp(X16, offset + sp_bias);

            if extends {
              self.emit_wrap_to_type(X16, *ty_id);
            }

            return true;
          }

          if let Some(&(offset, _)) = self.param_sym_slots.get(&slot) {
            self.emit_ldr_sp(X16, offset + sp_bias);

            return true;
          }

          false
        }
        LoadSource::Param(pidx) => {
          // Promoted `mut` param: value lives in its
          // callee-saved register, not the home slot.
          if let Some(&reg) = self.param_promo_reg.get(pidx) {
            self.emitter.emit_mov_reg(X16, reg);

            return true;
          }

          if let Some(&offset) = self.param_slots.get(pidx) {
            self.emit_ldr_sp(X16, offset + sp_bias);

            return true;
          }

          false
        }
        LoadSource::Capture(idx) => {
          // Read capture `idx` from the env box (trailing param).
          let env_idx = self.param_slots.len() as u32 - 1;

          if let Some(&env_off) = self.param_slots.get(&env_idx) {
            self.emit_ldr_sp(X16, env_off + sp_bias);

            self.emit_ldr_at(X16, X16, (1 + *idx) * STACK_SLOT_SIZE);

            return true;
          }

          false
        }
      },
      _ => false,
    }
  }

  /// Materialize a scalar FP argument value into `dst_fp`
  /// by re-emitting its producing instruction's load /
  /// constant. The FP analog of `materialize_value_into_x16`.
  ///
  /// Returns `true` when `dst_fp` holds the value. Returns
  /// `false` for computed values (BinOp on floats, Call,
  /// etc.) — the caller falls back to the register
  /// allocator's reg.
  ///
  /// Why: the generic AAPCS `AbiArg::Fp` arm assumed the
  /// argument was already resident in an FP register and
  /// fell back to a no-op `(dst, dst)` move when
  /// `alloc_fp_reg` missed it (a liveness / visit_uses gap,
  /// or a value the allocator parked in memory). The dst FP
  /// arg register then held garbage. A struct-field float
  /// passed straight to an FP-arg FFI (`draw_circle(...,
  /// roid.size, ...)`) hit exactly this. Re-emitting the
  /// producer at the call site loads the right bits into the
  /// arg register from a stable source (constant pool, struct
  /// base, or spill / param slot) before the f32 narrow.
  ///
  /// X16 is the AAPCS intra-procedure scratch — outside the
  /// allocator pool — so the const path's `MOVK X16` never
  /// clobbers a live value during call-site marshaling.
  fn materialize_fp_value_into(
    &mut self,
    dst_fp: FpRegister,
    value: ValueId,
    all_insns: &[Insn],
  ) -> bool {
    let Some(InsnIdx(def_pos)) = self.value_def_idx.get(value) else {
      return false;
    };

    match &all_insns[def_pos as usize] {
      Insn::ConstFloat { value, .. } => {
        self.emit_mov_imm_64(X16, value.to_bits());
        self.emitter.emit_fmov_gp_to_fp(dst_fp, X16);

        true
      }
      // Struct / tuple float field — load from base + slot.
      Insn::TupleIndex {
        tuple,
        index,
        ty_id,
        ..
      } if ty_id.0 >= FLOAT_TYPE_ID_MIN && ty_id.0 <= FLOAT_TYPE_ID_MAX => {
        let Some(base) = self.alloc_reg(*tuple) else {
          return false;
        };
        let offset = (*index * STACK_SLOT_SIZE) as u16;

        self.emitter.emit_ldr_fp(dst_fp, base, offset);

        true
      }
      Insn::Load { src, .. } => match src {
        LoadSource::Local(sym) => {
          let slot = sym.as_u32();

          if let Some(&offset) = self.mutable_slots.get(&slot) {
            self.emit_ldr_fp_sp(dst_fp, offset);

            return true;
          }

          if let Some(&(offset, _)) = self.param_sym_slots.get(&slot) {
            self.emit_ldr_fp_sp(dst_fp, offset);

            return true;
          }

          false
        }
        LoadSource::Param(pidx) => {
          if let Some(&offset) = self.param_slots.get(pidx) {
            self.emit_ldr_fp_sp(dst_fp, offset);

            return true;
          }

          false
        }
        LoadSource::Capture(idx) => {
          // Float capture: read from the env box (trailing param).
          let env_idx = self.param_slots.len() as u32 - 1;

          if let Some(&env_off) = self.param_slots.get(&env_idx) {
            self.emit_ldr_sp(X16, env_off);

            let cap_off =
              STACK_SLOT_SIZE as u16 + (*idx as u16) * STACK_SLOT_SIZE as u16;

            self.emitter.emit_ldr_fp(dst_fp, X16, cap_off);

            return true;
          }

          false
        }
      },
      _ => false,
    }
  }

  /// Emit `STR <elem>, [r_buf, off]` for one array literal
  /// element on the heap path. See
  /// `materialize_array_elem_into_x16` for the bypass
  /// rationale.
  fn emit_array_element_store(
    &mut self,
    elem: ValueId,
    all_insns: &[Insn],
    r_buf: Register,
    off: u16,
  ) {
    if self.materialize_value_into_x16(elem, all_insns, 0) {
      self.emitter.emit_str(X16, r_buf, off as i16);

      return;
    }

    if let Some(fp) = self.alloc_fp_reg(elem) {
      self.emitter.emit_str_fp(fp, r_buf, off);
    } else if let Some(reg) = self.alloc_reg(elem) {
      self.emitter.emit_str(reg, r_buf, off as i16);
    }
  }

  /// Deep-copy one nested-struct field at a struct-return
  /// call site. `src_ptr_reg` holds the pointer to the
  /// outer callee block; `src_off` is the offset where
  /// that block stores its pointer to the inner struct.
  /// Walks the inner struct's fields, allocating slots in
  /// the caller's struct area starting at `inner_cursor`
  /// (which the caller bumps past the outer slots). Inner
  /// struct fields recurse — same shape, deeper level.
  ///
  /// After the copy, the outer slot at `dst_off` holds a
  /// pointer to the *caller's* inner block, so the
  /// callee-frame pointer never survives the return.
  ///
  /// Returns the updated `inner_cursor` past the inner
  /// block (and any recursive inner-inner blocks).
  /// True when `ty` resolves to `Ty::Struct(_)` against
  /// the wired `type_view`. Used by the call-site +
  /// recursive deep-copy paths to decide which fields
  /// need a recursive copy vs a single pointer-word
  /// store. Returns `false` if `type_view` is unset.
  fn is_struct_ty(&self, ty: TyId) -> bool {
    self
      .type_view
      .is_some_and(|view| matches!(resolve_ty(view.tys, ty), Ty::Struct(_)))
  }

  /// Copy the aggregate at `root` into this frame at `dst_base`,
  /// nested blocks included.
  ///
  /// The copy lays the aggregate out the way a state cell does:
  /// its own words first, then one block per nested aggregate,
  /// each nested field pointing at its block in this frame.
  ///
  /// Each word walks down from `root` again, so the copy needs no
  /// register to hold an inner block, and `root` stays valid until
  /// the last word is read. `X16` and `X17` are overwritten, so a
  /// register root is neither.
  fn emit_aggregate_copy_to_frame(
    &mut self,
    root: StructSource,
    ty_id: TyId,
    dst_base: u32,
  ) {
    let layout = self.struct_cell_layout(ty_id);

    self.emit_frame_copy_steps(root, &layout.steps, dst_base);
  }

  /// Run `steps` of a layout: copy the aggregate at `root` into
  /// this frame at `dst_base`. `X16` and `X17` are overwritten.
  fn emit_frame_copy_steps(
    &mut self,
    root: StructSource,
    steps: &[CopyStep],
    dst_base: u32,
  ) {
    for step in steps {
      match step {
        CopyStep::Leaf { path, dst_word } => {
          self.emit_walk(root, path, X16);
          self.emit_str_sp(X16, dst_base + dst_word * STACK_SLOT_SIZE);
        }
        CopyStep::Run {
          path,
          dst_word,
          words,
        } => {
          let run = FrameRun {
            destination: dst_base + dst_word * STACK_SLOT_SIZE,
            words: *words,
          };

          self.emit_frame_run(root, path, run);
        }
        CopyStep::Nested {
          field_word,
          block_word,
        } => {
          self.emit_add_sp_offset(X16, dst_base + block_word * STACK_SLOT_SIZE);
          self.emit_str_sp(X16, dst_base + field_word * STACK_SLOT_SIZE);
        }
        CopyStep::Variants {
          tag_path, cases, ..
        } => {
          self.emit_walk(root, tag_path, X16);
          self.emit_variant_dispatch(X16, cases, |codegen, steps| {
            codegen.emit_frame_copy_steps(root, steps, dst_base);
          });
        }
      }
    }
  }

  /// Emit `body` once per variant of `cases`, each behind a test
  /// of the tag in `tag`, so that only the steps of the live
  /// variant run. A variant with no steps has no case and falls
  /// through.
  ///
  /// A body may overwrite `tag`: once a case matches, no later
  /// test reads it. A test against a tag past the compare
  /// immediate goes through `X16`, or `X17` when `tag` is `X16`.
  fn emit_variant_dispatch(
    &mut self,
    tag: Register,
    cases: &[VariantSteps],
    mut body: impl FnMut(&mut Self, &[CopyStep]),
  ) {
    let mut end_fixups = Vec::with_capacity(cases.len());

    for case in cases {
      self.emit_cmp_discriminant(tag, case.discriminant);

      let skip = self.emitter.current_offset();

      self.emitter.emit_bne(0);

      body(self, &case.steps);

      end_fixups.push(self.emitter.current_offset());
      self.emitter.emit_b(0);

      let next = self.emitter.current_offset() as i32;

      self
        .emitter
        .patch_bcond_at(skip as usize, next - skip as i32);
    }

    let end = self.emitter.current_offset() as i32;

    for fixup in end_fixups {
      self.emitter.patch_b_at(fixup as usize, end - fixup as i32);
    }
  }

  /// Follow `path` from the aggregate at `root`, one load per
  /// word, and leave the last word loaded in `into`. The path has
  /// at least one word.
  fn emit_walk(&mut self, root: StructSource, path: &[u32], into: Register) {
    let Some((first, rest)) = path.split_first() else {
      return;
    };

    let first = first * STACK_SLOT_SIZE;

    match root {
      StructSource::Register(reg) => self.emit_ldr_at(into, reg, first),
      StructSource::Frame(offset) => self.emit_ldr_sp(into, offset + first),
      StructSource::Spilled(offset) => {
        self.emit_ldr_sp(into, offset);
        self.emit_ldr_at(into, into, first);
      }
    }

    for word in rest {
      self.emit_ldr_at(into, into, word * STACK_SLOT_SIZE);
    }
  }

  /// Copy the block of plain words `path` leads to, from the
  /// aggregate at `root`, into the frame.
  ///
  /// The loop needs two registers besides `X16` and `X17`. It
  /// borrows them: saved in the frame's scratch words, then given
  /// back, so the copy is safe wherever it is emitted.
  fn emit_frame_run(
    &mut self,
    root: StructSource,
    path: &[u32],
    run: FrameRun,
  ) {
    let scratch = self.array_push_scratch_base;

    let root_register = match root {
      StructSource::Register(reg) => Some(reg),
      StructSource::Frame(_) | StructSource::Spilled(_) => None,
    };

    let mut borrowed = FIELD_STORE_RUN_REGISTERS
      .into_iter()
      .filter(|register| Some(*register) != root_register);

    let (Some(block), Some(counter)) = (borrowed.next(), borrowed.next())
    else {
      unreachable!("four of five registers differ from one other");
    };

    self.emit_str_sp(block, scratch);
    self.emit_str_sp(counter, scratch + STACK_SLOT_SIZE);

    let source = if path.is_empty() {
      match root {
        StructSource::Register(reg) => reg,
        StructSource::Frame(offset) => {
          self.emit_add_sp_offset(block, offset);

          block
        }
        StructSource::Spilled(offset) => {
          self.emit_ldr_sp(block, offset);

          block
        }
      }
    } else {
      self.emit_walk(root, path, block);

      block
    };

    self.emit_add_sp_offset(X17, run.destination);
    self.emit_word_run_copy(WordRun {
      source,
      destination: X17,
      counter,
      words: run.words,
    });

    self.emit_ldr_sp(block, scratch);
    self.emit_ldr_sp(counter, scratch + STACK_SLOT_SIZE);
  }

  /// Copy the operands the frame plan says a binding or a
  /// construct owns, each into its own block of this frame.
  /// Returns the position of each copied operand with the frame
  /// offset of its block.
  ///
  /// It runs before the construct takes its own block, so the
  /// blocks never overlap it.
  fn emit_operand_copies(
    &mut self,
    operands: &[ValueId],
    all_insns: &[Insn],
  ) -> Vec<(u32, u32)> {
    let mut copies = Vec::new();
    let mut staged = Vec::new();

    for (position, value) in operands.iter().enumerate() {
      let position = position as u32;

      let Some(copy) = self.operand_copy(position) else {
        continue;
      };

      if !copy.in_frame {
        continue;
      }

      let words = self.struct_cell_layout(copy.ty_id).words * STACK_SLOT_SIZE;

      // The plan reserves, in this order: a word to park the
      // operand's address in, a staging block when it asks for
      // one, and the block the owner keeps.
      let parking = self.take_struct_words(STACK_SLOT_SIZE);
      let stage = copy.staged.then(|| self.take_struct_words(words));
      let block = self.take_struct_words(words);

      let Some(root) = self.operand_copy_root(*value, all_insns, parking)
      else {
        continue;
      };

      self.emit_aggregate_copy_to_frame(
        root,
        copy.ty_id,
        stage.unwrap_or(block),
      );

      if let Some(stage) = stage {
        staged.push((stage, block, copy.ty_id));
      }

      copies.push((position, block));
    }

    // Every operand has been read. Only now are the blocks the
    // owner keeps written, which an operand may have been read
    // from.
    for (stage, block, ty_id) in staged {
      self.emit_aggregate_copy_to_frame(
        StructSource::Frame(stage),
        ty_id,
        block,
      );
    }

    copies
  }

  /// Frame offset of the 8-byte slot of the variable `slot_key`,
  /// allocated on its first store and reused after.
  ///
  /// A `mut` parameter keeps the slot its argument was spilled to:
  /// its reads come from there through `LoadSource::Param`, so a
  /// store to a fresh slot would never reach them and a loop such
  /// as `while n > 1 { n = n / 2; }` would not end.
  fn mutable_slot_of(&mut self, slot_key: u32) -> u32 {
    if let Some(&offset) = self.mutable_slots.get(&slot_key) {
      return offset;
    }

    if let Some(&(param_offset, _)) = self.param_sym_slots.get(&slot_key) {
      self.mutable_slots.insert(slot_key, param_offset);

      return param_offset;
    }

    let base = self
      .current_fn_start
      .and_then(|start| {
        self
          .reg_alloc
          .as_ref()
          .and_then(|alloc| alloc.function_info.get(&start))
      })
      .map(|info| info.spill_size)
      .unwrap_or(0);

    let offset = base + self.next_mut_slot * STACK_SLOT_SIZE;

    self.mutable_slots.insert(slot_key, offset);
    self.next_mut_slot += 1;

    offset
  }

  /// Words of the frame block a `[N]T` variable of type `ty_id`
  /// owns: the array's own `2 + len` words and the blocks of its
  /// elements. The frame budget counts the same number.
  fn array_variable_words(&self, ty_id: TyId, len: u32) -> u32 {
    self
      .type_view
      .and_then(|view| aggregate_words(ty_id, view.tys, view.ty_table))
      .unwrap_or(2 + len)
  }

  /// What the frame plan says about the operand at `position` of
  /// the current instruction, when it copies it.
  fn operand_copy(&self, position: u32) -> Option<OperandCopy> {
    self
      .reg_alloc
      .as_ref()?
      .operand_copies
      .get(&(self.current_emit_idx, position))
      .copied()
  }

  /// Box on the heap the operand at `position` of the current
  /// instruction, when the frame plan says its type is a block.
  /// Returns whether it did, with the address of the box in `X0`.
  ///
  /// `flat` is where the operand's words are when it has no block
  /// under it. An operand with blocks under it was laid out in
  /// the frame by [`Self::emit_operand_copies`], whose result is
  /// `laid_out`; its nested fields are pointed into the box.
  ///
  /// The call overwrites `X0`, `X16` and `X17`.
  fn emit_operand_box(
    &mut self,
    position: usize,
    laid_out: &[(u32, u32)],
    flat: StructSource,
  ) -> bool {
    let Some(copy) = self.operand_copy(position as u32) else {
      return false;
    };

    let frame_copy = copy_of(laid_out, position);

    match frame_copy.map_or(flat, StructSource::Frame) {
      StructSource::Register(reg) => self.emitter.emit_mov_reg(X0, reg),
      StructSource::Frame(offset) => self.emit_add_sp_offset(X0, offset),
      StructSource::Spilled(offset) => self.emit_ldr_sp(X0, offset),
    }

    let words = self.struct_cell_layout(copy.ty_id).words;

    self.emit_mov_imm_64(X1, u64::from(words * STACK_SLOT_SIZE));
    self.emit_extern_call("_zo_box_alloc");

    if frame_copy.is_some() {
      self.emit_nested_block_addresses(X0, copy.ty_id);
    }

    true
  }

  /// Point every nested field of the aggregate laid out at the
  /// address in `block` at its own block inside it. `X16` and
  /// `X17` are overwritten.
  fn emit_nested_block_addresses(&mut self, block: Register, ty_id: TyId) {
    let layout = self.struct_cell_layout(ty_id);

    self.emit_block_address_steps(block, &layout.steps);
  }

  /// Run the steps of `steps` that point a field at its block, on
  /// the aggregate laid out at the address in `block`. The tag of
  /// an enum is read from that aggregate. `X16` and `X17` are
  /// overwritten, so `block` is neither.
  fn emit_block_address_steps(&mut self, block: Register, steps: &[CopyStep]) {
    for step in steps {
      match step {
        CopyStep::Nested {
          field_word,
          block_word,
        } => {
          let field = WordAddress {
            base: block,
            offset: field_word * STACK_SLOT_SIZE,
          };

          self.emit_add_offset(X16, block, block_word * STACK_SLOT_SIZE);
          self.emit_str_at(X16, field, X17);
        }
        CopyStep::Variants {
          tag_word, cases, ..
        } => {
          self.emit_ldr_at(X16, block, tag_word * STACK_SLOT_SIZE);
          self.emit_variant_dispatch(X16, cases, |codegen, steps| {
            codegen.emit_block_address_steps(block, steps);
          });
        }
        CopyStep::Leaf { .. } | CopyStep::Run { .. } => {}
      }
    }
  }

  /// Take `bytes` of the frame's block area and return their
  /// offset.
  fn take_struct_words(&mut self, bytes: u32) -> u32 {
    let offset = self.struct_base + self.next_struct_slot;

    self.next_struct_slot += bytes;

    offset
  }

  /// Where the copy of the operand `value` reads it from. `None`
  /// when the value is nowhere a copy can reach, and the owner
  /// then shares its block.
  fn operand_copy_root(
    &mut self,
    value: ValueId,
    all_insns: &[Insn],
    parking: u32,
  ) -> Option<StructSource> {
    if let Some(reg) = self.alloc_reg(value) {
      return Some(StructSource::Register(reg));
    }

    if let Some(offset) = self.stack_slot_of(value) {
      return Some(StructSource::Spilled(offset));
    }

    if let Some(&offset) = self.composite_value_slots.get(&value) {
      return Some(StructSource::Frame(offset));
    }

    // A value with no register and no slot of its own is loaded
    // again from where it lives, into X16. The copy needs its
    // address for longer than X16 holds it, so the address is
    // parked in a frame word.
    if self.materialize_value_into_x16(value, all_insns, 0) {
      self.emit_str_sp(X16, parking);

      return Some(StructSource::Spilled(parking));
    }

    None
  }

  /// Store one operand of a construct in the word at `off`: the
  /// address of its copy when the construct owns one, the operand
  /// itself otherwise.
  fn emit_construct_operand_store(
    &mut self,
    operand: ConstructOperand,
    all_insns: &[Insn],
    off: u32,
  ) {
    match operand.copy {
      Some(block) => {
        self.emit_add_sp_offset(X16, block);
        self.emit_str_sp(X16, off);
      }
      None => self.emit_array_element_store_sp(operand.value, all_insns, off),
    }
  }

  /// Load the address of the block `path` leads to, starting from
  /// the aggregate whose address is in `root`. Each word of the
  /// path is one load into `into`.
  ///
  /// Returns the register that holds the address: `root` itself
  /// when the path is empty, `into` otherwise.
  fn emit_block_address(
    &mut self,
    root: Register,
    path: &[u32],
    into: Register,
  ) -> Register {
    let mut base = root;

    for word in path {
      self.emit_ldr_at(into, base, word * STACK_SLOT_SIZE);

      base = into;
    }

    base
  }

  /// Copy `run.words` words from one block to another.
  ///
  /// The last word goes first: the counter is then the index of
  /// the word and the loop condition at once, and the loop is four
  /// instructions for any size.
  fn emit_word_run_copy(&mut self, run: WordRun) {
    self.emit_mov_imm_64(run.counter, u64::from(run.words));

    let loop_start = self.emitter.current_offset() as i32;

    self.emitter.emit_sub_imm(run.counter, run.counter, 1);
    self
      .emitter
      .emit_ldr_word_index(X16, run.source, run.counter);
    self
      .emitter
      .emit_str_word_index(X16, run.destination, run.counter);

    let back = loop_start - self.emitter.current_offset() as i32;

    self.emitter.emit_cbnz(run.counter, back);
  }

  /// SP-relative variant of `emit_array_element_store` for
  /// the static `[N]T` path (stack frame).
  fn emit_array_element_store_sp(
    &mut self,
    elem: ValueId,
    all_insns: &[Insn],
    off: u32,
  ) {
    if self.materialize_value_into_x16(elem, all_insns, 0) {
      self.emit_str_sp(X16, off);

      return;
    }

    if let Some(fp) = self.alloc_fp_reg(elem) {
      self.emit_str_fp_sp(fp, off);
    } else if let Some(reg) = self.alloc_reg(elem) {
      self.emit_str_sp(reg, off);
    }
  }

  /// Emit CMP + MOV 1 + MOV 0 + CSEL pattern for
  /// comparisons. Uses X16 as zero scratch to avoid
  /// clobbering dst.
  /// Completes a comparison whose flags are already set: when
  /// its SOLE consumer is the immediately following
  /// `BranchIfNot`, arm a fused conditional branch and emit
  /// nothing; otherwise materialize the 0/1 boolean into the
  /// destination register.
  fn finish_compare(&mut self, bool_dest: BoolDest, all_insns: &[Insn]) {
    if let Some(Insn::BranchIfNot { cond, .. }) =
      all_insns.get(bool_dest.idx + 1)
      && cond.0 == bool_dest.dst
      && self
        .value_use_counts
        .get(&bool_dest.dst)
        .copied()
        .unwrap_or(0)
        == 1
    {
      debug_assert!(self.fused_branch_cond.is_none());
      self.fused_branch_cond = Some((bool_dest.dst, bool_dest.cond));

      return;
    }

    self.emitter.emit_mov_imm(bool_dest.reg, 1);
    self.emitter.emit_mov_imm(X16, 0);
    self
      .emitter
      .emit_csel(bool_dest.reg, bool_dest.reg, X16, bool_dest.cond);
  }

  fn emit_cmp_csel(
    &mut self,
    dst: Register,
    lhs: Register,
    rhs: Register,
    cond: u8,
  ) {
    self.emitter.emit_cmp(lhs, rhs);
    self.emitter.emit_mov_imm(dst, 1);
    self.emitter.emit_mov_imm(X16, 0);
    self.emitter.emit_csel(dst, dst, X16, cond);
  }

  /// Emit a call into the runtime dylib that opens the
  /// window. Builds a 56-byte `ZoRuntimeContext` on the stack
  /// (template ptr via PC-relative `adr`, template len as
  /// immediate, the dispatcher / text-binding / list-binding
  /// pointers, then the `TextBinding` + `ListBindingAbi`
  /// arrays it points at), sets `x0` to its address, and `bl`s
  /// `_zo_run_native`. The call blocks until the user closes
  /// the window.
  ///
  /// We don't go through `emit_extern_call` here because
  /// the `sub sp` invalidates its `caller_save_base`
  /// offsets — programs with caller-save liveness across
  /// `#render` are unsupported (the directive is positioned
  /// at the directive site; the call blocks anyway).
  ///
  /// Side effect: registers `_zo_run_native` in
  /// `extern_dylib_paths` so the linker routes it through
  /// the runtime `LC_LOAD_DYLIB` and selects the full UI
  /// dylib for staging.
  fn emit_render_call(&mut self, value: ValueId) {
    self.ensure_runtime_dylib_registered();

    let template_symbol = Symbol(value.0 + TEMPLATE_SYMBOL_OFFSET);
    let template_len = self
      .template_data
      .iter()
      .find_map(|(s, b)| (*s == template_symbol).then_some(b.len()))
      .unwrap_or(0) as u64;
    let has_handlers = self
      .template_handlers
      .get(&value)
      .is_some_and(|hs| !hs.is_empty());
    let bindings = self
      .template_text_bindings
      .get(&value)
      .cloned()
      .unwrap_or_default();
    let bindings_count = bindings.len();
    // (cmd_idx, items_slot, recipe_sym, recipe_len) per list
    // binding — cloned out so the emit loop can mutate `self`.
    let list_bindings: Vec<(u32, u32, Symbol, u32)> = self
      .template_list_bindings
      .get(&value)
      .map(|entries| {
        entries
          .iter()
          .map(|e| (e.cmd_idx, e.items_slot, e.recipe_sym, e.recipe_len))
          .collect()
      })
      .unwrap_or_default();
    let list_count = list_bindings.len();
    // (cmd_idx, attr_idx, slot, slot_kind) per attr binding.
    let attr_bindings: Vec<(u32, u32, u32, SlotKind)> = self
      .template_attr_bindings
      .get(&value)
      .cloned()
      .unwrap_or_default();
    let attr_count = attr_bindings.len();
    // (cmd_idx, len, slot, payload_sym, payload_len) per
    // conditional region.
    let conditional_bindings: Vec<(u32, u32, u32, Symbol, u32)> = self
      .template_conditional_bindings
      .get(&value)
      .map(|entries| {
        entries
          .iter()
          .map(|e| (e.cmd_idx, e.len, e.slot, e.payload_sym, e.payload_len))
          .collect()
      })
      .unwrap_or_default();
    let conditional_count = conditional_bindings.len();
    // (cmd_idx, closure, deps_sym, deps_len) per computed binding.
    let computed_bindings: Vec<(u32, Symbol, Symbol, u32)> = self
      .template_computed_bindings
      .get(&value)
      .map(|entries| {
        entries
          .iter()
          .map(|e| (e.cmd_idx, e.closure, e.deps_sym, e.deps_len))
          .collect()
      })
      .unwrap_or_default();
    let computed_count = computed_bindings.len();

    // Stack layout (mirrors `ZoRuntimeContext` in
    // `zo-runtime-render::aot`):
    //   [sp +  0..8 ] template_ptr
    //   [sp +  8..16] template_len
    //   [sp + 16..24] handle_event
    //   [sp + 24..32] text_bindings_ptr
    //   [sp + 32..40] text_bindings_count
    //   [sp + 40..48] list_bindings_ptr
    //   [sp + 48..56] list_bindings_count
    //   [sp + 56..64] attr_bindings_ptr
    //   [sp + 64..72] attr_bindings_count
    //   [sp + 72..80] conditional_bindings_ptr
    //   [sp + 80..88] conditional_bindings_count
    //   [sp + 88..96] computed_bindings_ptr
    //   [sp + 96..104] computed_bindings_count
    //   [sp + 104 .. +16*T] TextBinding[T] — 16B each:
    //         cmd_idx u32 @0, slot_id u32 @4, slot_kind u32 @8,
    //         _pad u32 @12.
    //   [.. +24*L] ListBindingAbi[L] — 24B each: cmd_idx u32 @0,
    //         items_slot u32 @4, recipe_ptr @8, recipe_len @16.
    //   [.. +16*A] AttrBindingAbi[A] — 16B each: cmd_idx u32 @0,
    //         attr_idx u32 @4, slot u32 @8, slot_kind u32 @12.
    //   [.. +32*C] ConditionalBindingAbi[C] — 32B each:
    //         cmd_idx u32 @0, len u32 @4, slot u32 @8, _pad @12,
    //         payload_ptr @16, payload_len @24.
    //   [.. +32*M] ComputedBindingAbi[M] — 32B each:
    //         cmd_idx u32 @0, _pad u32 @4, code_ptr @8,
    //         deps_ptr @16, deps_len @24.
    const CTX_BYTES: u32 = 104;
    const TEXT_BASE: u32 = CTX_BYTES;
    const TEXT_STRIDE: u32 = 16;
    const LIST_STRIDE: u32 = 24;
    const ATTR_STRIDE: u32 = 16;
    const CONDITIONAL_STRIDE: u32 = 32;
    const COMPUTED_STRIDE: u32 = 32;

    let text_bytes = (bindings_count as u32) * TEXT_STRIDE;
    let list_base = TEXT_BASE + text_bytes;
    let list_bytes = (list_count as u32) * LIST_STRIDE;
    let attr_base = list_base + list_bytes;
    let attr_bytes = (attr_count as u32) * ATTR_STRIDE;
    let conditional_base = attr_base + attr_bytes;
    let conditional_bytes = (conditional_count as u32) * CONDITIONAL_STRIDE;
    let computed_base = conditional_base + conditional_bytes;
    let computed_bytes = (computed_count as u32) * COMPUTED_STRIDE;
    let total = CTX_BYTES
      + text_bytes
      + list_bytes
      + attr_bytes
      + conditional_bytes
      + computed_bytes;
    // Align up to 16; AArch64 needs sp 16-byte aligned.
    let stack_reserve = (total + 15) & !15;

    // x9 = &template (PC-relative; ADR fixup patches
    // against the appended postcard payload).
    let fixup_pos = self.emitter.current_offset();

    self.string_fixups.push((fixup_pos, template_symbol));
    self.emitter.emit_address_placeholder(X9);

    // x10 = template_len.
    self.emit_mov_imm_64(X10, template_len);

    // x11 = &_zo_dispatch_<id> (PC-relative). Only when
    // the template has event handlers.
    if has_handlers {
      let dispatcher_symbol =
        Symbol(value.0 + TEMPLATE_DISPATCHER_SYMBOL_OFFSET);
      let adr_pos = self.emitter.current_offset();

      self.emitter.emit_address_placeholder(X11);
      // Synthetic dispatchers live in the global
      // namespace — they're not pack-owned.
      self
        .function_addr_fixups
        .push((adr_pos, (dispatcher_symbol, None)));
    }

    self.emit_sp_adjust(SpAdjust::Reserve, stack_reserve);
    self.emit_str_sp(X9, 0);
    self.emit_str_sp(X10, 8);

    if has_handlers {
      self.emit_str_sp(X11, 16);
    } else {
      self.emit_str_sp(XZR, 16);
    }

    if bindings_count > 0 {
      // 16-byte `#[repr(C)] TextBinding` per entry,
      // emitted as two `i64` halves: low = cmd_idx |
      // slot_id<<32, high = slot_kind (with _pad=0).
      for (i, &(cmd_idx, slot_id, slot_kind)) in bindings.iter().enumerate() {
        let entry_base = TEXT_BASE + (i as u32) * TEXT_STRIDE;
        let lo = (cmd_idx as u64) | ((slot_id as u64) << 32);
        let hi = slot_kind as u64;

        self.emit_mov_imm_64(X9, lo);
        self.emit_str_sp(X9, entry_base);
        self.emit_mov_imm_64(X9, hi);
        self.emit_str_sp(X9, entry_base + 8);
      }

      // text_bindings_ptr = SP + TEXT_BASE.
      self.emit_add_sp_offset(X9, TEXT_BASE);
      self.emit_str_sp(X9, 24);

      // text_bindings_count.
      self.emit_mov_imm_64(X9, bindings_count as u64);
      self.emit_str_sp(X9, 32);
    } else {
      self.emit_str_sp(XZR, 24);
      self.emit_str_sp(XZR, 32);
    }

    if list_count > 0 {
      // 24-byte `#[repr(C)] ListBindingAbi` per entry: low 8
      // bytes = cmd_idx | items_slot<<32; recipe_ptr (ADR
      // fixup) @8; recipe_len @16.
      for (i, &(cmd_idx, items_slot, recipe_sym, recipe_len)) in
        list_bindings.iter().enumerate()
      {
        let entry_base = list_base + (i as u32) * LIST_STRIDE;
        let lo = (cmd_idx as u64) | ((items_slot as u64) << 32);

        self.emit_mov_imm_64(X9, lo);
        self.emit_str_sp(X9, entry_base);

        // recipe_ptr — PC-relative ADR resolved against the
        // embedded recipe blob via `string_fixups`.
        let adr_pos = self.emitter.current_offset();

        self.string_fixups.push((adr_pos, recipe_sym));
        self.emitter.emit_address_placeholder(X9);
        self.emit_str_sp(X9, entry_base + 8);

        self.emit_mov_imm_64(X9, recipe_len as u64);
        self.emit_str_sp(X9, entry_base + 16);
      }

      // list_bindings_ptr = SP + list_base.
      self.emit_add_sp_offset(X9, list_base);
      self.emit_str_sp(X9, 40);

      // list_bindings_count.
      self.emit_mov_imm_64(X9, list_count as u64);
      self.emit_str_sp(X9, 48);
    } else {
      self.emit_str_sp(XZR, 40);
      self.emit_str_sp(XZR, 48);
    }

    if attr_count > 0 {
      // 16-byte `#[repr(C)] AttrBindingAbi` per entry, two i64
      // halves: low = cmd_idx | attr_idx<<32; high = slot |
      // slot_kind<<32.
      for (i, &(cmd_idx, attr_idx, slot, slot_kind)) in
        attr_bindings.iter().enumerate()
      {
        let entry_base = attr_base + (i as u32) * ATTR_STRIDE;
        let lo = (cmd_idx as u64) | ((attr_idx as u64) << 32);
        let hi = (slot as u64) | ((slot_kind as u64) << 32);

        self.emit_mov_imm_64(X9, lo);
        self.emit_str_sp(X9, entry_base);
        self.emit_mov_imm_64(X9, hi);
        self.emit_str_sp(X9, entry_base + 8);
      }

      // attr_bindings_ptr = SP + attr_base.
      self.emit_add_sp_offset(X9, attr_base);
      self.emit_str_sp(X9, 56);

      // attr_bindings_count.
      self.emit_mov_imm_64(X9, attr_count as u64);
      self.emit_str_sp(X9, 64);
    } else {
      self.emit_str_sp(XZR, 56);
      self.emit_str_sp(XZR, 64);
    }

    if conditional_count > 0 {
      // 32-byte `#[repr(C)] ConditionalBindingAbi` per entry:
      // lo = cmd_idx | len<<32 @0; slot (with _pad=0) @8;
      // payload_ptr (ADR fixup) @16; payload_len @24.
      for (i, &(cmd_idx, len, slot, payload_sym, payload_len)) in
        conditional_bindings.iter().enumerate()
      {
        let entry_base = conditional_base + (i as u32) * CONDITIONAL_STRIDE;
        let lo = (cmd_idx as u64) | ((len as u64) << 32);

        self.emit_mov_imm_64(X9, lo);
        self.emit_str_sp(X9, entry_base);

        self.emit_mov_imm_64(X9, slot as u64);
        self.emit_str_sp(X9, entry_base + 8);

        // payload_ptr — PC-relative ADR resolved against the
        // embedded payload blob via `string_fixups`.
        let adr_pos = self.emitter.current_offset();

        self.string_fixups.push((adr_pos, payload_sym));
        self.emitter.emit_address_placeholder(X9);
        self.emit_str_sp(X9, entry_base + 16);

        self.emit_mov_imm_64(X9, payload_len as u64);
        self.emit_str_sp(X9, entry_base + 24);
      }

      // conditional_bindings_ptr = SP + conditional_base.
      self.emit_add_sp_offset(X9, conditional_base);
      self.emit_str_sp(X9, 72);

      // conditional_bindings_count.
      self.emit_mov_imm_64(X9, conditional_count as u64);
      self.emit_str_sp(X9, 80);
    } else {
      self.emit_str_sp(XZR, 72);
      self.emit_str_sp(XZR, 80);
    }

    if computed_count > 0 {
      // 32-byte `#[repr(C)] ComputedBindingAbi` per entry:
      // cmd_idx (with _pad=0) @0; code_ptr (ADR fixup to the
      // `__interp_N` closure) @8; deps_ptr (ADR fixup) @16;
      // deps_len @24.
      for (i, &(cmd_idx, closure, deps_sym, deps_len)) in
        computed_bindings.iter().enumerate()
      {
        let entry_base = computed_base + (i as u32) * COMPUTED_STRIDE;

        self.emit_mov_imm_64(X9, cmd_idx as u64);
        self.emit_str_sp(X9, entry_base);

        // code_ptr — PC-relative ADR to the recompute closure.
        // The synthetic `__interp_N` lives in the global
        // namespace, not a pack.
        let adr_pos = self.emitter.current_offset();

        self.function_addr_fixups.push((adr_pos, (closure, None)));
        self.emitter.emit_address_placeholder(X9);
        self.emit_str_sp(X9, entry_base + 8);

        // deps_ptr — PC-relative ADR resolved against the
        // embedded dep-slots blob via `string_fixups`.
        let adr_pos = self.emitter.current_offset();

        self.string_fixups.push((adr_pos, deps_sym));
        self.emitter.emit_address_placeholder(X9);
        self.emit_str_sp(X9, entry_base + 16);

        self.emit_mov_imm_64(X9, deps_len as u64);
        self.emit_str_sp(X9, entry_base + 24);
      }

      // computed_bindings_ptr = SP + computed_base.
      self.emit_add_sp_offset(X9, computed_base);
      self.emit_str_sp(X9, 88);

      // computed_bindings_count.
      self.emit_mov_imm_64(X9, computed_count as u64);
      self.emit_str_sp(X9, 96);
    } else {
      self.emit_str_sp(XZR, 88);
      self.emit_str_sp(XZR, 96);
    }

    // `MOV X0, SP` — AArch64 MOV (register) is `ORR Rd,
    // XZR, Rm`; SP and XZR share encoding 31 so ORR
    // would zero X0. Use `ADD X0, SP, #0` (the "MOV
    // from/to SP" idiom).
    self.emitter.emit_add_imm(X0, SP, 0);

    self.emit_extern_call_no_spill(self.run_symbol());
    self.emit_sp_adjust(SpAdjust::Release, stack_reserve);
  }

  /// The runtime entry `#render` calls: the wry webview entry for a
  /// `--target webview` build, the eframe entry otherwise.
  fn run_symbol(&self) -> &'static str {
    match self.webviewing {
      Webviewing::Yes => SYM_RUN_WEB,
      Webviewing::No => SYM_RUN,
    }
  }

  /// Like `emit_extern_call` but without saving / restoring
  /// caller-save registers. Used by `emit_render_call`,
  /// which moves `sp` to allocate its on-stack
  /// `ZoRuntimeContext` — the spill offsets in
  /// `emit_extern_call` are relative to the original `sp`
  /// and would clobber the newly-allocated struct. Callers
  /// must ensure no live values are in `X9..X17` at the
  /// call site.
  fn emit_extern_call_no_spill(&mut self, c_sym: &str) {
    let bl_pos = self.emitter.current_offset();
    let sym = c_sym.to_string();

    self.emitter.emit_bl(0);
    self.extern_fixups.push((bl_pos, sym.clone()));

    if self.extern_used_set.insert(sym.clone()) {
      self.extern_used.push(sym);
    }
  }

  /// Return the effective `has_calls` for the function
  /// starting at `idx`: the allocator's view OR'd with
  /// our reactive-state promotion. The override exists
  /// because inserted `bl _zo_state_*` calls clobber X30
  /// and need the caller-save spill area, but the allocator
  /// is unaware of these synthesised calls.
  fn promoted_has_calls(&self, idx: u32, base: bool) -> bool {
    base || self.fns_needing_calls.contains(&InsnIdx(idx))
  }

  /// Idempotently route every UI runtime symbol to the
  /// canonical runtime dylib (`RUNTIME_DYLIB_FILE`,
  /// `@executable_path/libzo_runtime.dylib`). The linker
  /// rewrites that to `@loader_path/deps/libzo_runtime.dylib`
  /// and folds it into the single runtime `LC_LOAD_DYLIB`,
  /// so a `#render` program loads one staged dylib rather than
  /// a parallel absolute-path native reference. Importing
  /// any of these symbols is what flips the linker's
  /// `RuntimeKind` to `Full`.
  ///
  /// The registered path is a compile-time literal, so this
  /// only checks / inserts into the `extern_dylib_paths`
  /// map — no syscall.
  fn ensure_runtime_dylib_registered(&mut self) {
    for sym in [
      self.run_symbol(),
      SYM_STATE_INIT,
      SYM_STATE_GET,
      SYM_STATE_SET,
      SYM_STATE_GET_STR,
      SYM_STATE_SET_STR,
      SYM_STATE_ARR_PUSH,
    ] {
      self
        .extern_dylib_paths
        .entry(sym.to_string())
        .or_insert_with(|| RUNTIME_DYLIB_FILE.to_string());
    }
  }

  /// Emit `bl _zo_state_init(N)` at the START of main's
  /// body — runs once at program startup, before any
  /// reactive `mut` initialiser fires. Idempotent on the
  /// runtime side (`zo_state_init` is a `resize` upward).
  /// No-op when no reactive state was detected by the
  /// pre-pass.
  fn emit_state_init_prologue(&mut self) {
    let state_count = self.reactive_slots.len();

    if state_count == 0 {
      return;
    }

    self.ensure_runtime_dylib_registered();
    self.emitter.emit_mov_imm(X0, state_count as u16);
    self.emit_extern_call(SYM_STATE_INIT);
  }

  /// Emit `mov w0, slot; bl _zo_state_get*; mov dst, x0`
  /// — the read side of a reactive `mut`. Used in place of
  /// the stack-frame `ldr` when the symbol carries a slot
  /// in `reactive_slots`. `is_str` picks the str-typed FFI
  /// (returns a pointer into a `STR_STATE` clone the
  /// runtime sizes per slot for stable address) over the
  /// int FFI (returns `i64` from `STATE`).
  fn emit_state_load(&mut self, dst: Register, slot: u32, is_str: bool) {
    self.ensure_runtime_dylib_registered();
    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(if is_str {
      SYM_STATE_GET_STR
    } else {
      SYM_STATE_GET
    });

    if dst != X0 {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// Emit `mov w0, slot; mov x1, value; bl _zo_state_set*`
  /// — the write side of a reactive `mut`. Used in place
  /// of the stack-frame `str` when the symbol carries a
  /// slot in `reactive_slots`. The str-typed FFI variant
  /// reads the length-prefix from `value` (a zo `str`
  /// pointer) and copies the bytes into `STR_STATE[slot]`,
  /// so the closure caller's frame doesn't need to keep
  /// the source buffer alive past this call.
  fn emit_state_store(&mut self, slot: u32, value: Register, is_str: bool) {
    self.ensure_runtime_dylib_registered();

    // Order matters: X1 first (so a later `mov W0, imm`
    // doesn't clobber the value before we move it), then
    // X0 for the slot. If `value` is already X1 we skip
    // the move.
    if value != X1 {
      self.emitter.emit_mov_reg(X1, value);
    }

    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(if is_str {
      SYM_STATE_SET_STR
    } else {
      SYM_STATE_SET
    });
  }

  /// Emit `mov w0, slot; bl _zo_state_get; fmov dst, x0` — the read
  /// side of a reactive `float mut`. A `float` state value lives in a
  /// D register at the consumer, but the state cell is an `i64`, so
  /// the FFI hands back the bit pattern in `x0` and the `fmov`
  /// reinterprets those bits as the `f64` (no conversion). The `bl`
  /// clobbers the caller-saved FP bank, so `dst` is written after it.
  fn emit_state_load_float(&mut self, dst: FpRegister, slot: u32) {
    self.ensure_runtime_dylib_registered();
    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(SYM_STATE_GET);
    self.emitter.emit_fmov_gp_to_fp(dst, X0);
  }

  /// Emit `fmov x1, value; mov w0, slot; bl _zo_state_set` — the write
  /// side of a reactive `float mut`. The `f64` value lives in a D
  /// register; the `fmov` copies its raw bits into `x1` so the integer
  /// state cell stores the pattern `emit_state_load_float` reads back.
  /// X1 is staged before `x0` for the same reason as `emit_state_store`.
  fn emit_state_store_float(&mut self, slot: u32, value: FpRegister) {
    self.ensure_runtime_dylib_registered();
    self.emitter.emit_fmov_fp_to_gp(X1, value);
    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(SYM_STATE_SET);
  }

  /// Emit the read side of a reactive struct `mut`:
  /// `_zo_state_get_struct(slot, words)` returns the address of
  /// the slot's cell. The value is handed to a `mut self` method as
  /// its receiver (and to field reads as the base), so the method
  /// mutates the cell in place. Mirrors how a struct local loads
  /// its stack-slot address rather than a value.
  ///
  /// The arguments are set after the caller-save spill: set before
  /// it, the reload would give X1 the argument in place of the
  /// value that lived there.
  fn emit_state_load_struct(&mut self, dst: Register, slot: u32, ty_id: TyId) {
    let words = self.struct_cell_words(ty_id);

    self.ensure_runtime_dylib_registered();
    self.emit_caller_save_spill();
    self.emit_mov_imm_64(X1, u64::from(words));
    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_bl(SYM_STATE_GET_STRUCT);
    self.emit_caller_save_reload();

    if dst != X0 {
      self.emitter.emit_mov_reg(dst, X0);
    }
  }

  /// Emit the write side of a reactive struct `mut`: copy the
  /// struct into the runtime's staging buffer, then have
  /// `_zo_state_set_struct(slot, words)` move it into the slot's
  /// cell.
  ///
  /// A struct value is the address of its words, and a nested
  /// struct field is the address of another block. Both usually
  /// point into the frame that built them, which is gone by the
  /// next event when that frame is a handler's. So every word is
  /// copied, and each nested field is pointed at the copy of its
  /// block inside the cell.
  fn emit_state_store_struct(
    &mut self,
    slot: u32,
    source: StructSource,
    ty_id: TyId,
  ) {
    let layout = self.struct_cell_layout(ty_id);
    let scratch = self.array_push_scratch_base;

    let words = self.struct_cell_words(ty_id);

    // The source address has to outlive the call. Its register
    // may be X0, which the call returns in, and X16 / X17 belong
    // to the linker's stubs during a `bl`.
    match source {
      StructSource::Register(reg) => self.emit_str_sp(reg, scratch),
      StructSource::Frame(offset) => {
        self.emit_add_sp_offset(X16, offset);
        self.emit_str_sp(X16, scratch);
      }
      StructSource::Spilled(offset) => {
        self.emit_ldr_sp(X16, offset);
        self.emit_str_sp(X16, scratch);
      }
    }

    self.ensure_runtime_dylib_registered();

    // First every word is read into the runtime's staging buffer.
    // The struct may be built from the cell's own content
    // (`p = P { left = p.right, right = p.left }`), so the cell
    // must not change before the last read.
    self.emit_caller_save_spill();
    self.emit_mov_imm_64(X0, u64::from(words));
    self.emit_extern_bl(SYM_STATE_STAGE_STRUCT);
    self.emit_ldr_sp(X17, scratch);

    self.emit_state_stage_steps(&layout.steps);

    // The reload comes after the copy: until it runs, the
    // caller-saved registers are free for a run to use.
    self.emit_caller_save_reload();

    // Then the runtime copies the staged words into the cell, and
    // each nested struct field is pointed at its block there.
    self.emit_caller_save_spill();
    self.emit_mov_imm_64(X1, u64::from(words));
    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_bl(SYM_STATE_SET_STRUCT);
    self.emit_caller_save_reload();

    self.emit_block_address_steps(X0, &layout.steps);
  }

  /// Run `steps` of a layout into the runtime's staging buffer.
  ///
  /// `X0` is the staging buffer, `X17` the source and `X16` the
  /// word in transit. Each leaf walks from the source again, so no
  /// register has to hold an inner block across the copy. The
  /// caller-saved registers are free here: a run uses `X13` to
  /// `X15`.
  fn emit_state_stage_steps(&mut self, steps: &[CopyStep]) {
    for step in steps {
      match step {
        CopyStep::Leaf { path, dst_word } => {
          self.emit_block_address(X17, path, X16);

          let staged = WordAddress {
            base: X0,
            offset: dst_word * STACK_SLOT_SIZE,
          };

          self.emit_str_at(X16, staged, X15);
        }
        CopyStep::Run {
          path,
          dst_word,
          words,
        } => {
          let source = self.emit_block_address(X17, path, X15);

          self.emit_add_offset(X14, X0, dst_word * STACK_SLOT_SIZE);
          self.emit_word_run_copy(WordRun {
            source,
            destination: X14,
            counter: X13,
            words: *words,
          });
        }
        CopyStep::Nested { .. } => {}
        // The tag is read into X15: a test of it against a large
        // tag goes through X16, and X17 holds the source.
        CopyStep::Variants {
          tag_path, cases, ..
        } => {
          self.emit_block_address(X17, tag_path, X15);
          self.emit_variant_dispatch(X15, cases, |codegen, steps| {
            codegen.emit_state_stage_steps(steps);
          });
        }
      }
    }
  }

  /// Size in words of the state cell of a struct of type `ty_id`.
  /// The store and the load both ask the runtime for this size: a
  /// larger one on a later call would grow the cell and move it
  /// from under the pointers compiled code holds. It covers the
  /// layout the store fills and the slots the frame budget counts
  /// for the same type, whichever is larger.
  fn struct_cell_words(&self, ty_id: TyId) -> u32 {
    let budgeted = self
      .type_view
      .and_then(|view| aggregate_words(ty_id, view.tys, view.ty_table))
      .unwrap_or(1);

    budgeted.max(self.struct_cell_layout(ty_id).words)
  }

  /// How a value of type `ty_id` is laid out when it is copied
  /// into contiguous words. Without type tables every type is one
  /// word.
  fn struct_cell_layout(&self, ty_id: TyId) -> AggregateLayout {
    match self.type_view {
      Some(view) => aggregate_layout(ty_id, view.tys, view.ty_table),
      None => AggregateLayout {
        steps: vec![CopyStep::Leaf {
          path: vec![0],
          dst_word: 0,
        }],
        words: 1,
      },
    }
  }

  /// Whether a value of type `ty_id` is the address of a block: a
  /// struct, a tuple or a fixed array.
  fn is_block(&self, ty_id: TyId) -> bool {
    self
      .type_view
      .is_some_and(|view| is_block_ty(ty_id, view.tys, view.ty_table))
  }

  /// Load into `into` the address `slot` holds: the block of a
  /// field or of an array element.
  fn emit_block_slot_load(&mut self, slot: BlockSlot, into: Register) {
    match slot {
      BlockSlot::Field { base, index } => {
        self.emit_ldr_at(into, base, index * STACK_SLOT_SIZE);
      }
      BlockSlot::Element { array, index } => {
        self.emitter.emit_lsl(into, index, ARRAY_ELEMENT_SHIFT);
        self.emitter.emit_add(into, array, into);
        self.emitter.emit_ldr(into, into, ARRAY_HEADER_SIZE as i16);
      }
    }
  }

  /// Copy the aggregate `source` points to over the one `slot`
  /// points to, word by word.
  ///
  /// An aggregate is the address of its words, and a nested one is
  /// the address of another block. Storing the address would make
  /// the destination share the value's storage, which is a dead
  /// frame as soon as the function that built the value returns,
  /// and another turn's value as soon as a loop comes round. So
  /// the destination keeps its own blocks, reached through its own
  /// pointers, and only the leaf words move.
  fn emit_block_store(&mut self, slot: BlockSlot, source: AggregateSource) {
    let layout = self.struct_cell_layout(source.ty_id);

    let store = BlockStore {
      slot,
      source: source.reg,
      room: None,
    };

    self.emit_block_store_steps(store, &layout.steps);
  }

  /// Run `steps` of a layout as an in-place store. `X16` and `X17`
  /// are overwritten.
  fn emit_block_store_steps(
    &mut self,
    store: BlockStore<'_>,
    steps: &[CopyStep],
  ) {
    for step in steps {
      match step {
        CopyStep::Leaf { path, dst_word } => {
          let Some((leaf, blocks)) = path.split_last() else {
            continue;
          };

          let destination = match store.room {
            Some(room) => room.stored(*dst_word),
            None => StoredWord {
              block: blocks,
              word: *leaf,
            },
          };

          // X16 walks the source down to the word, X17 walks the
          // destination down to the block that receives it.
          self.emit_block_address(store.source, path, X16);
          self.emit_block_slot_load(store.slot, X17);
          self.emit_block_address(X17, destination.block, X17);

          // The next word walks the destination from its slot
          // again, so a far store may leave its address in X17.
          let received = WordAddress {
            base: X17,
            offset: destination.word * STACK_SLOT_SIZE,
          };

          self.emit_str_at(X16, received, X17);
        }
        CopyStep::Run {
          path,
          dst_word,
          words,
        } => {
          let destination = match store.room {
            Some(room) => room.stored(*dst_word),
            None => StoredWord {
              block: path,
              word: 0,
            },
          };

          self.emit_block_store_run(
            store.slot,
            FieldRun {
              source: store.source,
              path,
              words: *words,
              destination,
            },
          );
        }
        // A field outside an enum keeps the block it points to.
        // One under an enum is pointed at its block once every
        // word of the variant has been read.
        CopyStep::Nested { .. } => {}
        CopyStep::Variants {
          tag_path,
          tag_word,
          cases,
        } => {
          let Some((_, enum_block)) = tag_path.split_last() else {
            continue;
          };

          // An enum under another one writes in the room of the
          // outer one, which the layout plans as one run of words.
          let room = store.room.unwrap_or(EnumRoom {
            block: enum_block,
            word: *tag_word,
          });

          let inner = BlockStore {
            room: Some(room),
            ..store
          };

          self.emit_block_address(store.source, tag_path, X16);
          self.emit_variant_dispatch(X16, cases, |codegen, steps| {
            codegen.emit_block_store_steps(inner, steps);
          });

          // The value may be the very aggregate it is stored to.
          // Its fields are then the ones just read through, so
          // they are pointed into the room last.
          self.emit_block_address(store.source, tag_path, X16);
          self.emit_variant_dispatch(X16, cases, |codegen, steps| {
            codegen.emit_block_store_addresses(inner.slot, room, steps);
          });
        }
      }
    }
  }

  /// Point each field of `steps` at its block in the room of the
  /// enum an in-place store is copying. The fields of an enum
  /// under it are pointed by that enum's own steps.
  fn emit_block_store_addresses(
    &mut self,
    slot: BlockSlot,
    room: EnumRoom<'_>,
    steps: &[CopyStep],
  ) {
    for step in steps {
      let CopyStep::Nested {
        field_word,
        block_word,
      } = step
      else {
        continue;
      };

      let field = room.stored(*field_word);
      let block = room.stored(*block_word);

      self.emit_block_slot_load(slot, X17);
      self.emit_block_address(X17, room.block, X17);
      self.emit_add_offset(X16, X17, block.word * STACK_SLOT_SIZE);

      let pointed = WordAddress {
        base: X17,
        offset: field.word * STACK_SLOT_SIZE,
      };

      self.emit_str_at(X16, pointed, X17);
    }
  }

  /// Copy a block of plain words of the value in `run.source` into
  /// the aggregate `slot` points to. `run.path` leads from the
  /// value to the block, `run.destination` from the aggregate to
  /// the first word written.
  ///
  /// The loop needs four registers and a store owns two, `X16`
  /// and `X17`. The other two are borrowed: saved in the frame's
  /// scratch words, then given back.
  fn emit_block_store_run(&mut self, slot: BlockSlot, run: FieldRun<'_>) {
    let FieldRun {
      source,
      path,
      words,
      destination,
    } = run;
    let scratch = self.array_push_scratch_base;

    let mut borrowed = FIELD_STORE_RUN_REGISTERS
      .into_iter()
      .filter(|register| !slot.reads(*register) && *register != source);

    let (Some(block), Some(counter)) = (borrowed.next(), borrowed.next())
    else {
      unreachable!("two of five registers differ from three others");
    };

    self.emit_str_sp(block, scratch);
    self.emit_str_sp(counter, scratch + STACK_SLOT_SIZE);

    let source = self.emit_block_address(source, path, block);

    self.emit_block_slot_load(slot, X17);
    self.emit_block_address(X17, destination.block, X17);

    if destination.word > 0 {
      self.emit_add_offset(X17, X17, destination.word * STACK_SLOT_SIZE);
    }

    self.emit_word_run_copy(WordRun {
      source,
      destination: X17,
      counter,
      words,
    });

    self.emit_ldr_sp(block, scratch);
    self.emit_ldr_sp(counter, scratch + STACK_SLOT_SIZE);
  }

  /// Emit `mov x1, value; mov w0, slot; bl _zo_state_arr_push` —
  /// the reactive `[]str` push. `value` is a zo `str` pointer
  /// (length-prefixed); the runtime copies its bytes onto
  /// `ARR_STATE[slot]` and marks the slot dirty so the list
  /// re-renders. Mirrors `emit_state_store`'s X1-first ordering.
  fn emit_state_arr_push(&mut self, slot: u32, value: Register) {
    self.ensure_runtime_dylib_registered();

    if value != X1 {
      self.emitter.emit_mov_reg(X1, value);
    }

    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(SYM_STATE_ARR_PUSH);
  }

  /// Push one struct row onto reactive list slot `slot`: a
  /// `row_begin`, one `row_field*` per struct field, then a
  /// `row_end`. Each field dispatches to its typed FFI — `str` passes
  /// the value pointer, `int`/`bool`/`char` the word in `x1`, `float`
  /// the bits in `d0` — and the runtime formats it. The live struct is
  /// one 8-byte slot per field; its pointer is spilled across the
  /// calls, which clobber the caller-saved bank.
  fn emit_state_arr_row_push(
    &mut self,
    slot: u32,
    struct_ptr: Register,
    elem_ty: TyId,
  ) {
    self.ensure_runtime_dylib_registered();

    let field_tys = self.struct_field_tys(elem_ty);

    let save = self.struct_base + self.next_struct_slot;
    self.next_struct_slot += STACK_SLOT_SIZE;
    self.emit_str_sp(struct_ptr, save);

    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(SYM_STATE_ARR_ROW_BEGIN);

    for (i, field_ty) in field_tys.iter().enumerate() {
      let off = i as u32 * STACK_SLOT_SIZE;
      let is_float =
        field_ty.0 >= FLOAT_TYPE_ID_MIN && field_ty.0 <= FLOAT_TYPE_ID_MAX;

      // Reload the spilled struct base (the calls clobber X16), then
      // read field `i` — one 8-byte slot each — into the argument
      // register the field's FFI expects.
      self.emit_ldr_sp(X16, save);

      if is_float {
        self.emit_ldr_fp_at(D0, X16, off);
      } else {
        self.emit_ldr_at(X1, X16, off);
      }

      let sym = match field_ty.0 {
        STR_TYPE_ID => SYM_STATE_ARR_ROW_FIELD,
        BOOL_TYPE_ID => SYM_STATE_ARR_ROW_FIELD_BOOL,
        CHAR_TYPE_ID => SYM_STATE_ARR_ROW_FIELD_CHAR,
        _ if is_float => SYM_STATE_ARR_ROW_FIELD_FLOAT,
        _ => SYM_STATE_ARR_ROW_FIELD_INT,
      };

      self.emitter.emit_mov_imm(X0, slot as u16);
      self.emit_extern_call(sym);
    }

    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(SYM_STATE_ARR_ROW_END);
  }

  /// Emit `mov x2, value; mov x1, index; mov w0, slot;
  /// bl _zo_state_arr_set` — the reactive `[]str` item write.
  /// Highest registers first so a later move never clobbers an
  /// argument already in place (`emit_state_store`'s rule).
  fn emit_state_arr_set(
    &mut self,
    slot: u32,
    index: Register,
    value: Register,
  ) {
    self.ensure_runtime_dylib_registered();

    // A crossed pair (index already in X2) would be clobbered by
    // the value move — stage it through X16 first.
    let index = if index == X2 {
      self.emitter.emit_mov_reg(X16, index);

      X16
    } else {
      index
    };

    if value != X2 {
      self.emitter.emit_mov_reg(X2, value);
    }

    if index != X1 {
      self.emitter.emit_mov_reg(X1, index);
    }

    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(SYM_STATE_ARR_SET);
  }

  /// Emit the reactive `todos[row].field` read, leaving the field's
  /// `i64` in `x0` (moved into `dst` when allocated). Scalar fields
  /// only — the captured key is `int`/`uint`/`bool`/`char`.
  fn emit_state_arr_row_field_get(
    &mut self,
    slot: u32,
    row_off: u32,
    field: u32,
    dst: Option<Register>,
  ) {
    self.ensure_runtime_dylib_registered();

    self.emitter.emit_mov_imm(X2, field as u16);
    self.emit_ldr_sp(X1, row_off);
    self.emitter.emit_mov_imm(X0, slot as u16);
    self.emit_extern_call(SYM_STATE_ARR_ROW_FIELD_GET);

    if let Some(dst_reg) = dst
      && dst_reg != X0
    {
      self.emitter.emit_mov_reg(dst_reg, X0);
    }
  }

  /// Emit the reactive `todos[row].field = value` write. Stages the
  /// value first (GP `x3`, or `d0` for a `float`) so the later arg
  /// moves can't clobber it, then calls the typed setter — which
  /// marks the slot dirty so the bound list re-renders.
  fn emit_state_arr_row_field_set(
    &mut self,
    slot: u32,
    row_off: u32,
    field: u32,
    value: ValueId,
    field_ty: TyId,
  ) {
    self.ensure_runtime_dylib_registered();

    let is_float =
      field_ty.0 >= FLOAT_TYPE_ID_MIN && field_ty.0 <= FLOAT_TYPE_ID_MAX;

    if is_float {
      let fp = self.alloc_fp_reg(value).unwrap_or(D0);

      if fp != D0 {
        self.emitter.emit_fmov_fp(D0, fp);
      }
    } else {
      let val_reg = self.alloc_reg(value).unwrap_or(X3);

      if val_reg != X3 {
        self.emitter.emit_mov_reg(X3, val_reg);
      }
    }

    self.emitter.emit_mov_imm(X2, field as u16);
    self.emit_ldr_sp(X1, row_off);
    self.emitter.emit_mov_imm(X0, slot as u16);

    let sym = match field_ty.0 {
      STR_TYPE_ID => SYM_STATE_ARR_ROW_FIELD_SET_STR,
      BOOL_TYPE_ID => SYM_STATE_ARR_ROW_FIELD_SET_BOOL,
      CHAR_TYPE_ID => SYM_STATE_ARR_ROW_FIELD_SET_CHAR,
      _ if is_float => SYM_STATE_ARR_ROW_FIELD_SET_FLOAT,
      _ => SYM_STATE_ARR_ROW_FIELD_SET_INT,
    };

    self.emit_extern_call(sym);
  }

  /// The reactive slot id for `sym`, minting a fresh one (the
  /// next free index) when the symbol isn't bound yet. Slots
  /// share one id space across scalar, string, and array state —
  /// the runtime's `STATE` / `STR_STATE` / `ARR_STATE` are all
  /// indexed by the same slot id.
  fn reactive_slot_for(&mut self, sym: Symbol) -> u32 {
    if let Some(&slot) = self.reactive_slots.get(&sym) {
      slot
    } else {
      let slot = self.reactive_slots.len() as u32;

      self.reactive_slots.insert(sym, slot);
      slot
    }
  }

  /// The store backing reactive list slot `sym` — the single decision
  /// point mapping element kind to FFI symbols (see [`ReactiveStore`]).
  fn reactive_store(&self, sym: &Symbol) -> ReactiveStore {
    if self.reactive_row_slots.contains(sym) {
      ReactiveStore::Rows
    } else {
      ReactiveStore::Strs
    }
  }

  /// Generate a complete "Hello, World" executable.
  // TODO: move this to common.rs in tests folder.
  pub fn generate_hello_world() -> Vec<u8> {
    let mut emitter = ARM64Emitter::new();
    let hello_str = b"Hello, World!\n";

    emitter.emit_mov_imm(X16, SYS_WRITE);
    emitter.emit_mov_imm(X0, FD_STDOUT);

    emitter.emit_adr(X1, HELLO_STR_OFFSET);
    emitter.emit_mov_imm(X2, HELLO_STR_LEN);
    emitter.emit_svc(0);

    emitter.emit_mov_imm(X16, SYS_EXIT);
    emitter.emit_mov_imm(X0, 0);
    emitter.emit_svc(0);

    let mut code = emitter.code();
    code.extend_from_slice(hello_str);

    let mut macho = MachO::new();
    macho.add_code(code);
    macho.add_data(Vec::new());
    macho.add_pagezero_segment();
    macho.add_text_segment();
    macho.add_data_segment();
    macho.add_function_symbol("_main", 1, TEXT_SECTION_BASE, false);
    macho.add_dylinker();
    macho.add_dylib("/usr/lib/libSystem.B.dylib");
    macho.add_uuid();
    macho.add_build_version();
    macho.add_source_version();
    macho.add_main(CODE_OFFSET as u64);
    macho.add_dyld_info();
    macho.finish()
  }

  /// Generate a complete "Hello, World" executable with
  /// code signature.
  // TODO: move this to common.rs in tests folder.
  pub fn generate_hello_world_signed() -> Vec<u8> {
    let mut emitter = ARM64Emitter::new();
    let hello_str = b"Hello, World!\n";

    emitter.emit_mov_imm(X16, SYS_WRITE);
    emitter.emit_mov_imm(X0, FD_STDOUT);

    emitter.emit_adr(X1, HELLO_STR_OFFSET);
    emitter.emit_mov_imm(X2, HELLO_STR_LEN);
    emitter.emit_svc(0);

    emitter.emit_mov_imm(X16, SYS_EXIT);
    emitter.emit_mov_imm(X0, 0);
    emitter.emit_svc(0);

    let mut code = emitter.code();
    code.extend_from_slice(hello_str);

    let code_len = code.len();

    let mut macho = MachO::new();
    macho.add_code(code);
    macho.add_data(Vec::new());
    macho.add_pagezero_segment();
    macho.add_text_segment();
    macho.add_data_segment();
    macho.add_function_symbol("_main", 1, TEXT_SECTION_BASE, false);

    macho.add_source_file_info("hello_world.zo", "/tmp/zo");
    macho.add_compiler_info("zo v0.1.0", 2);
    macho.add_function_brackets("_main", 1, TEXT_SECTION_BASE, code_len as u64);
    macho.add_source_line(1, TEXT_SECTION_BASE);

    let mut frame_entry =
      DebugFrameEntry::new(TEXT_SECTION_BASE, code_len as u64);

    frame_entry.add_def_cfa(CFA_FP_REG, 0);
    frame_entry.add_nop();
    macho.add_debug_frame_entry(frame_entry);

    macho.add_dylinker();
    macho.add_dylib("/usr/lib/libSystem.B.dylib");
    macho.add_uuid();
    macho.add_build_version();
    macho.add_source_version();
    macho.add_main(CODE_OFFSET as u64);
    macho.add_dyld_info();
    macho.finish_with_signature()
  }
}

impl<'a> zo_codegen_backend::Backend for ARM64Gen<'a> {
  fn generate(&mut self, sir: &Sir) -> Artifact {
    self.generate(sir)
  }
}
