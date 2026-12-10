//! Platform-agnostic ABI + reactive plumbing for AOT-compiled
//! zo programs.
//!
//! Every UI backend (eframe on desktop, UIKit on iOS, Android
//! views) shares this layer: the `ZoRuntimeContext` the compiled
//! exe passes in, the reactive `_zo_state_*` buffer the closures
//! mutate, the postcard template decode, the `TextBinding`
//! refresh, and the `EventRegistry` builder. Only the final
//! "draw the commands + run the event loop" step is
//! platform-specific, so each backend's `zo_run_native` decodes
//! and builds the registry through here, then drives its own UI.

use crate::reactive::{
  BindingGraph, BindingRef, DirtyCommands, DirtySet, ListEdit, RefreshTarget,
  SelectedBindings, reconcile_list, refresh_dirty,
};
use crate::render::{EventHandler, EventRegistry};

use zo_ui_protocol::closure_box;
use zo_ui_protocol::codec::{self, CodecError};
use zo_ui_protocol::{
  Attr, ConditionalPayload, LIST_ITEM_SENTINEL, SlotKind, UiCommand,
};

use std::cell::RefCell;
use std::collections::HashSet;
use std::slice;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The global reactive state, one `Vec<i64>` per program.
static STATE: OnceLock<Mutex<Vec<i64>>> = OnceLock::new();

/// The string-typed reactive state.
static STR_STATE: OnceLock<Mutex<Vec<Vec<u8>>>> = OnceLock::new();

/// Per string slot, whether compiled code holds a pointer into the
/// slot's current buffer. `zo_state_get_str` hands out the buffer
/// itself, and a zo `str` has no owner: it may sit in a local, a
/// struct cell or a captured value for as long as the program
/// runs. So a buffer that was handed out is never freed. One that
/// only the runtime read is freed when it is replaced.
static STR_LENT: Mutex<Vec<bool>> = Mutex::new(Vec::new());

/// The array-typed reactive state — one `Vec<String>` per slot,
/// backing a `mut []str` reactive list. Slots share one id space
/// with the scalar stores; a slot is only ever one kind.
static ARR_STATE: OnceLock<Mutex<Vec<Vec<String>>>> = OnceLock::new();

/// The struct-typed reactive state: one cell of 8-byte words per
/// slot, holding a struct's fields and, after them, the fields of
/// each nested struct. Compiled code fills a cell in place and
/// keeps pointers into it, so a cell is sized once and its buffer
/// never moves afterwards. Shares the one id space; a slot is only
/// ever one kind.
static STRUCT_STATE: OnceLock<Mutex<Vec<Vec<u64>>>> = OnceLock::new();

/// One typed field of a reactive struct row. Stored typed, not
/// stringified, so the list formats it on demand and a per-row event
/// can hand it to its handler.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldVal {
  /// An `int` / `uint` field.
  Int(i64),
  /// A `str` field.
  Str(String),
  /// A `bool` field.
  Bool(bool),
  /// A `float` field.
  Float(f64),
  /// A `char` field.
  Char(char),
}

impl FieldVal {
  /// Format the field as the text replacing its `{item.field}`
  /// placeholder.
  pub fn display(&self) -> String {
    match self {
      FieldVal::Int(value) => value.to_string(),
      FieldVal::Str(text) => text.clone(),
      FieldVal::Bool(flag) => flag.to_string(),
      FieldVal::Float(value) => value.to_string(),
      FieldVal::Char(value) => value.to_string(),
    }
  }

  /// The field as an `i64` event argument. `str` is not a scalar, so
  /// it yields 0.
  pub fn as_i64(&self) -> i64 {
    match self {
      FieldVal::Int(value) => *value,
      FieldVal::Bool(flag) => *flag as i64,
      FieldVal::Char(value) => *value as i64,
      FieldVal::Float(value) => *value as i64,
      FieldVal::Str(_) => 0,
    }
  }
}

/// The struct-row reactive state — one `Vec<Vec<FieldVal>>` per slot
/// (rows × typed fields), backing a `mut []Struct` reactive list.
/// Shares the one id space; a slot is only ever one kind.
static ARR_ROWS_STATE: OnceLock<Mutex<Vec<Vec<Vec<FieldVal>>>>> =
  OnceLock::new();

/// Slots written since the last drain, so the runtime refreshes only
/// the bindings that changed. `drain_dirty` empties it.
static DIRTY: OnceLock<Mutex<DirtySet>> = OnceLock::new();

/// Flag bit marking a `u32` widget id as a per-row list control. A
/// top-level id is a small dense counter below this bit, so the two
/// id spaces never overlap.
pub const LIST_WIDGET_FLAG: u32 = 0x8000_0000;

/// Row bits in the low end of a per-row widget id — 65 536 rows per
/// list.
const LIST_ROW_BITS: u32 = 16;

/// Bits for the position of an event among those of one row — 32
/// controls per row.
const LIST_EVENT_BITS: u32 = 5;

/// Bits for the position of a list among the lists of the template —
/// 1 024 lists.
const LIST_ORDINAL_BITS: u32 = 10;

// The three fields fill every bit below the flag. A width changed
// on its own would push the list into the flag or leave ids that
// collide.
const _: () = assert!(
  LIST_ROW_BITS + LIST_EVENT_BITS + LIST_ORDINAL_BITS
    == LIST_WIDGET_FLAG.trailing_zeros()
);

/// Mask selecting the row out of a per-row widget id.
const LIST_ROW_MASK: u32 = (1 << LIST_ROW_BITS) - 1;

/// What a per-row widget id names: one control of one row of one
/// list.
#[derive(Clone, Copy)]
pub struct ListWidget {
  /// Position of the list among the lists of the template. The
  /// state slot is not used: two lists over one array share it, and
  /// slots are not bounded by the field's width.
  pub list: u32,
  /// Position of the event among those of the row.
  pub event: u32,
  /// Row of the list.
  pub row: usize,
}

/// Pack a per-row widget id: `flag | list | event | row`. Every
/// control of every row of every list gets a distinct `u32`. A
/// field past its width keeps its low bits, so an id past the
/// limits aliases another one and never loses the flag.
pub fn encode_list_widget(widget: ListWidget) -> u32 {
  let list = widget.list & ((1 << LIST_ORDINAL_BITS) - 1);
  let event = widget.event & ((1 << LIST_EVENT_BITS) - 1);
  let row = widget.row as u32 & LIST_ROW_MASK;

  LIST_WIDGET_FLAG
    | (list << (LIST_EVENT_BITS + LIST_ROW_BITS))
    | (event << LIST_ROW_BITS)
    | row
}

/// The row carried by a per-row widget id, or `-1` for a top-level
/// control.
pub fn decode_row(widget_id: u32) -> i64 {
  if widget_id & LIST_WIDGET_FLAG != 0 {
    (widget_id & LIST_ROW_MASK) as i64
  } else {
    -1
  }
}

/// The row a widget id written as text carries, or `-1` for a
/// top-level control and for an id that is not a number. Every
/// platform reads the id back from its own widget as text, and
/// seeds [`set_event_row`] with this before it dispatches.
pub fn event_row_of_widget(widget_id: &str) -> i64 {
  widget_id.parse::<u32>().map_or(-1, decode_row)
}

/// The list row currently dispatching, or `-1` outside a per-row
/// event. Dispatch is synchronous on the UI thread, so a relaxed
/// atomic suffices.
static CURRENT_EVENT_ROW: AtomicI64 = AtomicI64::new(-1);

/// Record the row about to dispatch, or `-1` for a non-row event.
pub fn set_event_row(row: i64) {
  CURRENT_EVENT_ROW.store(row, Ordering::Relaxed);
}

/// The list row currently dispatching, or `-1` outside a per-row
/// event.
#[unsafe(no_mangle)]
pub extern "C" fn zo_event_row() -> i64 {
  CURRENT_EVENT_ROW.load(Ordering::Relaxed)
}

fn state() -> &'static Mutex<Vec<i64>> {
  STATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn str_state() -> &'static Mutex<Vec<Vec<u8>>> {
  STR_STATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn arr_state() -> &'static Mutex<Vec<Vec<String>>> {
  ARR_STATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn struct_state() -> &'static Mutex<Vec<Vec<u64>>> {
  STRUCT_STATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn arr_rows_state() -> &'static Mutex<Vec<Vec<Vec<FieldVal>>>> {
  ARR_ROWS_STATE.get_or_init(|| Mutex::new(Vec::new()))
}

fn dirty() -> &'static Mutex<DirtySet> {
  DIRTY.get_or_init(|| Mutex::new(DirtySet::default()))
}

/// Append every slot written since the last call to `into`
/// (ascending), then clear the dirty set. `into` is the
/// caller's reused scratch buffer — no allocation on the event
/// path.
pub fn drain_dirty(into: &mut Vec<u32>) {
  dirty()
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .drain_into(into);
}

/// Encode `bytes` into `[len: u64][bytes][null]` layout — mirrors
/// `Insn::ConstString` so the result is a drop-in replacement for a static
/// string literal.
fn encode_length_prefixed(bytes: &[u8]) -> Vec<u8> {
  let len = bytes.len() as u64;
  let mut buf = Vec::with_capacity(8 + bytes.len() + 1);

  buf.extend_from_slice(&len.to_le_bytes());
  buf.extend_from_slice(bytes);
  buf.push(0);
  buf
}

/// Read the length-prefix at `ptr` and return the borrowed
/// bytes (without the trailing nul). Caller guarantees
/// `ptr` points to a `[len: u64][bytes][null]` buffer.
unsafe fn read_length_prefixed(ptr: *const u8) -> &'static [u8] {
  let len = unsafe { (ptr as *const u64).read_unaligned() } as usize;

  unsafe { slice::from_raw_parts(ptr.add(8), len) }
}

/// One reactive text binding: replace `commands[cmd_idx]`
/// (a `Text`) with the rendered form of state slot `slot_id`.
/// `slot_kind` (a [`SlotKind`] wire tag) selects the cell's
/// interpretation: `0` reads `STATE[slot_id]` as an integer,
/// `1` reads `STR_STATE[slot_id]`, `2` reads `STATE[slot_id]`
/// back as an `f64` bit pattern. `_pad` keeps the record
/// 16-byte-aligned.
#[repr(C)]
pub struct TextBinding {
  pub cmd_idx: u32,
  pub slot_id: u32,
  pub slot_kind: u32,
  pub _pad: u32,
}

/// One reactive list binding in the AOT context. The placeholder
/// `commands[cmd_idx]` is replaced by the rendered elements of
/// reactive array slot `items_slot`, each emitted by walking the
/// per-item recipe at `[recipe_ptr, recipe_ptr + recipe_len)` — a
/// postcard `Vec<UiCommand>` whose item value is a sentinel
/// `Text` (`LIST_ITEM_SENTINEL`). Field order + sizes are ABI:
/// `cmd_idx`@0, `items_slot`@4, `recipe_ptr`@8, `recipe_len`@16
/// (24 bytes, 8-aligned).
#[repr(C)]
pub struct ListBindingAbi {
  pub cmd_idx: u32,
  pub items_slot: u32,
  pub recipe_ptr: *const u8,
  pub recipe_len: usize,
}

/// One tier-2 conditional region in the AOT context. The inline
/// region `[cmd_idx, cmd_idx + len)` of the base template holds
/// the initially-active branch; the blob at
/// `(payload_ptr, payload_len)` is a postcard
/// [`ConditionalPayload`]. Field order + sizes are ABI:
/// `cmd_idx`@0, `len`@4, `slot`@8, `_pad`@12, `payload_ptr`@16,
/// `payload_len`@24 (32 bytes, 8-aligned).
#[repr(C)]
pub struct ConditionalBindingAbi {
  pub cmd_idx: u32,
  pub len: u32,
  pub slot: u32,
  pub _pad: u32,
  pub payload_ptr: *const u8,
  pub payload_len: usize,
}

/// One reactive computed `{expr}` binding (`<p>{n * 2}</p>`). The
/// runtime invokes `code_ptr` — the bare, no-capture `__interp_N`
/// recompute closure (`extern "C" fn() -> i64`) — takes the returned
/// length-prefixed `str`, and sets `commands[cmd_idx]`'s `Text`. The
/// blob at `(deps_ptr, deps_len)` is a postcard `Vec<u32>` of the
/// state slots the closure reads, so the dirty path re-fires only
/// when one of them changes. Field order + sizes are ABI: `cmd_idx`@0,
/// `_pad`@4, `code_ptr`@8, `deps_ptr`@16, `deps_len`@24 (32 bytes).
#[repr(C)]
pub struct ComputedBindingAbi {
  pub cmd_idx: u32,
  pub _pad: u32,
  pub code_ptr: *const (),
  pub deps_ptr: *const u8,
  pub deps_len: usize,
}

/// One reactive attribute binding (`<input value={input_val}>`,
/// `<progress max={duration}>`). The runtime re-applies
/// `commands[cmd_idx].attrs[attr_idx]`'s value from state slot
/// `slot` via `UiCommand::set_attr`, so a program-side
/// `input_val = ""` clears the input. `slot_kind` (a [`SlotKind`]
/// wire tag) selects the cell's interpretation, exactly as in
/// [`TextBinding`]: `0` integer, `1` string, `2` `f64` bits.
/// Field order + sizes are ABI: `cmd_idx`@0, `attr_idx`@4,
/// `slot`@8, `slot_kind`@12 (16 bytes).
#[repr(C)]
pub struct AttrBindingAbi {
  pub cmd_idx: u32,
  pub attr_idx: u32,
  pub slot: u32,
  pub slot_kind: u32,
}

/// AOT entry-point context. Built in the compiled exe's
/// stack frame by codegen and passed by reference to
///
/// @note — append-only: new fields go at the END, and any shape
/// change needs a `just build_runtime` so the staged flavors match
/// this compiler — `zo build` refuses an untagged (pre-guard)
/// runtime rather than silently dropping behavior.
/// `_zo_run_native` at startup.
///
/// Field order is part of the ABI. Optional callback /
/// pointer fields stay null when the program doesn't use
/// the matching feature. New fields may be appended
/// without breaking compiled binaries.
///
/// Reactive state lives **inside the runtime** (a global
/// `Vec<i64>` allocated by `zo_state_init`). Closures
/// mutate it through `zo_state_get` / `zo_state_set` FFI
/// calls — so the context only needs to know about the
/// per-program text-binding map; the state pointer never
/// crosses the ABI.
#[repr(C)]
pub struct ZoRuntimeContext {
  /// Pointer to postcard-encoded `Vec<UiCommand>` (in the
  /// exe's rodata).
  pub template_ptr: *const u8,
  /// Length in bytes of the template payload.
  pub template_len: usize,
  /// Called when a UI event fires. Null = static template
  /// (events silently ignored). `value_ptr` carries the
  /// payload as a zo-format length-prefixed string for
  /// text-bearing events (`@input`/`@change`/`@submit`),
  /// null for click. The pointer is valid for the call
  /// only; persist via `zo_state_set_str` (which copies).
  pub handle_event: Option<
    unsafe extern "C" fn(widget_id: u32, event_kind: u32, value_ptr: *const u8),
  >,
  /// Pointer to an array of `TextBinding` records that
  /// tell the runtime which `commands[cmd_idx]` to refresh
  /// from which `state[slot_id]`. Null = no reactive
  /// bindings (display never updates).
  pub text_bindings_ptr: *const TextBinding,
  /// Number of `TextBinding`s at `text_bindings_ptr`.
  pub text_bindings_count: usize,
  /// Pointer to an array of `ListBindingAbi` records — the
  /// reactive `<X>{arr.map(...)}</X>` lists. Null / count 0 = no
  /// list bindings. Appended after the text fields, so an older
  /// binary that doesn't set them is safe **only** while the
  /// runtime never reads them; `_zo_run_native` reads them
  /// solely when the program ships list bindings.
  pub list_bindings_ptr: *const ListBindingAbi,
  /// Number of `ListBindingAbi`s at `list_bindings_ptr`.
  pub list_bindings_count: usize,
  /// Pointer to an array of `AttrBindingAbi` records — reactive
  /// element attributes (`value={input_val}`). Null / count 0 =
  /// none. Read only when the program ships attr bindings.
  pub attr_bindings_ptr: *const AttrBindingAbi,
  /// Number of `AttrBindingAbi`s at `attr_bindings_ptr`.
  pub attr_bindings_count: usize,
  /// Pointer to an array of `ConditionalBindingAbi` records —
  /// tier-2 `{when flag ? … : …}` regions. Null / count 0 = none.
  pub conditional_bindings_ptr: *const ConditionalBindingAbi,
  /// Number of `ConditionalBindingAbi`s at
  /// `conditional_bindings_ptr`.
  pub conditional_bindings_count: usize,
  /// Pointer to an array of `ComputedBindingAbi` records —
  /// reactive `{expr}` text (`<p>{n * 2}</p>`). Null / count 0 =
  /// none. Read only when the program ships computed bindings.
  pub computed_bindings_ptr: *const ComputedBindingAbi,
  /// Number of `ComputedBindingAbi`s at `computed_bindings_ptr`.
  pub computed_bindings_count: usize,
}

/// Wrapper that lets the binding table pointer cross to the UI
/// thread. The exe's stack outlives the runtime call, so the
/// pointer stays valid for the whole runtime lifetime; the
/// runtime promises not to retain it past the call.
///
/// Only the two types the runtime wraps are `Send + Sync` through
/// it. A blanket `impl<T>` would let any `T` cross threads, `Rc`
/// and `RefCell` included.
#[derive(Clone, Copy)]
pub struct SendPtr<T>(pub T);

/// The compiled dispatcher a zo executable hands the runtime.
type Dispatch = unsafe extern "C" fn(u32, u32, *const u8);

// SAFETY: the table is read-only data in the executable, never
// written after the runtime starts.
unsafe impl Send for SendPtr<*const TextBinding> {}
// SAFETY: as above.
unsafe impl Sync for SendPtr<*const TextBinding> {}
// SAFETY: a function pointer is `Send + Sync` itself. It is
// spelled out because an explicit impl for one instantiation
// turns off the automatic one for every other.
unsafe impl Send for SendPtr<Dispatch> {}
// SAFETY: as above.
unsafe impl Sync for SendPtr<Dispatch> {}

/// Decode the context's embedded template payload into a
/// command vec. Extracted so unit tests can exercise the
/// decode path without launching a UI runtime.
///
/// # Safety
///
/// The `(template_ptr, template_len)` pair must describe a
/// valid postcard-encoded `Vec<UiCommand>` byte range owned
/// by the caller for the duration of this call.
pub unsafe fn decode_template(
  ctx: &ZoRuntimeContext,
) -> Result<Vec<UiCommand>, CodecError> {
  let bytes =
    unsafe { slice::from_raw_parts(ctx.template_ptr, ctx.template_len) };

  codec::decode(bytes)
}

/// Resize the global state buffers to `count` slots
/// (idempotent, grow-only). `STR_STATE` is sized in
/// lockstep so an early `zo_state_get_str` returns a
/// valid empty-string pointer rather than crashing.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_init(count: u32) {
  let mut state = state().lock().unwrap_or_else(|e| e.into_inner());

  if state.len() < count as usize {
    state.resize(count as usize, 0);
  }

  let mut str_state = str_state().lock().unwrap_or_else(|e| e.into_inner());

  if str_state.len() < count as usize {
    str_state.resize_with(count as usize, || encode_length_prefixed(b""));
  }

  let mut arr_state = arr_state().lock().unwrap_or_else(|e| e.into_inner());

  if arr_state.len() < count as usize {
    arr_state.resize_with(count as usize, Vec::new);
  }

  let mut struct_state =
    struct_state().lock().unwrap_or_else(|e| e.into_inner());

  if struct_state.len() < count as usize {
    struct_state.resize_with(count as usize, Vec::new);
  }

  let mut arr_rows_state =
    arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  if arr_rows_state.len() < count as usize {
    arr_rows_state.resize_with(count as usize, Vec::new);
  }

  // Size the dirty set in lockstep (grow-only) so every
  // declared slot has a bit before the first write.
  dirty()
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .ensure(count as usize);
}

/// Read state slot `slot`. Returns 0 for out-of-range
/// slots (defensive — codegen should never emit a get
/// outside the `init`-declared range, but a stale binary
/// against a newer runtime should fail soft, not crash).
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_get(slot: u32) -> i64 {
  let state = state().lock().unwrap_or_else(|e| e.into_inner());

  state.get(slot as usize).copied().unwrap_or(0)
}

/// Write `value` into state slot `slot`. Out-of-range
/// writes are silently dropped (same defensive rationale
/// as `zo_state_get`).
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_set(slot: u32, value: i64) {
  {
    let mut state = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = state.get_mut(slot as usize) else {
      return;
    };

    *s = value;
  }

  // Mark dirty only after a successful write — a dropped
  // out-of-range write changes nothing, so it stays clean.
  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Copy the length-prefixed string at `ptr` into the
/// reactive string slot. The closure body (or main's
/// initialiser) passes the zo-internal `str` pointer
/// directly — the runtime owns the resulting bytes so
/// the buffer stays valid past the closure's frame.
///
/// # Safety
///
/// `ptr` must be either null (silently treated as the
/// empty string) or a zo-format length-prefixed string
/// pointer (`[len: u64][bytes][null]`) that lives for
/// the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_state_set_str(slot: u32, ptr: *const u8) {
  let bytes: &[u8] = if ptr.is_null() {
    b""
  } else {
    unsafe { read_length_prefixed(ptr) }
  };

  let encoded = encode_length_prefixed(bytes);

  {
    let mut str_state = str_state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot_buf) = str_state.get_mut(slot as usize) else {
      return;
    };

    let replaced = std::mem::replace(slot_buf, encoded);
    let mut lent = STR_LENT.lock().unwrap_or_else(|e| e.into_inner());

    // Compiled code may still read the replaced buffer: leave it
    // allocated. The new buffer has not been handed out yet.
    if lent.get(slot as usize).copied().unwrap_or(false) {
      std::mem::forget(replaced);
      lent[slot as usize] = false;
    }
  }

  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Return a pointer to `slot`'s length-prefixed bytes, valid for
/// the rest of the program: the slot is recorded as lent, so a
/// later `zo_state_set_str` leaves this buffer allocated.
/// Out-of-range reads return a static empty buffer (never null) so
/// codegen can dereference unconditionally.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_get_str(slot: u32) -> *const u8 {
  // Matches `encode_length_prefixed(b"")` byte-for-byte;
  // `empty_static_matches_encoded_empty` enforces lockstep.
  static EMPTY: [u8; 9] = [0, 0, 0, 0, 0, 0, 0, 0, 0];

  let str_state = str_state().lock().unwrap_or_else(|e| e.into_inner());

  let Some(buf) = str_state.get(slot as usize) else {
    return EMPTY.as_ptr();
  };

  let mut lent = STR_LENT.lock().unwrap_or_else(|e| e.into_inner());
  let index = slot as usize;

  if lent.len() <= index {
    lent.resize(index + 1, false);
  }

  lent[index] = true;

  buf.as_ptr()
}

/// The cell of struct slot `slot`, grown to at least `words` zeroed
/// words. The store grows too when `slot` is past it, so the
/// result is always writable and large enough for the struct.
fn struct_cell(state: &mut Vec<Vec<u64>>, slot: u32, words: u64) -> *mut u64 {
  let index = slot as usize;
  let words = usize::try_from(words).unwrap_or(usize::MAX);

  if state.len() <= index {
    state.resize_with(index + 1, Vec::new);
  }

  let cell = &mut state[index];

  // Only the first sizing reallocates: a struct type has one
  // size, so later calls ask for the same count and the buffer
  // stays where compiled code already points.
  if cell.len() < words {
    cell.resize(words, 0);
  }

  cell.as_mut_ptr()
}

thread_local! {
  // Words of a struct on their way into a cell. Compiled code
  // reads the whole struct into here before any word of the cell
  // changes, because the struct being stored may be built from the
  // cell's own content (`p = P { left = p.right, right = p.left }`).
  static STRUCT_STAGING: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Return a staging buffer of `words` zeroed words for the struct
/// about to be stored. It is valid until this thread's next call.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_stage_struct(words: u64) -> *mut u64 {
  let words = usize::try_from(words).unwrap_or(usize::MAX);

  STRUCT_STAGING.with(|staging| {
    let mut staging = staging.borrow_mut();

    staging.clear();
    staging.resize(words, 0);
    staging.as_mut_ptr()
  })
}

/// Copy the staged words to `cell`, which holds at least as many.
fn commit_staged_struct(cell: *mut u64) {
  STRUCT_STAGING.with(|staging| {
    let staging = staging.borrow();

    // SAFETY: the caller sized `cell` for the staged struct, and
    // the staging buffer is this thread's own.
    unsafe {
      std::ptr::copy_nonoverlapping(staging.as_ptr(), cell, staging.len());
    }
  });
}

/// Size struct slot `slot` for a struct of `words` words, copy the
/// staged struct into it, mark it dirty, and return its cell.
/// Compiled code then points each nested struct field at its block
/// inside the cell.
///
/// The cell is overwritten in place. Replacing its buffer would
/// leave every `mut self` receiver and every alias of the struct
/// pointing at freed memory.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_set_struct(slot: u32, words: u64) -> *mut u64 {
  let cell = {
    let mut struct_state =
      struct_state().lock().unwrap_or_else(|e| e.into_inner());

    struct_cell(&mut struct_state, slot, words)
  };

  commit_staged_struct(cell);
  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);

  cell
}

/// Return the cell of struct slot `slot`, sized for a struct of
/// `words` words. A `mut self` method or a field assignment
/// mutates the struct through this pointer and the next event sees
/// the result. A slot that was never seeded reads as zeros and is
/// writable; its nested struct fields are null until a store fills
/// them.
///
/// The slot is marked dirty: the caller holds a pointer it may
/// write through, and nothing else tells the runtime that it did.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_get_struct(slot: u32, words: u64) -> *mut u64 {
  let cell = {
    let mut struct_state =
      struct_state().lock().unwrap_or_else(|e| e.into_inner());

    struct_cell(&mut struct_state, slot, words)
  };

  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);

  cell
}

/// Push the length-prefixed string at `ptr` onto array slot `slot`
/// and mark it dirty. The runtime copies the bytes, so they outlive
/// the closure frame; the dirty mark drives the list re-render.
///
/// # Safety
///
/// `ptr` must be null (treated as the empty string) or a
/// zo-format length-prefixed string pointer (`[len: u64][bytes]
/// [null]`) that lives for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_state_arr_push(slot: u32, ptr: *const u8) {
  let bytes: &[u8] = if ptr.is_null() {
    b""
  } else {
    unsafe { read_length_prefixed(ptr) }
  };
  let item = String::from_utf8_lossy(bytes).into_owned();

  {
    let mut arr_state = arr_state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot_vec) = arr_state.get_mut(slot as usize) else {
      return;
    };

    slot_vec.push(item);
  }

  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Assign one item of a reactive `[]str` slot in place — `todos[i] =
/// v`. An out-of-range index or slot is a no-op (no panic across the
/// FFI boundary). Marks the slot dirty so the list re-renders.
///
/// # Safety
///
/// `ptr` must be null or point at a valid length-prefixed string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_state_arr_set(
  slot: u32,
  index: u64,
  ptr: *const u8,
) {
  let bytes: &[u8] = if ptr.is_null() {
    b""
  } else {
    unsafe { read_length_prefixed(ptr) }
  };
  let item = String::from_utf8_lossy(bytes).into_owned();

  {
    let mut arr_state = arr_state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot_vec) = arr_state.get_mut(slot as usize) else {
      return;
    };
    let Some(entry) = slot_vec.get_mut(index as usize) else {
      return;
    };

    *entry = item;
  }

  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Remove the element at `index` from array slot `slot` — the
/// reactive `xs.remove(i)` for a `[]str` list (the string-store
/// counterpart of `zo_state_arr_row_remove`). An out-of-range index
/// or slot is a no-op and does NOT dirty the slot. Marks the slot
/// dirty only on a real removal so the list re-renders.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_remove(slot: u32, index: u64) {
  {
    let mut arr_state = arr_state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot_vec) = arr_state.get_mut(slot as usize) else {
      return;
    };

    if (index as usize) >= slot_vec.len() {
      return;
    }

    slot_vec.remove(index as usize);
  }

  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Number of elements in array slot `slot` (0 for an unset /
/// out-of-range slot). The reactive `todos.len` read.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_len(slot: u32) -> u64 {
  let arr_state = arr_state().lock().unwrap_or_else(|e| e.into_inner());

  arr_state.get(slot as usize).map_or(0, |v| v.len() as u64)
}

/// Snapshot the items of array slot `slot` for the list
/// re-render — cloned so the renderer never holds the
/// `ARR_STATE` lock while it walks the recipe. Empty for an
/// unset / out-of-range slot.
pub fn arr_slot_items(slot: u32) -> Vec<String> {
  let arr_state = arr_state().lock().unwrap_or_else(|e| e.into_inner());

  arr_state.get(slot as usize).cloned().unwrap_or_default()
}

/// Begin a new struct row on row-slot `slot`. Codegen emits this,
/// then one `zo_state_arr_row_field` per field, then
/// `zo_state_arr_row_end` — the `mut []Struct` analogue of
/// `zo_state_arr_push`. Out-of-range slots no-op.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_begin(slot: u32) {
  let mut rows = arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  if let Some(slot_rows) = rows.get_mut(slot as usize) {
    slot_rows.push(Vec::new());
  }
}

/// Append one stringified field to the current row on slot `slot`.
/// `ptr` is a length-prefixed string (already formatted by codegen);
/// the bytes are copied so the row outlives the push.
///
/// # Safety
///
/// `ptr` must be null (empty field) or a valid length-prefixed
/// string pointer that lives for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_state_arr_row_field(slot: u32, ptr: *const u8) {
  let bytes: &[u8] = if ptr.is_null() {
    b""
  } else {
    unsafe { read_length_prefixed(ptr) }
  };

  push_row_field(
    slot,
    FieldVal::Str(String::from_utf8_lossy(bytes).into_owned()),
  );
}

/// Append an `int` field to the current row.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_int(slot: u32, value: i64) {
  push_row_field(slot, FieldVal::Int(value));
}

/// Append a `bool` field to the current row.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_bool(slot: u32, value: i64) {
  push_row_field(slot, FieldVal::Bool(value != 0));
}

/// Append a `float` field to the current row.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_float(slot: u32, value: f64) {
  push_row_field(slot, FieldVal::Float(value));
}

/// Append a `char` field (a Unicode scalar by code point) to the row.
/// An invalid scalar falls back to an empty `str` field.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_char(slot: u32, value: u32) {
  let field = char::from_u32(value)
    .map(FieldVal::Char)
    .unwrap_or_else(|| FieldVal::Str(String::new()));

  push_row_field(slot, field);
}

/// Append `field` to the current (last) row on slot `slot` — the
/// shared tail of every `zo_state_arr_row_field*`.
fn push_row_field(slot: u32, field: FieldVal) {
  let mut rows = arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  if let Some(slot_rows) = rows.get_mut(slot as usize)
    && let Some(row) = slot_rows.last_mut()
  {
    row.push(field);
  }
}

/// Finish the current row on slot `slot`, marking it dirty so the
/// bound list re-renders.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_end(slot: u32) {
  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Row count of the reactive `[]Struct` slot — `todos.len()` over a
/// list state cell. Out-of-range / unset slots are length 0.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_rows_len(slot: u32) -> i64 {
  let rows = arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  rows.get(slot as usize).map(Vec::len).unwrap_or(0) as i64
}

/// Read `row[field]` of the reactive `[]Struct` slot as an `i64` —
/// `todos[row].field` for a scalar field (`int`/`uint`/`bool`/`char`).
/// An out-of-range row or field yields 0 (`str` is not a scalar — it
/// reads back as 0; rendering still uses the typed value).
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_get(
  slot: u32,
  row: u32,
  field: u32,
) -> i64 {
  let rows = arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  rows
    .get(slot as usize)
    .and_then(|slot_rows| slot_rows.get(row as usize))
    .and_then(|row| row.get(field as usize))
    .map(FieldVal::as_i64)
    .unwrap_or(0)
}

/// Write `row[field] = value` of the reactive `[]Struct` slot and
/// mark it dirty so the bound list re-renders — `todos[row].field = v`
/// for an `int` field. Out-of-range row/field no-op.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_set_int(
  slot: u32,
  row: u32,
  field: u32,
  value: i64,
) {
  set_row_field(slot, row, field, FieldVal::Int(value));
}

/// Write a `bool` field — `todos[row].field = v`.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_set_bool(
  slot: u32,
  row: u32,
  field: u32,
  value: i64,
) {
  set_row_field(slot, row, field, FieldVal::Bool(value != 0));
}

/// Write a `float` field — `todos[row].field = v`.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_set_float(
  slot: u32,
  row: u32,
  field: u32,
  value: f64,
) {
  set_row_field(slot, row, field, FieldVal::Float(value));
}

/// Write a `char` field — `todos[row].field = v`. An invalid scalar
/// falls back to an empty `str` field.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_field_set_char(
  slot: u32,
  row: u32,
  field: u32,
  value: u32,
) {
  let field_val = char::from_u32(value)
    .map(FieldVal::Char)
    .unwrap_or_else(|| FieldVal::Str(String::new()));

  set_row_field(slot, row, field, field_val);
}

/// Write a `str` field — `todos[row].field = v`.
///
/// # Safety
///
/// `ptr` must be null (empty field) or a valid length-prefixed
/// string pointer that lives for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_state_arr_row_field_set_str(
  slot: u32,
  row: u32,
  field: u32,
  ptr: *const u8,
) {
  let bytes: &[u8] = if ptr.is_null() {
    b""
  } else {
    unsafe { read_length_prefixed(ptr) }
  };

  set_row_field(
    slot,
    row,
    field,
    FieldVal::Str(String::from_utf8_lossy(bytes).into_owned()),
  );
}

/// Overwrite `row[field]` on slot `slot` with `value` and mark the
/// slot dirty — the shared tail of every `zo_state_arr_row_field_set_*`.
fn set_row_field(slot: u32, row: u32, field: u32, value: FieldVal) {
  let mut rows = arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  if let Some(slot_rows) = rows.get_mut(slot as usize)
    && let Some(row_fields) = slot_rows.get_mut(row as usize)
    && let Some(cell) = row_fields.get_mut(field as usize)
  {
    *cell = value;
  }

  drop(rows);
  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Remove row `row` from the reactive `[]Struct` slot and mark it
/// dirty so the bound list re-renders without it — `todos.remove(i)`.
/// An out-of-range row no-ops. The caller (a per-row event handler)
/// passes the FIRING row, so repeated deletes stay correct even as
/// earlier removals shift later rows down.
#[unsafe(no_mangle)]
pub extern "C" fn zo_state_arr_row_remove(slot: u32, row: u32) {
  let mut rows = arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  if let Some(slot_rows) = rows.get_mut(slot as usize)
    && (row as usize) < slot_rows.len()
  {
    slot_rows.remove(row as usize);
  }

  drop(rows);
  dirty().lock().unwrap_or_else(|e| e.into_inner()).mark(slot);
}

/// Snapshot the struct rows of slot `slot` for the list re-render —
/// cloned so the renderer never holds the `ARR_ROWS_STATE` lock
/// while it walks the recipe. Empty for an unset / out-of-range slot.
pub fn arr_slot_rows(slot: u32) -> Vec<Vec<FieldVal>> {
  let rows = arr_rows_state().lock().unwrap_or_else(|e| e.into_inner());

  rows.get(slot as usize).cloned().unwrap_or_default()
}

/// Render `recipe` once per element of `items`, substituting the
/// element value for each sentinel `Text` placeholder. An empty
/// `items` yields no commands.
pub fn render_list(
  items: &[String],
  recipe: &[UiCommand],
  list: u32,
) -> Vec<UiCommand> {
  let mut out = Vec::with_capacity(items.len() * recipe.len());

  for (row_idx, item) in items.iter().enumerate() {
    let mut event_ordinal = 0u32;

    for cmd in recipe {
      match cmd {
        UiCommand::Text(text) if text == LIST_ITEM_SENTINEL => {
          out.push(UiCommand::Text(item.clone()));
        }
        UiCommand::Event {
          event_kind,
          handler,
          ..
        } => {
          push_per_row_event(
            &mut out,
            ListWidget {
              list,
              event: event_ordinal,
              row: row_idx,
            },
            RowEvent {
              kind: event_kind,
              handler,
            },
          );

          event_ordinal += 1;
        }
        other => out.push(other.clone()),
      }
    }
  }

  out
}

/// The list a recipe's handlers are registered for.
#[derive(Clone, Copy)]
struct ListOwner {
  /// Position of the list among the lists of the template.
  ordinal: u32,
  /// State slot holding the list's rows.
  items_slot: u32,
}

/// The event of a list recipe, before it is given a row.
struct RowEvent<'a> {
  /// Kind of the event.
  kind: &'a zo_ui_protocol::EventKind,
  /// Name of the handler it dispatches to.
  handler: &'a str,
}

/// Emit a per-row event and tag its control with a `u32`-encoded
/// `data-id` (see [`encode_list_widget`]). The id keeps one list's
/// controls distinct from another's; the platform decodes the row
/// at dispatch.
fn push_per_row_event(
  out: &mut Vec<UiCommand>,
  widget: ListWidget,
  event: RowEvent,
) {
  // An item-closure handler is named after its field only, so
  // the row carries the name of its own list's handler.
  let handler =
    zo_ui_protocol::list_item_closure_handler_in(event.handler, widget.list)
      .unwrap_or_else(|| event.handler.to_string());

  let widget = encode_list_widget(widget).to_string();

  if let Some(UiCommand::Element { attrs, .. }) = out
    .iter_mut()
    .rev()
    .find(|cmd| matches!(cmd, UiCommand::Element { .. }))
  {
    attrs.push(Attr::str_prop("data-id", &widget));
  }

  out.push(UiCommand::Event {
    widget_id: widget,
    event_kind: *event.kind,
    handler,
  });
}

/// `true` when `recipe` is a struct-row recipe — it carries at least
/// one field placeholder (`{item.field}`). Lets the re-render pick
/// the row store + [`render_list_rows`] over the scalar path.
pub fn recipe_is_rows(recipe: &[UiCommand]) -> bool {
  recipe.iter().any(|cmd| {
    matches!(cmd, UiCommand::Text(t)
      if zo_ui_protocol::list_item_field_index(t).is_some())
  })
}

/// The per-item diff keys for a list, read from whichever store backs
/// it: the string items for a `[]str` list (`ARR_STATE`), or one key
/// per struct row — its fields joined by a unit separator — for a
/// `[]Struct` list (`ARR_ROWS_STATE`). The keyed diff and `list_keys`
/// seed both go through here, so a struct list reconciles by row
/// identity exactly as a value list does by its string — without this,
/// a struct list's keys read the empty `ARR_STATE` and every edit
/// falls to a full rebuild.
pub fn list_item_keys(list: &ListBindingDecoded) -> Vec<String> {
  if recipe_is_rows(&list.recipe) {
    arr_slot_rows(list.items_slot)
      .iter()
      .map(|row| {
        row
          .iter()
          .map(FieldVal::display)
          .collect::<Vec<_>>()
          .join("\u{1f}")
      })
      .collect()
  } else {
    arr_slot_items(list.items_slot)
  }
}

/// Render `recipe` once per struct row, substituting `row[field]`
/// for each field placeholder. The `mut []Struct` analogue of
/// [`render_list`]; an out-of-range field renders empty.
pub fn render_list_rows(
  rows: &[Vec<FieldVal>],
  recipe: &[UiCommand],
  list: u32,
) -> Vec<UiCommand> {
  let mut out = Vec::with_capacity(rows.len() * recipe.len());

  for (row_idx, row) in rows.iter().enumerate() {
    let mut event_ordinal = 0u32;

    for cmd in recipe {
      match cmd {
        UiCommand::Text(text) => {
          match zo_ui_protocol::list_item_field_index(text) {
            Some(field) => {
              let value = row
                .get(field as usize)
                .map(FieldVal::display)
                .unwrap_or_default();

              out.push(UiCommand::Text(value));
            }
            None => out.push(cmd.clone()),
          }
        }
        UiCommand::Event {
          event_kind,
          handler,
          ..
        } => {
          push_per_row_event(
            &mut out,
            ListWidget {
              list,
              event: event_ordinal,
              row: row_idx,
            },
            RowEvent {
              kind: event_kind,
              handler,
            },
          );

          event_ordinal += 1;
        }
        UiCommand::Element {
          tag,
          attrs,
          self_closing,
        } if attrs.iter().any(|attr| {
          attr
            .as_str()
            .and_then(zo_ui_protocol::list_item_field_index)
            .is_some()
        }) =>
        {
          // A per-row dynamic attr (`checked={t.delete}`) encodes its
          // item-field index as a sentinel — swap in this row's field.
          let attrs = attrs
            .iter()
            .map(|attr| {
              match attr
                .as_str()
                .and_then(zo_ui_protocol::list_item_field_index)
              {
                Some(field) => zo_ui_protocol::Attr::str_prop(
                  attr.name(),
                  &row
                    .get(field as usize)
                    .map(FieldVal::display)
                    .unwrap_or_default(),
                ),
                None => attr.clone(),
              }
            })
            .collect();

          out.push(UiCommand::Element {
            tag: tag.clone(),
            attrs,
            self_closing: *self_closing,
          });
        }
        other => out.push(other.clone()),
      }
    }
  }

  out
}

/// A list binding decoded from the AOT context: the placeholder
/// command index, the reactive array slot that drives it, and the
/// per-item recipe (postcard-decoded once at startup). The
/// runtime, post-codegen counterpart of the compile-time
/// `zo_sir::ListBinding` — slot ids and a `UiCommand` recipe
/// instead of symbols and `ListItemCmd`s.
pub struct ListBindingDecoded {
  pub cmd_idx: usize,
  pub items_slot: u32,
  pub recipe: Vec<UiCommand>,
}

/// One decoded tier-2 conditional, payload unpacked.
#[derive(Clone)]
pub struct ConditionalDecoded {
  pub cmd_idx: usize,
  pub len: usize,
  pub slot: u32,
  pub payload: ConditionalPayload,
}

/// Decode the context's `ConditionalBindingAbi` array. A binding
/// whose payload fails to decode is skipped (defensive — a
/// corrupt blob drops that one region, not the whole UI).
///
/// # Safety
///
/// `ctx.conditional_bindings_ptr` must be null or point to
/// `ctx.conditional_bindings_count` valid entries whose payload
/// ranges are valid for the call.
pub unsafe fn decode_conditional_bindings(
  ctx: &ZoRuntimeContext,
) -> Vec<ConditionalDecoded> {
  if ctx.conditional_bindings_ptr.is_null() {
    return Vec::new();
  }

  let abis = unsafe {
    slice::from_raw_parts(
      ctx.conditional_bindings_ptr,
      ctx.conditional_bindings_count,
    )
  };
  let mut out = Vec::with_capacity(abis.len());

  for abi in abis {
    let bytes =
      unsafe { slice::from_raw_parts(abi.payload_ptr, abi.payload_len) };

    let decoded: Result<ConditionalPayload, CodecError> =
      codec::decode_payload(bytes);

    if let Ok(payload) = decoded {
      out.push(ConditionalDecoded {
        cmd_idx: abi.cmd_idx as usize,
        len: abi.len as usize,
        slot: abi.slot,
        payload,
      });
    }
  }

  out
}

/// Decode the context's `ListBindingAbi` array into owned
/// `ListBinding`s, postcard-decoding each recipe once. A binding
/// whose recipe fails to decode is skipped (defensive — a
/// corrupt blob drops that one list, not the whole UI).
///
/// # Safety
///
/// `ctx.list_bindings_ptr` must be null or point to
/// `ctx.list_bindings_count` valid `ListBindingAbi` entries whose
/// `(recipe_ptr, recipe_len)` ranges are valid for the call.
pub unsafe fn decode_list_bindings(
  ctx: &ZoRuntimeContext,
) -> Vec<ListBindingDecoded> {
  if ctx.list_bindings_ptr.is_null() {
    return Vec::new();
  }

  let abis = unsafe {
    slice::from_raw_parts(ctx.list_bindings_ptr, ctx.list_bindings_count)
  };
  let mut out = Vec::with_capacity(abis.len());

  for abi in abis {
    let bytes =
      unsafe { slice::from_raw_parts(abi.recipe_ptr, abi.recipe_len) };

    if let Ok(recipe) = codec::decode(bytes) {
      out.push(ListBindingDecoded {
        cmd_idx: abi.cmd_idx as usize,
        items_slot: abi.items_slot,
        recipe,
      });
    }
  }

  out
}

/// One attribute binding decoded from the AOT context: the
/// `Element` command, the attribute index within it, and the
/// state slot driving its value.
pub struct AttrBindingDecoded {
  pub cmd_idx: usize,
  pub attr_idx: usize,
  pub slot: u32,
  pub kind: SlotKind,
}

/// Decode the context's `AttrBindingAbi` array. Null pointer →
/// no bindings.
///
/// # Safety
///
/// `ctx.attr_bindings_ptr` must be null or point to
/// `ctx.attr_bindings_count` valid `AttrBindingAbi` entries.
pub unsafe fn decode_attr_bindings(
  ctx: &ZoRuntimeContext,
) -> Vec<AttrBindingDecoded> {
  if ctx.attr_bindings_ptr.is_null() {
    return Vec::new();
  }

  let abis = unsafe {
    slice::from_raw_parts(ctx.attr_bindings_ptr, ctx.attr_bindings_count)
  };

  abis
    .iter()
    .map(|abi| AttrBindingDecoded {
      cmd_idx: abi.cmd_idx as usize,
      attr_idx: abi.attr_idx as usize,
      slot: abi.slot,
      kind: SlotKind::from_u32(abi.slot_kind),
    })
    .collect()
}

/// One computed `{expr}` binding decoded from the AOT context: the
/// placeholder `Text` command it fills, the bare recompute-closure
/// address, and the state slots it reads.
pub struct ComputedBindingDecoded {
  pub cmd_idx: usize,
  pub code_ptr: u64,
  pub dep_slots: Vec<u32>,
}

/// Decode the context's `ComputedBindingAbi` array. Null pointer →
/// no bindings.
///
/// # Safety
///
/// `ctx.computed_bindings_ptr` must be null or point to
/// `ctx.computed_bindings_count` valid entries whose `deps_ptr`
/// ranges hold postcard-encoded `Vec<u32>` slot lists.
pub unsafe fn decode_computed_bindings(
  ctx: &ZoRuntimeContext,
) -> Vec<ComputedBindingDecoded> {
  if ctx.computed_bindings_ptr.is_null() {
    return Vec::new();
  }

  let abis = unsafe {
    slice::from_raw_parts(
      ctx.computed_bindings_ptr,
      ctx.computed_bindings_count,
    )
  };
  let mut out = Vec::with_capacity(abis.len());

  for abi in abis {
    let bytes = unsafe { slice::from_raw_parts(abi.deps_ptr, abi.deps_len) };
    let dep_slots =
      codec::decode_payload::<Vec<u32>>(bytes).unwrap_or_default();

    out.push(ComputedBindingDecoded {
      cmd_idx: abi.cmd_idx as usize,
      code_ptr: abi.code_ptr as u64,
      dep_slots,
    });
  }

  out
}

/// Re-apply each attribute binding whose slot passes `should_fire`
/// — read the slot's current value and `set_attr` it on the bound
/// element's attribute. The element already carries the attr name
/// (it's `commands[cmd_idx].attrs[attr_idx]`), so no name blob
/// crosses the ABI. A program-side `input_val = ""` clears the
/// input this way.
/// Re-apply one attribute binding — read the slot's current value
/// and `set_attr` it on the bound element's attribute. The element
/// already carries the attr name (`commands[cmd_idx].attrs[attr_idx]`),
/// so no name blob crosses the ABI.
/// `at` is the element's position in `cmds`: `attr.cmd_idx` in the
/// static template, further along once a list or a conditional
/// before it has been expanded.
fn apply_one_attr(
  cmds: &mut [UiCommand],
  attr: &AttrBindingDecoded,
  at: usize,
) {
  let Some(value) = state_slot_text(attr.slot, attr.kind) else {
    return;
  };

  // Resolve the attr name (immutable peek), then set it.
  let name = match cmds.get(at) {
    Some(UiCommand::Element { attrs: a, .. }) => {
      a.get(attr.attr_idx).map(|x| x.name().to_string())
    }
    _ => None,
  };

  if let Some(name) = name
    && let Some(cmd) = cmds.get_mut(at)
  {
    cmd.set_attr(&name, &value);
  }
}

fn apply_attr_bindings(
  cmds: &mut [UiCommand],
  attrs: &[AttrBindingDecoded],
  should_fire: impl Fn(u32) -> bool,
) {
  for attr in attrs {
    if should_fire(attr.slot) {
      apply_one_attr(cmds, attr, attr.cmd_idx);
    }
  }
}

/// Recompute each computed `{expr}` whose dep slots pass `should_fire`
/// — invoke its bare closure, read the returned length-prefixed `str`,
/// and write it into the bound `Text`. The closure reads its deps from
/// the state cells, so it takes no arguments.
/// Recompute one computed `{expr}` — invoke its bare closure, read
/// the returned length-prefixed `str`, and write it into the bound
/// `Text`. The closure reads its deps from the state cells, so it
/// takes no arguments.
/// `at` is the bound `Text`'s position in `cmds` (see
/// [`apply_one_attr`]).
fn recompute_computed(
  cmds: &mut [UiCommand],
  binding: &ComputedBindingDecoded,
  at: usize,
) {
  // SAFETY: `code_ptr` is the bare, even code pointer of a
  // no-capture `__interp_N` closure emitted by codegen
  // (`extern "C" fn() -> i64`); it returns a pointer to a
  // length-prefixed `str` buffer that outlives the call.
  let text = unsafe {
    let invoke: extern "C" fn() -> i64 = std::mem::transmute(binding.code_ptr);
    let ptr = invoke() as *const u8;

    if ptr.is_null() {
      return;
    }

    String::from_utf8_lossy(read_length_prefixed(ptr)).into_owned()
  };

  if let Some(UiCommand::Text(text_cmd)) = cmds.get_mut(at) {
    *text_cmd = text;
  }
}

fn apply_computed_bindings(
  cmds: &mut [UiCommand],
  computed: &[ComputedBindingDecoded],
  should_fire: impl Fn(u32) -> bool,
) {
  for binding in computed {
    if binding.dep_slots.iter().any(|&slot| should_fire(slot)) {
      recompute_computed(cmds, binding, binding.cmd_idx);
    }
  }
}

/// Rebuild the command stream from the static `base` template:
/// bake every text binding from the global state, re-apply every
/// attribute binding, then splice each list's rendered items over
/// its placeholder. Used for the initial frame and whenever a list
/// slot changed — the splice shifts tail indices, so the fine-
/// grained in-place path can't apply there.
///
/// Lists splice front-to-back with a running offset (mirrors the
/// `zo run` list applier); the current template shapes carry no
/// binding past a list anchor, so a single forward pass is exact.
///
/// # Safety
///
/// `text_bindings_ptr` must be null or point to
/// `text_bindings_count` valid `TextBinding` entries.
pub unsafe fn rebuild_with_regions(
  inputs: RebuildInputs<'_>,
) -> Vec<UiCommand> {
  let RebuildInputs {
    base,
    text_bindings_ptr,
    text_bindings_count,
    attrs,
    lists,
    conditionals,
    computed,
  } = inputs;
  let mut cmds = base.to_vec();

  unsafe {
    refresh_bindings_from_global(
      text_bindings_ptr,
      text_bindings_count,
      &mut cmds,
    );
  }

  // Attr bindings apply before any splice — they target the base
  // commands (e.g. the `<input>`), all of which sit before any
  // region in the current shapes.
  apply_attr_bindings(&mut cmds, attrs, |_| true);

  // Computed text applies before splices too — `<p>{n * 2}</p>` sits
  // in the base, ahead of any region in the current shapes.
  apply_computed_bindings(&mut cmds, computed, |_| true);

  // Conditional regions splice FIRST, against base coordinates;
  // their deltas shift every later list anchor — the same order
  // the `zo run` applier uses.
  let mut cond_deltas: Vec<(usize, isize)> =
    Vec::with_capacity(conditionals.len());
  let mut cond_offset: isize = 0;

  for cond in conditionals {
    let target = (cond.cmd_idx as isize + cond_offset) as usize;

    // The state cell holds the executor-checked `bool`,
    // represented as 0/1 in scalar state — this reads the bool's
    // representation, not a truthiness coercion.
    let truthy = zo_state_get(cond.slot) != 0;
    let (blob, texts) = if truthy {
      (&cond.payload.on_true, &cond.payload.true_text)
    } else {
      (&cond.payload.on_false, &cond.payload.false_text)
    };

    let mut rendered = blob.clone();

    for &(branch_idx, slot, is_str) in texts {
      // Conditional-branch texts are int-or-str only; a float branch
      // text is out of scope, so the bool maps directly.
      let kind = if is_str { SlotKind::Str } else { SlotKind::Int };

      if let Some(UiCommand::Text(out)) = rendered.get_mut(branch_idx as usize)
        && let Some(text) = state_slot_text(slot, kind)
      {
        *out = text;
      }
    }

    let new_len = rendered.len();

    if target + cond.len <= cmds.len() {
      cmds.splice(target..target + cond.len, rendered);
      cond_deltas.push((cond.cmd_idx, new_len as isize - cond.len as isize));
      cond_offset += new_len as isize - cond.len as isize;
    }
  }

  let shift = |idx: usize| -> usize {
    let mut shifted = idx as isize;

    for &(at, delta) in &cond_deltas {
      if idx > at {
        shifted += delta;
      }
    }

    shifted.max(0) as usize
  };

  let mut offset: isize = 0;

  for (ordinal, list) in lists.iter().enumerate() {
    let target = (shift(list.cmd_idx) as isize + offset) as usize;

    if target >= cmds.len() {
      continue;
    }

    // A struct-row recipe (`{item.field}`) reads the row store; a
    // scalar recipe (`{item}`) reads the string store.
    let rendered = if recipe_is_rows(&list.recipe) {
      render_list_rows(
        &arr_slot_rows(list.items_slot),
        &list.recipe,
        ordinal as u32,
      )
    } else {
      render_list(
        &arr_slot_items(list.items_slot),
        &list.recipe,
        ordinal as u32,
      )
    };
    let new_len = rendered.len();

    cmds.splice(target..target + 1, rendered);
    offset += new_len as isize - 1;
  }

  cmds
}

/// Inputs for one full stream rebuild from the base template —
/// see [`rebuild_with_regions`].
pub struct RebuildInputs<'a> {
  pub base: &'a [UiCommand],
  pub text_bindings_ptr: *const TextBinding,
  pub text_bindings_count: usize,
  pub attrs: &'a [AttrBindingDecoded],
  pub lists: &'a [ListBindingDecoded],
  pub conditionals: &'a [ConditionalDecoded],
  pub computed: &'a [ComputedBindingDecoded],
}

/// Refresh every reactive `commands[cmd_idx]` from
/// `state` / `str_state`. Pure inner that takes state
/// explicitly — `refresh_bindings_from_global` wraps it
/// for production while tests inject deterministic state.
///
/// Safety: `bindings_ptr` must point to `bindings_count`
/// valid `TextBinding` entries.
unsafe fn refresh_bindings(
  state: &[i64],
  str_state: &[Vec<u8>],
  bindings_ptr: *const TextBinding,
  bindings_count: usize,
  commands: &mut [UiCommand],
) {
  if bindings_ptr.is_null() {
    return;
  }

  let bindings = unsafe { slice::from_raw_parts(bindings_ptr, bindings_count) };

  for binding in bindings {
    let slot = binding.slot_id as usize;
    let cmd_idx = binding.cmd_idx as usize;

    if cmd_idx >= commands.len() {
      continue;
    }

    let UiCommand::Text(target) = &mut commands[cmd_idx] else {
      continue;
    };

    match SlotKind::from_u32(binding.slot_kind) {
      SlotKind::Str => {
        let buf = match str_state.get(slot) {
          Some(b) if b.len() >= 8 => b,
          _ => continue,
        };
        let len = u64::from_le_bytes(buf[..8].try_into().unwrap()) as usize;

        if 8 + len > buf.len() {
          continue;
        }

        let new_bytes = &buf[8..8 + len];

        // Bytes-equal short-circuit avoids the
        // `String::from_utf8_lossy` allocation on the no-op
        // path — for steady-state UI loops refresh fires
        // every frame and most slots are unchanged.
        if target.as_bytes() == new_bytes {
          continue;
        }

        *target = String::from_utf8_lossy(new_bytes).into_owned();
      }
      SlotKind::Float => {
        let bits = match state.get(slot) {
          Some(v) => *v as u64,
          None => continue,
        };
        let new_text = f64::from_bits(bits).to_string();

        if *target != new_text {
          *target = new_text;
        }
      }
      SlotKind::Int => {
        let value = match state.get(slot) {
          Some(v) => *v,
          None => continue,
        };
        let new_text = value.to_string();

        if *target != new_text {
          *target = new_text;
        }
      }
    }
  }
}

/// Production wrapper — holds both reactive-state mutexes
/// across the binding walk and forwards to
/// `refresh_bindings`.
///
/// # Safety
///
/// `bindings_ptr` must be null or point to `bindings_count`
/// valid `TextBinding` entries that live for the call.
pub unsafe fn refresh_bindings_from_global(
  bindings_ptr: *const TextBinding,
  bindings_count: usize,
  commands: &mut [UiCommand],
) {
  let state = state().lock().unwrap_or_else(|e| e.into_inner());
  let str_state = str_state().lock().unwrap_or_else(|e| e.into_inner());

  unsafe {
    refresh_bindings(&state, &str_state, bindings_ptr, bindings_count, commands)
  };
}

/// Decode the `TextBinding` array into the reverse index the
/// per-event refresh walks (state slot → the `Text` commands it
/// drives) plus the per-slot string-typed flag. Built once at
/// registry time; an empty / null array yields an empty graph.
///
/// # Safety
///
/// `bindings_ptr` must be null or point to `bindings_count`
/// valid `TextBinding` entries that live for the call.
/// The binding tables a `BindingGraph` is built from: the raw
/// `TextBinding` array (still ABI-shaped) plus the decoded attr /
/// computed / list / conditional tables.
struct GraphInputs<'a> {
  text_ptr: *const TextBinding,
  text_count: usize,
  attrs: &'a [AttrBindingDecoded],
  computed: &'a [ComputedBindingDecoded],
  lists: &'a [ListBindingDecoded],
  conditionals: &'a [ConditionalDecoded],
}

/// Fold every reactive read into one reverse index: a `slot →
/// binding` edge for each text, attr, computed (one per dependency
/// slot), list, and conditional binding. Over-approximating is
/// safe — an extra refresh is cheap, a missing edge is a stale-UI
/// bug — so a computed `{a + b}` registers under both `a` and `b`.
/// Returns the graph and the per-text-slot [`SlotKind`] the
/// `refresh_dirty` reader formats each cell with.
///
/// # Safety
///
/// `inputs.text_ptr` must be null or point to `inputs.text_count`
/// valid `TextBinding` entries.
unsafe fn build_binding_graph(
  inputs: GraphInputs<'_>,
) -> (BindingGraph, Vec<SlotKind>) {
  let GraphInputs {
    text_ptr,
    text_count,
    attrs,
    computed,
    lists,
    conditionals,
  } = inputs;
  let mut edges: Vec<(u32, BindingRef)> = Vec::new();
  let mut slot_kinds = Vec::new();
  // The slot axis must span every edge kind, not just text — an
  // attr / list slot past the last text slot would otherwise be
  // dropped by `from_edges`.
  let mut max_slot = 0u32;

  if !text_ptr.is_null() {
    let bindings = unsafe { slice::from_raw_parts(text_ptr, text_count) };

    for binding in bindings {
      edges.push((
        binding.slot_id,
        BindingRef::Text {
          cmd_idx: binding.cmd_idx,
        },
      ));
      max_slot = max_slot.max(binding.slot_id);

      let slot = binding.slot_id as usize;

      if slot >= slot_kinds.len() {
        slot_kinds.resize(slot + 1, SlotKind::Int);
      }

      slot_kinds[slot] = SlotKind::from_u32(binding.slot_kind);
    }
  }

  for (attr_id, attr) in attrs.iter().enumerate() {
    edges.push((
      attr.slot,
      BindingRef::Attr {
        cmd_idx: attr.cmd_idx as u32,
        attr_idx: attr_id as u32,
      },
    ));
    max_slot = max_slot.max(attr.slot);
  }

  for (computed_id, binding) in computed.iter().enumerate() {
    for &dep in &binding.dep_slots {
      edges.push((
        dep,
        BindingRef::Computed {
          cmd_idx: binding.cmd_idx as u32,
          computed_id: computed_id as u32,
        },
      ));
      max_slot = max_slot.max(dep);
    }
  }

  for (list_id, list) in lists.iter().enumerate() {
    edges.push((
      list.items_slot,
      BindingRef::List {
        cmd_idx: list.cmd_idx as u32,
        list_id: list_id as u32,
      },
    ));
    max_slot = max_slot.max(list.items_slot);
  }

  for (cond_id, cond) in conditionals.iter().enumerate() {
    edges.push((
      cond.slot,
      BindingRef::Conditional {
        cmd_idx: cond.cmd_idx as u32,
        cond_id: cond_id as u32,
      },
    ));
    max_slot = max_slot.max(cond.slot);
  }

  let num_slots = if edges.is_empty() {
    0
  } else {
    max_slot as usize + 1
  };

  (BindingGraph::from_edges(num_slots, &edges), slot_kinds)
}

/// The display string of state `slot`, formatted per its
/// [`SlotKind`]: the decimal of `STATE[slot]` for an integer, the
/// UTF-8 of `STR_STATE[slot]` for a string, or `STATE[slot]`'s bits
/// read back as an `f64` (shortest round-trip form, matching
/// `zo_float_to_str`) for a float. `None` for an out-of-range scalar
/// slot; a malformed string buffer reads as empty. The value source
/// the per-event `refresh_dirty` reads.
fn state_slot_text(slot: u32, kind: SlotKind) -> Option<String> {
  match kind {
    SlotKind::Str => {
      let str_state = str_state().lock().unwrap_or_else(|e| e.into_inner());
      let buf = str_state.get(slot as usize)?;

      if buf.len() < 8 {
        return Some(String::new());
      }

      let len = u64::from_le_bytes(buf[..8].try_into().unwrap()) as usize;

      if 8 + len > buf.len() {
        return Some(String::new());
      }

      Some(String::from_utf8_lossy(&buf[8..8 + len]).into_owned())
    }
    SlotKind::Float => {
      let state = state().lock().unwrap_or_else(|e| e.into_inner());
      let bits = *state.get(slot as usize)? as u64;

      Some(f64::from_bits(bits).to_string())
    }
    SlotKind::Int => {
      let state = state().lock().unwrap_or_else(|e| e.into_inner());

      Some(state.get(slot as usize)?.to_string())
    }
  }
}

/// What the last event's refresh did to the shared stream. A
/// retained-mode view layer (iOS) patches exactly this instead of
/// re-diffing the whole stream; immediate-mode targets ignore it.
#[derive(Default)]
pub struct UpdateReport {
  /// Command indices the refresh rewrote in place.
  pub touched: DirtyCommands,
  /// The event's structural outcome — which fast path (if any) a
  /// view applies instead of rebuilding.
  pub delta: ViewDelta,
  /// Keyed edit script per written list (list index in the
  /// decoded order, edits from [`reconcile_list`]). A
  /// same-length write reports [`ViewDelta::InPlace`] — its
  /// regions land in `touched` instead.
  pub list_edits: Vec<(usize, Vec<ListEdit>)>,
}

/// The structural outcome of one event's refresh — exactly one
/// variant per event. A single field (instead of one optional hint
/// per fast path) makes the paths' mutual exclusion structural:
/// writing an event's delta atomically replaces the previous one,
/// so a stale hint can't leak into a later event and re-apply a
/// dead view op.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ViewDelta {
  /// In-place refresh: indices did not shift and `touched` carries
  /// every rewritten command.
  #[default]
  InPlace,
  /// The stream was rebuilt and indices shifted with no applicable
  /// fast path — the view must rebuild.
  Rebuild,
  /// A pure tail append on the edited list (the push case): the
  /// command block is new, everything before it is unchanged. A
  /// view builds just those items.
  Appended(AppendedItems),
  /// A single item removed (the pop / remove-one case): the command
  /// block is gone, everything else is unchanged. A view drops just
  /// those item views.
  Removed(RemovedItems),
  /// A single item inserted at a non-tail position (the tail case
  /// is `Appended`): the command block is new and every later item
  /// shifted right. A view splices just those item views in.
  Inserted(InsertedItems),
  /// A single item reordered within the edited list — same length,
  /// so `touched` still carries the residual text diffs. A view
  /// relocates just that item's views; declining the relocate and
  /// applying `touched` alone is also correct.
  Moved(MovedItems),
  /// A length-changing multi-edit lowered to an ordered op
  /// sequence — removes, then inserts. A view replays the ops
  /// instead of rebuilding the whole region.
  MultiEdit(Vec<ListViewOp>),
}

/// A pure tail append's command block — see
/// [`ViewDelta::Appended`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppendedItems {
  /// First command index of the appended block.
  pub at: usize,
  /// How many commands the block spans.
  pub count: usize,
}

/// A removed item's command block — see [`ViewDelta::Removed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovedItems {
  /// First command index of the removed block, in the pre-removal
  /// stream the view tree still holds.
  pub at: usize,
  /// How many commands the block spanned.
  pub count: usize,
}

/// An inserted item's command block — see [`ViewDelta::Inserted`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InsertedItems {
  /// First command index of the inserted block in the post-insert
  /// stream. Every command at or after `at` in the pre-insert stream
  /// the view tree holds has shifted right by `count`.
  pub at: usize,
  /// How many commands the block spans.
  pub count: usize,
}

/// A moved item's command blocks — see [`ViewDelta::Moved`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MovedItems {
  /// The item's block in the pre-move stream the view tree holds.
  pub from_at: usize,
  /// The item's block in the post-move stream.
  pub to_at: usize,
  /// How many commands the block spans.
  pub count: usize,
}

/// The tail-append fast path for one list: the appended command block
/// when `edits` are all inserts landing at the tail, else `None`.
/// `new_count` is the post-edit item count; `stride` the per-item
/// command span. The view hint a runtime applies instead of rebuilding.
pub fn compute_appended(
  list_cmd_idx: usize,
  stride: usize,
  new_count: usize,
  edits: &[ListEdit],
) -> Option<AppendedItems> {
  let inserts = edits.len();
  let old_count = new_count - inserts.min(new_count);
  let tail_only = old_count > 0
    && edits.iter().enumerate().all(|(offset, edit)| {
      matches!(edit, ListEdit::Insert { to }
        if *to as usize == old_count + offset)
    });

  tail_only.then(|| AppendedItems {
    at: list_cmd_idx + old_count * stride,
    count: inserts * stride,
  })
}

/// The pop fast path for one list: the removed command block when
/// `edits` are exactly one `Remove`, else `None`. `stride` is the
/// per-item command span.
pub fn compute_removed(
  list_cmd_idx: usize,
  stride: usize,
  edits: &[ListEdit],
) -> Option<RemovedItems> {
  match edits {
    [ListEdit::Remove { from }] => Some(RemovedItems {
      at: list_cmd_idx + (*from as usize) * stride,
      count: stride,
    }),
    _ => None,
  }
}

/// The insert fast path for one list: the inserted command block when
/// `edits` are exactly one `Insert` (at any position), else `None`.
/// `stride` is the per-item command span. The tail case is caught
/// earlier by [`compute_appended`]; the caller falls through to here
/// for a non-tail insert.
pub fn compute_inserted(
  list_cmd_idx: usize,
  stride: usize,
  edits: &[ListEdit],
) -> Option<InsertedItems> {
  match edits {
    [ListEdit::Insert { to }] => Some(InsertedItems {
      at: list_cmd_idx + (*to as usize) * stride,
      count: stride,
    }),
    _ => None,
  }
}

/// The reorder fast path for one list: the item's old and new command
/// blocks when `edits` are exactly one `Move`, else `None`. `stride`
/// is the per-item command span. `from` indexes the old stream the
/// view tree holds; `to` the post-move stream.
pub fn compute_moved(
  list_cmd_idx: usize,
  stride: usize,
  edits: &[ListEdit],
) -> Option<MovedItems> {
  match edits {
    [ListEdit::Move { from, to }] => Some(MovedItems {
      from_at: list_cmd_idx + (*from as usize) * stride,
      to_at: list_cmd_idx + (*to as usize) * stride,
      count: stride,
    }),
    _ => None,
  }
}

/// One view op in a lowered multi-edit script — see
/// [`UpdateReport::list_ops`]. A command-space position in the stream
/// the op sees when the sequence is applied in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListViewOp {
  /// Drop the `count`-command item block at `at`.
  Remove { at: usize, count: usize },
  /// Insert the `count`-command item block at `at` (read from the
  /// post-edit stream) as the list's `index`-th item — a view anchors
  /// on the preceding item (`index > 0`) or the current first item.
  Insert {
    at: usize,
    count: usize,
    index: usize,
  },
}

/// Lower a length-changing multi-edit script to an ordered op
/// sequence a view applies against the shifting stream: every removal
/// (old index, DESCENDING so lower blocks keep their position), then
/// every insertion (new index, ASCENDING so the list rebuilds front
/// to back). A `Move` lowers to a removal at its old index plus an
/// insertion at its new one — the multi-edit path recreates a moved
/// item's view rather than relocating it (the single-`Move` fast path
/// does the view-preserving relocate). `stride` is the per-item span.
pub fn compute_list_ops(
  list_cmd_idx: usize,
  stride: usize,
  script: &[ListEdit],
) -> Vec<ListViewOp> {
  let mut removes: Vec<u32> = Vec::new();
  let mut inserts: Vec<u32> = Vec::new();

  for edit in script {
    match *edit {
      ListEdit::Remove { from } => removes.push(from),
      ListEdit::Insert { to } => inserts.push(to),
      ListEdit::Move { from, to } => {
        removes.push(from);
        inserts.push(to);
      }
    }
  }

  removes.sort_unstable_by(|a, b| b.cmp(a));
  inserts.sort_unstable();

  removes
    .into_iter()
    .map(|from| ListViewOp::Remove {
      at: list_cmd_idx + from as usize * stride,
      count: stride,
    })
    .chain(inserts.into_iter().map(|to| ListViewOp::Insert {
      at: list_cmd_idx + to as usize * stride,
      count: stride,
      index: to as usize,
    }))
    .collect()
}

/// Where the commands of the static template sit in the live
/// stream. A conditional renders the branch its cell selects and a
/// list renders one recipe per item, each in place of a fixed span
/// of the template, so every command after such a span has moved by
/// the span's growth.
struct LivePositions {
  /// Template position of each expanded span, with how much longer
  /// (or shorter) it is in the live stream.
  spans: Vec<(usize, isize)>,
}

impl LivePositions {
  /// The positions for the conditionals and lists as they render
  /// now. `keys` holds each list's current items.
  fn of_stream(
    conditionals: &[ConditionalDecoded],
    lists: &[ListBindingDecoded],
    keys: &[Vec<String>],
  ) -> Self {
    let conditional_spans = conditionals.iter().map(|cond| {
      let branch = if zo_state_get(cond.slot) != 0 {
        &cond.payload.on_true
      } else {
        &cond.payload.on_false
      };

      (cond.cmd_idx, branch.len() as isize - cond.len as isize)
    });

    // A list stands for one placeholder command in the template.
    let list_spans = lists.iter().enumerate().map(|(k, list)| {
      let items = keys.get(k).map_or(0, |items| items.len());

      (list.cmd_idx, (items * list.recipe.len()) as isize - 1)
    });

    Self {
      spans: conditional_spans.chain(list_spans).collect(),
    }
  }

  /// The live position of the command at template position `base`.
  fn of(&self, base: usize) -> usize {
    let growth: isize = self
      .spans
      .iter()
      .filter(|(at, _)| base > *at)
      .map(|(_, growth)| growth)
      .sum();

    (base as isize + growth).max(0) as usize
  }
}

/// Per-program inputs threaded into [`build_registry`] beyond the
/// dispatcher and shared buffer — grouped so the call stays within
/// the argument budget.
pub struct RegistryInputs {
  /// The static template (placeholders unbaked). The dedup walk
  /// reads it for `Event` commands, and the handler rebuilds the
  /// command stream from it whenever a list slot changes.
  pub base: Vec<UiCommand>,
  /// Decoded list bindings (empty for a list-free template).
  pub lists: Vec<ListBindingDecoded>,
  /// Decoded attribute bindings (empty when none).
  pub attrs: Vec<AttrBindingDecoded>,
  /// The `TextBinding` array pointer + count.
  pub bindings_ptr: SendPtr<*const TextBinding>,
  pub bindings_count: usize,
  /// Per-event update report the view layer reads after dispatch.
  pub report: Arc<Mutex<UpdateReport>>,
  /// Decoded tier-2 conditionals (empty when none).
  pub conditionals: Vec<ConditionalDecoded>,
  /// Decoded computed `{expr}` bindings (empty when none).
  pub computed: Vec<ComputedBindingDecoded>,
}

/// Build an `EventRegistry` whose callbacks dispatch through
/// `ctx.handle_event` AND, after the dispatcher returns, refresh
/// only the reactive bindings whose state slots the handler
/// actually wrote. Walks the base template left-to-right,
/// assigns each unique handler name a sequential `u32` index —
/// the codegen-side dispatcher uses the same dedupe-by-first-
/// seen-name scheme, so the indices line up automatically.
///
/// The `TextBinding` array is folded once into a [`BindingGraph`]
/// reverse index; each handler then drains the dirty set written
/// by `zo_state_set` and refreshes only those slots' commands —
/// O(written), not O(all bindings). A write to a list's items
/// slot instead rebuilds the whole stream (the splice shifts
/// indices, so the fine-grained path can't apply there).
pub fn build_registry(
  dispatch: SendPtr<Dispatch>,
  shared_cmds: Arc<Mutex<Vec<UiCommand>>>,
  inputs: RegistryInputs,
) -> EventRegistry {
  let RegistryInputs {
    base,
    lists,
    attrs,
    bindings_ptr,
    bindings_count,
    report,
    conditionals,
    computed,
  } = inputs;
  let mut registry = EventRegistry::new();

  // Last-rendered item keys per list, diffed against the next
  // write. Seeded from the current state so the first event diffs
  // against the initial render, not an empty list.
  let list_keys: Arc<Mutex<Vec<Vec<String>>>> =
    Arc::new(Mutex::new(lists.iter().map(list_item_keys).collect()));
  let conditionals = Arc::new(conditionals);
  let computed = Arc::new(computed);
  let mut seen: HashSet<String> = HashSet::new();
  let mut handler_idx: u32 = 0;

  // One reverse index for every handler — the binding tables are
  // immutable for the program's life, so build it once.
  let (graph, slot_kinds) = unsafe {
    build_binding_graph(GraphInputs {
      text_ptr: bindings_ptr.0,
      text_count: bindings_count,
      attrs: &attrs,
      computed: computed.as_slice(),
      lists: &lists,
      conditionals: conditionals.as_slice(),
    })
  };
  let graph = Arc::new(graph);
  let slot_kinds = Arc::new(slot_kinds);
  let base = Arc::new(base);
  let lists = Arc::new(lists);
  let attrs = Arc::new(attrs);

  // Register handlers from the base stream AND every list item recipe —
  // a per-row control's `@click` handler lives in the list recipe, not
  // the base, so a base-only scan left it unregistered and its dispatch
  // a silent no-op.
  let base_handlers = base.iter().map(|cmd| (cmd, None));
  let list_handlers = lists.iter().enumerate().flat_map(|(ordinal, list)| {
    let owner = ListOwner {
      ordinal: ordinal as u32,
      items_slot: list.items_slot,
    };

    list.recipe.iter().map(move |cmd| (cmd, Some(owner)))
  });

  for (cmd, owner) in base_handlers.chain(list_handlers) {
    let UiCommand::Event {
      handler,
      event_kind,
      ..
    } = cmd
    else {
      continue;
    };

    // `__zo_item_closure_<field>` handlers invoke the firing row's own
    // stored closure (boxed at field `N`), not a compiled named handler.
    // Each list registers its own, under the name its rows carry: the
    // closure is read from that list's rows.
    let closure_field = zo_ui_protocol::list_item_closure_field(handler);
    let closure_slot = owner.map_or(0, |owner| owner.items_slot);

    let handler = owner
      .and_then(|owner| {
        zo_ui_protocol::list_item_closure_handler_in(handler, owner.ordinal)
      })
      .unwrap_or_else(|| handler.clone());

    if !seen.insert(handler.clone()) {
      continue;
    }

    let idx = handler_idx;
    let kind_u32 = *event_kind as u32;
    // Capture `SendPtr` directly — the wrapper is Send, the bare
    // fn pointer isn't. The graph / is_str / base / lists are
    // plain `Arc`s (Send + Sync), so they cross in freely.
    let dispatch_send = dispatch;
    let bindings_send = bindings_ptr;
    let cmds_arc = Arc::clone(&shared_cmds);
    let graph = Arc::clone(&graph);
    let slot_kinds = Arc::clone(&slot_kinds);
    let base = Arc::clone(&base);
    let lists = Arc::clone(&lists);
    let attrs = Arc::clone(&attrs);
    let report = Arc::clone(&report);
    let list_keys = Arc::clone(&list_keys);
    let conditionals = Arc::clone(&conditionals);
    let computed = Arc::clone(&computed);
    let cb: EventHandler = Box::new(move |payload| {
      // RFC 2229 disjoint captures would otherwise pull
      // `dispatch_send.0` / `bindings_send.0` directly into the
      // closure type, defeating `SendPtr`'s wrapper-level `Send`.
      // Reference each binding whole to force whole captures.
      let _ = (&dispatch_send, &bindings_send);

      // `event_holder` IS the `Event { value: str }` struct
      // — one 8-byte field holding a pointer to the
      // length-prefixed payload buffer. Both live on this
      // stack frame for the call's duration; the closure
      // copies via `zo_state_set_str` if it wants to keep
      // the value past the call.
      let payload_buf = encode_length_prefixed(payload.value.as_bytes());
      let event_holder: u64 = payload_buf.as_ptr() as u64;

      match closure_field {
        Some(field) => {
          let row = zo_event_row();

          if row >= 0 {
            let box_ptr = arr_rows_state()
              .lock()
              .unwrap()
              .get(closure_slot as usize)
              .and_then(|rows| rows.get(row as usize))
              .and_then(|fields| fields.get(field as usize))
              .map(|fv| fv.as_i64())
              .unwrap_or(0) as u64;

            // Tag-test the stored `Fn` value, mirroring codegen's
            // `CallIndirect`: a capturing closure is a heap box with
            // the low bit set; a non-capturing closure / `fun` ref is
            // a bare, even code pointer.
            if box_ptr & closure_box::TAG != 0 {
              let env = box_ptr & !closure_box::TAG;

              // SAFETY: `env` is a program-allocated closure box
              // (this dylib shares the program's address space).
              // Its code-pointer slot holds an `extern "C" fn(u64)`
              // (env-last), emitted by codegen's `MakeClosure`; the box
              // outlives this call (it lives in the row's `Fn` field).
              // The tag bit guaranteed `env != 0`.
              unsafe {
                let code_ptr =
                  *((env + closure_box::CODE_PTR_OFFSET as u64) as *const u64);
                let invoke: extern "C" fn(u64) = std::mem::transmute(code_ptr);

                invoke(env);
              }
            } else if box_ptr != 0 {
              // SAFETY: a non-capturing closure / `fun` reference
              // lowers to a bare, even code pointer with an
              // `extern "C" fn()` signature (no environment). The
              // `!= 0` guard rules out an unset field.
              unsafe {
                let invoke: extern "C" fn() = std::mem::transmute(box_ptr);

                invoke();
              }
            }
          }
        }
        None => unsafe {
          (dispatch_send.0)(
            idx,
            kind_u32,
            &event_holder as *const u64 as *const u8,
          )
        },
      }

      // The dispatcher's `zo_state_set` / `zo_state_arr_push`
      // calls marked every written slot. Drain them: a write to a
      // list's items slot reshapes the stream (rebuild from
      // base); otherwise patch only the dirtied text/attr
      // commands in place — a no-op write leaves them identical.
      let mut written = Vec::new();

      drain_dirty(&mut written);

      // One reverse-index walk selects every binding the write
      // drives; the per-kind O(N) scans (computed, attr, list,
      // conditional) collapse into an O(affected) lookup.
      let mut selected = SelectedBindings::default();

      graph.collect(&written, &mut selected);

      let hits_list = !selected.lists.is_empty();
      let hits_conditional = !selected.conditionals.is_empty();
      let mut cmds = cmds_arc.lock().unwrap_or_else(|e| e.into_inner());

      if hits_list || hits_conditional {
        // Keyed diff per written list: same item count means the
        // stream keeps its shape (fixed stride per item), so the
        // write patches in place — only the changed commands mark
        // touched and the view skips the rebuild. A length change
        // shifts every index after the splice; report it
        // structural and carry the edit script for view layers
        // that can apply it.
        let mut keys = list_keys.lock().unwrap_or_else(|e| e.into_inner());
        let mut edits = Vec::new();
        let mut shape_kept = true;
        // The edited list's item count BEFORE this event — a multi-edit
        // that removes every item (a full replace) leaves no survivor to
        // anchor an incremental insert on, so it must rebuild.
        // Meaningful only for a single-list edit (the fast-path case).
        let mut edited_old_len = 0;

        for (list_idx, list) in lists.iter().enumerate() {
          if !written.contains(&list.items_slot) {
            continue;
          }

          let new_items = list_item_keys(list);
          let old_items = keys.get(list_idx).cloned().unwrap_or_default();

          edited_old_len = old_items.len();

          if old_items.len() != new_items.len() {
            shape_kept = false;
          }

          edits.push((list_idx, reconcile_list(&old_items, &new_items)));

          if list_idx >= keys.len() {
            keys.resize(list_idx + 1, Vec::new());
          }

          keys[list_idx] = new_items;
        }

        let rebuilt = unsafe {
          rebuild_with_regions(RebuildInputs {
            base: base.as_slice(),
            text_bindings_ptr: bindings_send.0,
            text_bindings_count: bindings_count,
            attrs: attrs.as_slice(),
            lists: lists.as_slice(),
            conditionals: conditionals.as_slice(),
            computed: computed.as_slice(),
          })
        };

        let mut report = report.lock().unwrap_or_else(|e| e.into_inner());

        // The one list this event edited, if exactly one, paired with
        // its CURRENT first-item command position. `cmd_idx` is the base
        // anchor (a single placeholder); each earlier list rendered to
        // `items * stride` commands past that placeholder, so a later
        // list's items sit that much further along — the offset that
        // makes the fast paths work with several lists in one template.
        let edited_list = if let [(list_idx, _)] = edits.as_slice() {
          let k = *list_idx;

          // A list's items start where its placeholder now sits:
          // past every earlier list's items and past the branch each
          // earlier conditional renders.
          let live = LivePositions::of_stream(&conditionals, &lists, &keys);

          Some((k, live.of(lists[k].cmd_idx)))
        } else {
          None
        };

        // Single edited-list fast paths, tried in precedence order:
        // tail append, pop, mid-insert, reorder (each unambiguous only
        // once the earlier shapes declined), then length-changing
        // multi-edit. The first hit is this event's delta; no hit
        // falls to `Rebuild` / `InPlace` after the shape check below.
        let fast_path = edited_list.and_then(|(k, cmd_idx)| {
          let stride = lists[k].recipe.len();
          let script = edits[0].1.as_slice();

          compute_appended(cmd_idx, stride, keys[k].len(), script)
            .map(ViewDelta::Appended)
            .or_else(|| {
              compute_removed(cmd_idx, stride, script).map(ViewDelta::Removed)
            })
            .or_else(|| {
              compute_inserted(cmd_idx, stride, script).map(ViewDelta::Inserted)
            })
            .or_else(|| {
              compute_moved(cmd_idx, stride, script).map(ViewDelta::Moved)
            })
            .or_else(|| {
              // Multi-edit only when the item count actually changed —
              // a same-length reorder / reassign rides `touched`.
              if shape_kept {
                return None;
              }

              let ops = compute_list_ops(cmd_idx, stride, script);
              let removes = ops
                .iter()
                .filter(|op| matches!(op, ListViewOp::Remove { .. }))
                .count();
              let inserts = ops.len() - removes;

              // A full clear-then-refill empties the list mid-sequence,
              // so an insert has no live neighbour to anchor on —
              // rebuild.
              if inserts > 0 && removes >= edited_old_len {
                None
              } else {
                Some(ViewDelta::MultiEdit(ops))
              }
            })
        });

        report.list_edits = edits;

        if shape_kept && rebuilt.len() == cmds.len() {
          // Only a same-length delta (a reorder) can hold here; the
          // text diffs land in `touched` either way.
          report.delta = fast_path.unwrap_or_default();
          report.touched.clear();
          report.touched.ensure(rebuilt.len());

          for (idx, (old, new)) in cmds.iter().zip(&rebuilt).enumerate() {
            if old != new {
              report.touched.mark(idx as u32);
            }
          }
        } else {
          report.delta = fast_path.unwrap_or(ViewDelta::Rebuild);
          report.touched.clear();
        }

        *cmds = rebuilt;
      } else {
        let mut touched = DirtyCommands::with_capacity(cmds.len());

        // The bindings name commands by their position in the static
        // template. The live stream is longer wherever a list or a
        // conditional was expanded, so each position is moved past
        // the growth before it.
        let live = {
          let keys = list_keys.lock().unwrap_or_else(|e| e.into_inner());

          LivePositions::of_stream(&conditionals, &lists, &keys)
        };

        refresh_dirty(
          &graph,
          &written,
          &[],
          RefreshTarget {
            cmds: &mut cmds,
            out: &mut touched,
            position: &|base| live.of(base as usize) as u32,
          },
          |slot| {
            state_slot_text(
              slot,
              slot_kinds
                .get(slot as usize)
                .copied()
                .unwrap_or(SlotKind::Int),
            )
          },
        );

        // Re-apply only the attr bindings the write drove (e.g.
        // `value={input_val}` after `input_val = ""`); the view
        // re-reads each even though no text moved.
        for &attr_id in &selected.attrs {
          let attr = &attrs[attr_id as usize];

          let at = live.of(attr.cmd_idx);

          apply_one_attr(&mut cmds, attr, at);
          touched.mark(at as u32);
        }

        // Recompute only the computed `{expr}` bindings the write
        // drove, then mark each bound command touched.
        for &computed_id in &selected.computed {
          let binding = &computed[computed_id as usize];

          let at = live.of(binding.cmd_idx);

          recompute_computed(&mut cmds, binding, at);
          touched.mark(at as u32);
        }

        let mut report = report.lock().unwrap_or_else(|e| e.into_inner());

        // One delta per event: this overwrite is what retires a prior
        // event's structural hint — nothing stale can survive it.
        report.delta = ViewDelta::InPlace;
        report.touched = touched;
      }
    });

    registry.register(handler, cb);
    handler_idx += 1;
  }

  registry
}

#[cfg(test)]
mod tests {
  use super::*;

  use crate::render::EventPayload;

  use zo_ui_protocol::{ElementTag, EventKind, UiCommand};

  // Decision-layer proofs: the view hint a runtime trusts (`removed` /
  // `appended`) matches the keyed edit script, before any view code.

  #[test]
  fn compute_removed_maps_pop_to_its_command_block() {
    // List anchored at command 1, 3 commands per item; pop item 2.
    let edits = [ListEdit::Remove { from: 2 }];
    let block = compute_removed(1, 3, &edits).expect("a single Remove");

    assert_eq!(block.at, 1 + 2 * 3, "item 2's root command");
    assert_eq!(block.count, 3, "one item's stride");
  }

  #[test]
  fn compute_removed_none_for_non_single_remove() {
    assert!(compute_removed(1, 3, &[]).is_none());
    assert!(compute_removed(1, 3, &[ListEdit::Insert { to: 0 }]).is_none());
    assert!(
      compute_removed(
        1,
        3,
        &[ListEdit::Remove { from: 0 }, ListEdit::Remove { from: 1 }],
      )
      .is_none(),
      "multi-remove rebuilds",
    );
  }

  #[test]
  fn compute_appended_maps_tail_push_to_the_new_block() {
    // Two items existed; push one at the tail (new index 2).
    let edits = [ListEdit::Insert { to: 2 }];
    let block = compute_appended(1, 3, 3, &edits).expect("a tail insert");

    assert_eq!(block.at, 1 + 2 * 3, "after the two existing items");
    assert_eq!(block.count, 3);
  }

  #[test]
  fn compute_appended_none_for_a_non_tail_insert() {
    // Insert at the front of a 3-item result — not a tail push.
    assert!(compute_appended(1, 3, 3, &[ListEdit::Insert { to: 0 }]).is_none());
  }

  #[test]
  fn compute_inserted_maps_mid_insert_to_its_command_block() {
    // List anchored at command 1, 3 commands per item; insert at
    // index 2 — the new item's block lands at item 2.
    let edits = [ListEdit::Insert { to: 2 }];
    let block = compute_inserted(1, 3, &edits).expect("a single Insert");

    assert_eq!(block.at, 1 + 2 * 3, "item 2's root command");
    assert_eq!(block.count, 3, "one item's stride");
  }

  #[test]
  fn compute_inserted_none_for_non_single_insert() {
    assert!(compute_inserted(1, 3, &[]).is_none());
    assert!(compute_inserted(1, 3, &[ListEdit::Remove { from: 0 }]).is_none());
    assert!(
      compute_inserted(
        1,
        3,
        &[ListEdit::Insert { to: 0 }, ListEdit::Insert { to: 1 }],
      )
      .is_none(),
      "multi-insert rebuilds",
    );
  }

  #[test]
  fn compute_moved_maps_reorder_to_its_blocks() {
    // List anchored at command 1, 3 commands per item; move item 2 to
    // the front (index 0).
    let edits = [ListEdit::Move { from: 2, to: 0 }];
    let block = compute_moved(1, 3, &edits).expect("a single Move");

    assert_eq!(block.from_at, 1 + 2 * 3, "item 2's old block");
    assert_eq!(block.to_at, 1, "its new block at the front (item 0)");
    assert_eq!(block.count, 3, "one item's stride");
  }

  #[test]
  fn compute_moved_none_for_non_single_move() {
    assert!(compute_moved(1, 3, &[]).is_none());
    assert!(compute_moved(1, 3, &[ListEdit::Insert { to: 0 }]).is_none());
    assert!(
      compute_moved(
        1,
        3,
        &[
          ListEdit::Move { from: 0, to: 2 },
          ListEdit::Move { from: 2, to: 0 },
        ],
      )
      .is_none(),
      "multi-move rebuilds",
    );
  }

  #[test]
  fn compute_list_ops_removes_descending_then_inserts_ascending() {
    // Multi-remove: drop items 2 and 4 — removes emit highest-first so
    // lower blocks keep their command positions.
    let script = [ListEdit::Remove { from: 2 }, ListEdit::Remove { from: 4 }];

    assert_eq!(
      compute_list_ops(1, 3, &script),
      vec![
        ListViewOp::Remove {
          at: 1 + 4 * 3,
          count: 3
        },
        ListViewOp::Remove {
          at: 1 + 2 * 3,
          count: 3
        },
      ]
    );

    // Multi-insert: add at 2 and 4 — inserts emit lowest-first so the
    // list rebuilds front to back.
    let script = [ListEdit::Insert { to: 4 }, ListEdit::Insert { to: 2 }];

    assert_eq!(
      compute_list_ops(1, 3, &script),
      vec![
        ListViewOp::Insert {
          at: 1 + 2 * 3,
          count: 3,
          index: 2
        },
        ListViewOp::Insert {
          at: 1 + 4 * 3,
          count: 3,
          index: 4
        },
      ]
    );
  }

  #[test]
  fn compute_list_ops_lowers_move_and_mixes() {
    // A `Move` lowers to a remove at its old index + an insert at the
    // new one.
    assert_eq!(
      compute_list_ops(1, 3, &[ListEdit::Move { from: 4, to: 2 }]),
      vec![
        ListViewOp::Remove {
          at: 1 + 4 * 3,
          count: 3
        },
        ListViewOp::Insert {
          at: 1 + 2 * 3,
          count: 3,
          index: 2
        },
      ]
    );

    // Mixed remove + inserts: removes (descending) then inserts
    // (ascending).
    let script = [
      ListEdit::Remove { from: 2 },
      ListEdit::Insert { to: 4 },
      ListEdit::Insert { to: 2 },
    ];

    assert_eq!(
      compute_list_ops(1, 3, &script),
      vec![
        ListViewOp::Remove {
          at: 1 + 2 * 3,
          count: 3
        },
        ListViewOp::Insert {
          at: 1 + 2 * 3,
          count: 3,
          index: 2
        },
        ListViewOp::Insert {
          at: 1 + 4 * 3,
          count: 3,
          index: 4
        },
      ]
    );
  }

  #[test]
  fn compute_list_ops_replay_reconstructs_the_list() {
    // Model each item as one command (anchor 0, stride 1) so an op's
    // command position is its item index. Replaying the lowered ops —
    // removes (descending) then inserts (ascending, reading the new
    // stream) — must turn old into new for any script, proving the
    // lowering and ordering are correct.
    fn replay(old: &[char], new: &[char], script: &[ListEdit]) -> Vec<char> {
      let mut stream = old.to_vec();

      for op in compute_list_ops(0, 1, script) {
        match op {
          ListViewOp::Remove { at, .. } => {
            stream.remove(at);
          }
          ListViewOp::Insert { at, .. } => {
            stream.insert(at, new[at]);
          }
        }
      }

      stream
    }

    // Multi-remove: drop b and d.
    assert_eq!(
      replay(
        &['a', 'b', 'c', 'd', 'e'],
        &['a', 'c', 'e'],
        &[ListEdit::Remove { from: 1 }, ListEdit::Remove { from: 3 }],
      ),
      vec!['a', 'c', 'e'],
    );

    // Multi-insert: add b and d.
    assert_eq!(
      replay(
        &['a', 'c', 'e'],
        &['a', 'b', 'c', 'd', 'e'],
        &[ListEdit::Insert { to: 1 }, ListEdit::Insert { to: 3 }],
      ),
      vec!['a', 'b', 'c', 'd', 'e'],
    );

    // Mixed: b → X (remove + insert) plus a tail append.
    assert_eq!(
      replay(
        &['a', 'b', 'c'],
        &['a', 'x', 'c', 'f'],
        &[
          ListEdit::Remove { from: 1 },
          ListEdit::Insert { to: 1 },
          ListEdit::Insert { to: 3 },
        ],
      ),
      vec!['a', 'x', 'c', 'f'],
    );

    // A move lowered to remove + insert.
    assert_eq!(
      replay(
        &['a', 'b', 'c'],
        &['c', 'a', 'b'],
        &[ListEdit::Move { from: 2, to: 0 }],
      ),
      vec!['c', 'a', 'b'],
    );
  }

  #[test]
  fn live_positions_offset_later_lists_by_earlier_sizes() {
    let recipe = |n: usize| vec![UiCommand::Text(String::new()); n];
    // List 0: base anchor 1, 2 commands per item. List 1: base anchor
    // 2, 3 commands per item.
    let lists = vec![
      ListBindingDecoded {
        cmd_idx: 1,
        items_slot: 0,
        recipe: recipe(2),
      },
      ListBindingDecoded {
        cmd_idx: 2,
        items_slot: 1,
        recipe: recipe(3),
      },
    ];
    let keys = vec![
      vec!["a".to_string(), "b".to_string(), "c".to_string()],
      vec!["x".to_string()],
    ];

    let live = LivePositions::of_stream(&[], &lists, &keys);

    // The first list stays at its base anchor.
    assert_eq!(live.of(lists[0].cmd_idx), 1);
    // The second shifts by list 0's rendered length (3 items * 2)
    // past its single placeholder command.
    assert_eq!(live.of(lists[1].cmd_idx), 2 + (3 * 2 - 1));
  }

  #[test]
  fn live_positions_follow_the_branch_a_conditional_renders() {
    let _serial = state_lock();

    zo_state_init(322);

    // A conditional of one template command at 1, then a list at 5.
    let conditional = ConditionalDecoded {
      cmd_idx: 1,
      len: 1,
      slot: 321,
      payload: zo_ui_protocol::ConditionalPayload {
        on_true: vec![UiCommand::Text(String::new()); 4],
        true_text: Vec::new(),
        on_false: vec![UiCommand::Text(String::new()); 1],
        false_text: Vec::new(),
      },
    };

    let lists = vec![ListBindingDecoded {
      cmd_idx: 5,
      items_slot: 0,
      recipe: vec![UiCommand::Text(String::new()); 2],
    }];
    let keys = vec![vec!["a".to_string(), "b".to_string()]];

    zo_state_set(321, 0);

    let closed = LivePositions::of_stream(
      std::slice::from_ref(&conditional),
      &lists,
      &keys,
    );

    assert_eq!(closed.of(5), 5, "the short branch is the template's length");
    assert_eq!(closed.of(6), 6 + (2 * 2 - 1), "past the list's two items");

    zo_state_set(321, 1);

    let open = LivePositions::of_stream(
      std::slice::from_ref(&conditional),
      &lists,
      &keys,
    );

    assert_eq!(open.of(1), 1, "the conditional itself does not move");
    assert_eq!(open.of(5), 5 + 3, "the long branch pushes the list");
    assert_eq!(open.of(6), 6 + 3 + 3);
  }

  /// Serializes tests that touch the process-global state cells.
  /// `drain_dirty` empties the WHOLE dirty set, so two tests
  /// draining in parallel steal each other's marks — unique slot
  /// ids alone can't prevent that.
  fn state_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
  }

  fn empty_ctx_with_template(bytes: *const u8, len: usize) -> ZoRuntimeContext {
    ZoRuntimeContext {
      template_ptr: bytes,
      template_len: len,
      handle_event: None,
      text_bindings_ptr: std::ptr::null(),
      text_bindings_count: 0,
      list_bindings_ptr: std::ptr::null(),
      list_bindings_count: 0,
      attr_bindings_ptr: std::ptr::null(),
      attr_bindings_count: 0,
      conditional_bindings_ptr: std::ptr::null(),
      conditional_bindings_count: 0,
      computed_bindings_ptr: std::ptr::null(),
      computed_bindings_count: 0,
    }
  }

  #[test]
  fn empty_static_matches_encoded_empty() {
    // The out-of-range fallback in `zo_state_get_str` is
    // hand-rolled (`[u8; 9]` of zeros) instead of going
    // through `encode_length_prefixed(b"")` so the function
    // can return a `'static` pointer without `OnceLock`.
    // Lockstep with the encoder via this assertion — if
    // the prefix layout ever changes (e.g. 4-byte length)
    // the static silently desyncs without it.
    let encoded = encode_length_prefixed(b"");

    let fallback = unsafe {
      slice::from_raw_parts(zo_state_get_str(u32::MAX), encoded.len())
    };

    assert_eq!(fallback, encoded.as_slice());
  }

  #[test]
  fn text_binding_layout_matches_codegen_pack() {
    // Codegen serialises 16 bytes per entry: cmd_idx@0,
    // slot_id@4, slot_kind@8, _pad@12. If this drifts, the
    // binding pointer the runtime decodes will misalign
    // and the wrong slot/kind will land per binding.
    use std::mem::{align_of, offset_of, size_of};

    assert_eq!(size_of::<TextBinding>(), 16);
    assert_eq!(align_of::<TextBinding>(), 4);
    assert_eq!(offset_of!(TextBinding, cmd_idx), 0);
    assert_eq!(offset_of!(TextBinding, slot_id), 4);
    assert_eq!(offset_of!(TextBinding, slot_kind), 8);
    assert_eq!(offset_of!(TextBinding, _pad), 12);
  }

  #[test]
  fn decode_template_round_trip() {
    let cmds = vec![
      UiCommand::Element {
        tag: ElementTag::Button,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Text("hello".into()),
      UiCommand::EndElement,
    ];

    let bytes = codec::encode(&cmds).unwrap();
    let ctx = empty_ctx_with_template(bytes.as_ptr(), bytes.len());

    let decoded = unsafe { decode_template(&ctx) }.unwrap();

    assert_eq!(decoded, cmds);
  }

  #[test]
  fn decode_template_rejects_garbage() {
    // Random bytes don't encode any command stream.
    let garbage = [0xFFu8, 0xFE, 0xFD, 0xFC];
    let ctx = empty_ctx_with_template(garbage.as_ptr(), garbage.len());

    assert!(unsafe { decode_template(&ctx) }.is_err());
  }

  #[test]
  fn refresh_bindings_replaces_text_from_state() {
    let _serial = state_lock();
    let state = [42i64];
    let str_state: Vec<Vec<u8>> = vec![vec![]];
    let mut cmds = vec![
      UiCommand::Text("0".into()),
      UiCommand::Text("ignored".into()),
    ];
    let bindings = [TextBinding {
      cmd_idx: 0,
      slot_id: 0,
      slot_kind: 0,
      _pad: 0,
    }];

    unsafe {
      refresh_bindings(
        &state,
        &str_state,
        bindings.as_ptr(),
        bindings.len(),
        &mut cmds,
      );
    }

    assert_eq!(cmds[0], UiCommand::Text("42".into()));
    // Untouched binding leaves the second Text alone.
    assert_eq!(cmds[1], UiCommand::Text("ignored".into()));
  }

  #[test]
  fn refresh_bindings_replaces_text_from_str_state() {
    let _serial = state_lock();
    let state: [i64; 1] = [0];
    let str_state: Vec<Vec<u8>> = vec![encode_length_prefixed(b"hello")];
    let mut cmds = vec![UiCommand::Text("".into())];
    let bindings = [TextBinding {
      cmd_idx: 0,
      slot_id: 0,
      slot_kind: 1,
      _pad: 0,
    }];

    unsafe {
      refresh_bindings(
        &state,
        &str_state,
        bindings.as_ptr(),
        bindings.len(),
        &mut cmds,
      );
    }

    assert_eq!(cmds[0], UiCommand::Text("hello".into()));
  }

  #[test]
  fn refresh_bindings_handles_null_pointers() {
    let state: [i64; 0] = [];
    let str_state: Vec<Vec<u8>> = vec![];
    let mut cmds = vec![UiCommand::Text("safe".into())];

    unsafe {
      refresh_bindings(&state, &str_state, std::ptr::null(), 0, &mut cmds)
    };

    assert_eq!(cmds[0], UiCommand::Text("safe".into()));
  }

  #[test]
  fn refresh_bindings_skips_oob_indices() {
    let state = [1i64];
    let str_state: Vec<Vec<u8>> = vec![vec![]];
    let mut cmds = vec![UiCommand::Text("only".into())];
    let bindings = [
      // Out-of-range cmd_idx — should be skipped.
      TextBinding {
        cmd_idx: 5,
        slot_id: 0,
        slot_kind: 0,
        _pad: 0,
      },
      // Out-of-range slot_id — should be skipped.
      TextBinding {
        cmd_idx: 0,
        slot_id: 10,
        slot_kind: 0,
        _pad: 0,
      },
    ];

    unsafe {
      refresh_bindings(
        &state,
        &str_state,
        bindings.as_ptr(),
        bindings.len(),
        &mut cmds,
      );
    }

    // Neither binding applied; original content preserved.
    assert_eq!(cmds[0], UiCommand::Text("only".into()));
  }

  #[test]
  fn a_str_handed_out_survives_every_later_write() {
    let _serial = state_lock();
    zo_state_init(212);

    let first = encode_length_prefixed(b"first value");

    unsafe { zo_state_set_str(211, first.as_ptr()) };

    let held = zo_state_get_str(211);

    for value in [&b"second"[..], b"third", b"fourth value"] {
      let encoded = encode_length_prefixed(value);

      unsafe { zo_state_set_str(211, encoded.as_ptr()) };
    }

    assert_eq!(unsafe { read_length_prefixed(held) }, b"first value");
    assert_eq!(
      unsafe { read_length_prefixed(zo_state_get_str(211)) },
      b"fourth value",
    );
  }

  #[test]
  fn a_write_lends_nothing_until_the_next_read() {
    let _serial = state_lock();
    zo_state_init(214);

    let encoded = encode_length_prefixed(b"one");

    unsafe { zo_state_set_str(213, encoded.as_ptr()) };

    assert!(!STR_LENT.lock().unwrap().get(213).copied().unwrap_or(false));

    zo_state_get_str(213);

    assert!(STR_LENT.lock().unwrap()[213]);

    unsafe { zo_state_set_str(213, encoded.as_ptr()) };

    assert!(!STR_LENT.lock().unwrap()[213], "the new buffer is not lent");
  }

  #[test]
  fn state_set_get_str_round_trip() {
    let _serial = state_lock();
    zo_state_init(202);

    let payload = encode_length_prefixed(b"world");

    unsafe { zo_state_set_str(201, payload.as_ptr()) };

    let p = zo_state_get_str(201);

    let bytes = unsafe { read_length_prefixed(p) };

    assert_eq!(bytes, b"world");
    // Out-of-range reads return the static empty buffer
    // (length 0) rather than null/segfaulting.
    let q = zo_state_get_str(99999);
    let bytes = unsafe { read_length_prefixed(q) };

    assert_eq!(bytes, b"");
  }

  #[test]
  fn struct_set_sizes_the_cell_marks_it_dirty_and_round_trips() {
    let _serial = state_lock();
    zo_state_init(303);

    let mut scratch = Vec::new();

    drain_dirty(&mut scratch);

    let staging = zo_state_stage_struct(2);

    unsafe {
      staging.write(7);
      staging.add(1).write(5_000_000_000);
    }

    zo_state_set_struct(302, 2);

    let mut written = Vec::new();

    drain_dirty(&mut written);

    assert!(written.contains(&302));

    let read = zo_state_get_struct(302, 2);

    assert_eq!(unsafe { read.read() }, 7);
    assert_eq!(unsafe { read.add(1).read() }, 5_000_000_000);
  }

  #[test]
  fn struct_cell_address_is_stable_across_writes() {
    let _serial = state_lock();
    zo_state_init(305);

    unsafe { zo_state_stage_struct(4).add(3).write(9) };

    let first = zo_state_set_struct(304, 4);

    unsafe { zo_state_stage_struct(4).add(3).write(10) };

    let second = zo_state_set_struct(304, 4);
    let read = zo_state_get_struct(304, 4);

    assert_eq!(first, second, "a second write must not move the cell");
    assert_eq!(first, read);
    assert_eq!(unsafe { read.add(3).read() }, 10);
  }

  #[test]
  fn struct_staging_keeps_the_cell_readable_until_the_commit() {
    let _serial = state_lock();
    zo_state_init(311);

    unsafe {
      let staging = zo_state_stage_struct(2);

      staging.write(1);
      staging.add(1).write(2);
    }

    let cell = zo_state_set_struct(310, 2);

    // A swap built from the cell's own words: both are read
    // before either is written.
    unsafe {
      let staging = zo_state_stage_struct(2);

      staging.write(cell.add(1).read());
      staging.add(1).write(cell.read());
    }

    assert_eq!(unsafe { cell.read() }, 1, "staging leaves the cell alone");

    zo_state_set_struct(310, 2);

    assert_eq!(unsafe { cell.read() }, 2);
    assert_eq!(unsafe { cell.add(1).read() }, 1);
  }

  #[test]
  fn struct_get_marks_the_slot_dirty() {
    let _serial = state_lock();
    zo_state_init(313);

    let mut scratch = Vec::new();

    drain_dirty(&mut scratch);
    zo_state_get_struct(312, 1);

    let mut written = Vec::new();

    drain_dirty(&mut written);

    assert!(written.contains(&312));
  }

  #[test]
  fn struct_get_of_an_unseeded_slot_is_zeroed_and_writable() {
    let _serial = state_lock();
    zo_state_init(307);

    let in_range = zo_state_get_struct(306, 3);

    for word in 0..3 {
      assert_eq!(unsafe { in_range.add(word).read() }, 0);
    }

    unsafe { in_range.add(2).write(11) };

    assert_eq!(unsafe { zo_state_get_struct(306, 3).add(2).read() }, 11);

    // Past every declared slot: the store grows.
    let past = zo_state_get_struct(40_000, 2);

    unsafe { past.add(1).write(13) };

    assert_eq!(unsafe { zo_state_get_struct(40_000, 2).add(1).read() }, 13);
  }

  #[test]
  fn struct_cell_is_word_aligned() {
    let _serial = state_lock();
    zo_state_init(309);

    let cell = zo_state_set_struct(308, 1);

    assert_eq!(cell as usize % std::mem::align_of::<u64>(), 0);
  }

  #[test]
  fn state_get_set_round_trip() {
    let _serial = state_lock();
    // Slot 100 to avoid contention with other tests
    // using low slots (cargo runs tests in parallel and
    // STATE is a process-global `OnceLock<Mutex<Vec>>`).
    zo_state_init(101);
    zo_state_set(100, 99);

    assert_eq!(zo_state_get(100), 99);
    // Out-of-range reads return 0, never panic.
    assert_eq!(zo_state_get(9999), 0);
  }

  #[test]
  fn state_set_marks_dirty_and_drain_clears() {
    let _serial = state_lock();
    // Slot 305 is unique to this test, so no parallel test
    // marks it: the global DIRTY set is process-wide, but
    // only this test touches 305 — assertions stay robust.
    zo_state_init(400);

    let mut drained = Vec::new();
    // Clear whatever earlier writes in this test process left.
    drain_dirty(&mut drained);
    drained.clear();

    zo_state_set(305, 7);
    zo_state_set_str_slot(306, b"hi");

    drain_dirty(&mut drained);

    assert!(drained.contains(&305), "scalar write marks its slot");
    assert!(drained.contains(&306), "string write marks its slot");

    // Drain cleared the set: a second drain no longer reports
    // 305/306 (no test re-marks those slots).
    let mut again = Vec::new();
    drain_dirty(&mut again);

    assert!(!again.contains(&305), "drain clears the dirty bit");
    assert!(!again.contains(&306), "drain clears the dirty bit");
  }

  #[test]
  fn arr_state_push_len_items_and_dirty() {
    let _serial = state_lock();
    // Slot 410 is unique to this test — the global ARR_STATE is
    // process-wide, but nothing else touches 410.
    zo_state_init(420);

    let mut scratch = Vec::new();
    drain_dirty(&mut scratch);
    scratch.clear();

    let a = encode_length_prefixed(b"alpha");
    let b = encode_length_prefixed(b"beta");

    unsafe {
      zo_state_arr_push(410, a.as_ptr());
      zo_state_arr_push(410, b.as_ptr());
    }

    assert_eq!(zo_state_arr_len(410), 2);
    assert_eq!(
      arr_slot_items(410),
      vec!["alpha".to_string(), "beta".to_string()]
    );

    drain_dirty(&mut scratch);
    assert!(scratch.contains(&410), "array push marks its slot dirty");

    // Out-of-range array ops are safe no-ops.
    unsafe { zo_state_arr_push(999_999, a.as_ptr()) };
    assert_eq!(zo_state_arr_len(999_999), 0);
    assert!(arr_slot_items(999_999).is_empty());
  }

  #[test]
  fn render_list_substitutes_sentinel_per_item() {
    use zo_ui_protocol::LIST_ITEM_SENTINEL;

    // Recipe for `<li>{t}</li>`.
    let li = || UiCommand::Element {
      tag: ElementTag::Li,
      attrs: vec![],
      self_closing: false,
    };
    let recipe = vec![
      li(),
      UiCommand::Text(LIST_ITEM_SENTINEL.to_string()),
      UiCommand::EndElement,
    ];

    let items = vec!["a".to_string(), "b".to_string()];

    assert_eq!(
      render_list(&items, &recipe, 0),
      vec![
        li(),
        UiCommand::Text("a".into()),
        UiCommand::EndElement,
        li(),
        UiCommand::Text("b".into()),
        UiCommand::EndElement,
      ]
    );

    // Empty array → the list collapses to nothing.
    assert!(render_list(&[], &recipe, 0).is_empty());
  }

  #[test]
  fn arr_row_field_typed_formatting() {
    let _serial = state_lock();
    // Slot 411 is unique to this test.
    zo_state_init(420);

    zo_state_arr_row_begin(411);
    zo_state_arr_row_field_int(411, 42);

    let s = encode_length_prefixed(b"wash");
    unsafe { zo_state_arr_row_field(411, s.as_ptr()) };

    zo_state_arr_row_field_bool(411, 0);
    zo_state_arr_row_field_float(411, 3.5);
    zo_state_arr_row_field_char(411, 'z' as u32);
    zo_state_arr_row_end(411);

    assert_eq!(
      arr_slot_rows(411),
      vec![vec![
        FieldVal::Int(42),
        FieldVal::Str("wash".to_string()),
        FieldVal::Bool(false),
        FieldVal::Float(3.5),
        FieldVal::Char('z'),
      ]]
    );
  }

  #[test]
  fn arr_row_field_get_set_len_roundtrip() {
    let _serial = state_lock();
    zo_state_init(420);

    zo_state_arr_row_begin(412);
    zo_state_arr_row_field_int(412, 1);
    zo_state_arr_row_field_bool(412, 0);
    zo_state_arr_row_end(412);

    zo_state_arr_row_begin(412);
    zo_state_arr_row_field_int(412, 2);
    zo_state_arr_row_field_bool(412, 0);
    zo_state_arr_row_end(412);

    assert_eq!(zo_state_arr_rows_len(412), 2);
    assert_eq!(zo_state_arr_row_field_get(412, 1, 0), 2);
    assert_eq!(zo_state_arr_row_field_get(412, 1, 1), 0);

    zo_state_arr_row_field_set_bool(412, 1, 1, 1);
    assert_eq!(zo_state_arr_row_field_get(412, 1, 1), 1);
    assert_eq!(zo_state_arr_row_field_get(412, 0, 1), 0);
    assert_eq!(arr_slot_rows(412)[1][1], FieldVal::Bool(true));

    assert_eq!(zo_state_arr_row_field_get(412, 9, 0), 0);
    assert_eq!(zo_state_arr_rows_len(999_999), 0);
    zo_state_arr_row_field_set_int(999_999, 0, 0, 7);
  }

  #[test]
  fn event_row_of_widget_reads_the_row_from_the_id_text() {
    let row_seven = encode_list_widget(ListWidget {
      list: 2,
      event: 1,
      row: 7,
    });

    assert_eq!(event_row_of_widget(&row_seven.to_string()), 7);
    assert_eq!(event_row_of_widget("12"), -1, "a top-level control");
    assert_eq!(event_row_of_widget("select_3"), -1, "not a number");
    assert_eq!(event_row_of_widget(""), -1);
  }

  #[test]
  fn list_widget_id_encodes_row_and_roundtrips() {
    let widget = |list: u32, event: u32, row: usize| {
      encode_list_widget(ListWidget { list, event, row })
    };

    let a = widget(0, 3, 0);
    let b = widget(0, 3, 7);
    let c = widget(0, 4, 7);
    let d = widget(1, 3, 7);

    assert_ne!(b, d, "the same control of another list");
    assert_ne!(widget(1023, 31, 65_535), widget(1022, 31, 65_535));
    assert!(widget(1023, 31, 65_535) & LIST_WIDGET_FLAG != 0);
    assert_eq!(decode_row(widget(1023, 31, 65_535)), 65_535);

    assert_eq!(decode_row(a), 0);
    assert_eq!(decode_row(b), 7);
    assert_eq!(decode_row(c), 7);
    assert_ne!(b, c);
    assert_ne!(a, b);

    assert_eq!(decode_row(0), -1);
    assert_eq!(decode_row(42), -1);

    set_event_row(5);
    assert_eq!(zo_event_row(), 5);
    set_event_row(-1);
    assert_eq!(zo_event_row(), -1);
  }

  #[test]
  fn render_list_rows_substitutes_fields_per_row() {
    use zo_ui_protocol::list_item_field_sentinel;

    let li = || UiCommand::Element {
      tag: ElementTag::Li,
      attrs: vec![],
      self_closing: false,
    };
    // Recipe for `<li>{t.task} {t.done}</li>`.
    let recipe = vec![
      li(),
      UiCommand::Text(list_item_field_sentinel(0)),
      UiCommand::Text(" ".into()),
      UiCommand::Text(list_item_field_sentinel(1)),
      UiCommand::EndElement,
    ];

    assert!(recipe_is_rows(&recipe));

    let rows = vec![
      vec![FieldVal::Str("wash".into()), FieldVal::Bool(true)],
      vec![FieldVal::Str("cook".into()), FieldVal::Bool(false)],
    ];

    assert_eq!(
      render_list_rows(&rows, &recipe, 0),
      vec![
        li(),
        UiCommand::Text("wash".into()),
        UiCommand::Text(" ".into()),
        UiCommand::Text("true".into()),
        UiCommand::EndElement,
        li(),
        UiCommand::Text("cook".into()),
        UiCommand::Text(" ".into()),
        UiCommand::Text("false".into()),
        UiCommand::EndElement,
      ]
    );

    assert!(render_list_rows(&[], &recipe, 0).is_empty());
  }

  #[test]
  fn render_list_rows_substitutes_field_bound_attrs_per_row() {
    use zo_ui_protocol::{Attr, list_item_field_sentinel};

    let input = |checked: &str| UiCommand::Element {
      tag: ElementTag::Input,
      attrs: vec![
        Attr::str_prop("type", "checkbox"),
        Attr::str_prop("checked", checked),
      ],
      self_closing: false,
    };
    let recipe = vec![
      UiCommand::Element {
        tag: ElementTag::Input,
        attrs: vec![
          Attr::str_prop("type", "checkbox"),
          Attr::str_prop("checked", &list_item_field_sentinel(0)),
        ],
        self_closing: false,
      },
      UiCommand::EndElement,
    ];

    let rows = vec![vec![FieldVal::Bool(true)], vec![FieldVal::Bool(false)]];

    assert_eq!(
      render_list_rows(&rows, &recipe, 0),
      vec![
        input("true"),
        UiCommand::EndElement,
        input("false"),
        UiCommand::EndElement,
      ]
    );
  }

  #[test]
  fn two_lists_never_share_a_row_widget() {
    let recipe = vec![
      UiCommand::Element {
        tag: ElementTag::Li,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Event {
        widget_id: "step".into(),
        event_kind: zo_ui_protocol::EventKind::Click,
        handler: "step".into(),
      },
      UiCommand::EndElement,
    ];

    let items = vec!["a".to_string()];

    let widget = |list: u32| -> String {
      render_list(&items, &recipe, list)
        .iter()
        .find_map(|cmd| match cmd {
          UiCommand::Event { widget_id, .. } => Some(widget_id.clone()),
          _ => None,
        })
        .expect("the row has an event")
    };

    // 128 apart: the two would share an id if only seven bits of
    // the list survived.
    assert_ne!(widget(1), widget(129));
    assert_ne!(widget(0), widget(1));
  }

  #[test]
  fn render_list_rows_gives_each_row_event_a_unique_widget() {
    let recipe = vec![
      UiCommand::Element {
        tag: ElementTag::Li,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Text(zo_ui_protocol::list_item_field_sentinel(0)),
      UiCommand::Event {
        widget_id: "step".into(),
        event_kind: zo_ui_protocol::EventKind::Click,
        handler: "step".into(),
      },
      UiCommand::EndElement,
    ];

    let rows = vec![
      vec![FieldVal::Str("a".into())],
      vec![FieldVal::Str("b".into())],
    ];
    let rendered = render_list_rows(&rows, &recipe, 7);

    let widgets: Vec<u32> = rendered
      .iter()
      .filter_map(|cmd| match cmd {
        UiCommand::Event { widget_id, .. } => widget_id.parse().ok(),
        _ => None,
      })
      .collect();

    assert_eq!(widgets.len(), 2);
    assert_eq!(decode_row(widgets[0]), 0);
    assert_eq!(decode_row(widgets[1]), 1);
    assert_ne!(widgets[0], widgets[1]);

    let data_ids: Vec<u32> = rendered
      .iter()
      .filter_map(|cmd| match cmd {
        UiCommand::Element { attrs, .. } => attrs.iter().find_map(|a| {
          (a.name() == "data-id")
            .then(|| a.as_str()?.parse().ok())
            .flatten()
        }),
        _ => None,
      })
      .collect();

    assert_eq!(data_ids, widgets);
  }

  #[test]
  fn per_row_toggle_round_trips_through_the_live_path() {
    let _serial = state_lock();
    zo_state_init(440);
    let slot = 433;

    for (id, task) in [(1i64, "wash"), (2, "cook")] {
      zo_state_arr_row_begin(slot);
      zo_state_arr_row_field_int(slot, id);
      let s = encode_length_prefixed(task.as_bytes());
      unsafe { zo_state_arr_row_field(slot, s.as_ptr()) };
      zo_state_arr_row_field_bool(slot, 0);
      zo_state_arr_row_end(slot);
    }

    let recipe = vec![
      UiCommand::Element {
        tag: ElementTag::Li,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Text(zo_ui_protocol::list_item_field_sentinel(1)),
      UiCommand::Text(" ".into()),
      UiCommand::Text(zo_ui_protocol::list_item_field_sentinel(2)),
      UiCommand::Element {
        tag: ElementTag::Button,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Event {
        widget_id: "toggle".into(),
        event_kind: zo_ui_protocol::EventKind::Click,
        handler: "toggle".into(),
      },
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let rendered = render_list_rows(&arr_slot_rows(slot), &recipe, slot);

    let dones: Vec<&String> = rendered
      .iter()
      .filter_map(|c| match c {
        UiCommand::Text(t) if t == "false" || t == "true" => Some(t),
        _ => None,
      })
      .collect();
    assert_eq!(dones, vec!["false", "false"]);

    let widgets: Vec<u32> = rendered
      .iter()
      .filter_map(|c| match c {
        UiCommand::Event { widget_id, .. } => widget_id.parse().ok(),
        _ => None,
      })
      .collect();
    assert_eq!(widgets.len(), 2);
    let row1 = decode_row(widgets[1]);
    assert_eq!(row1, 1);

    set_event_row(decode_row(widgets[1]));
    let cur = zo_state_arr_row_field_get(slot, zo_event_row() as u32, 2);
    zo_state_arr_row_field_set_bool(
      slot,
      zo_event_row() as u32,
      2,
      (cur == 0) as i64,
    );

    assert_eq!(zo_state_arr_row_field_get(slot, 0, 2), 0);
    assert_eq!(zo_state_arr_row_field_get(slot, 1, 2), 1);

    let after = render_list_rows(&arr_slot_rows(slot), &recipe, slot);
    let dones_after: Vec<&String> = after
      .iter()
      .filter_map(|c| match c {
        UiCommand::Text(t) if t == "false" || t == "true" => Some(t),
        _ => None,
      })
      .collect();
    assert_eq!(dones_after, vec!["false", "true"]);
  }

  #[test]
  fn list_binding_abi_layout_matches_codegen_pack() {
    // Codegen emits 24 bytes per entry: cmd_idx@0, items_slot@4,
    // recipe_ptr@8, recipe_len@16. If this drifts the runtime
    // decodes the wrong slot / a garbage recipe pointer.
    use std::mem::{align_of, offset_of, size_of};

    assert_eq!(size_of::<ListBindingAbi>(), 24);
    assert_eq!(align_of::<ListBindingAbi>(), 8);
    assert_eq!(offset_of!(ListBindingAbi, cmd_idx), 0);
    assert_eq!(offset_of!(ListBindingAbi, items_slot), 4);
    assert_eq!(offset_of!(ListBindingAbi, recipe_ptr), 8);
    assert_eq!(offset_of!(ListBindingAbi, recipe_len), 16);
  }

  #[test]
  fn arr_state_set_replaces_item_and_marks_dirty() {
    let _serial = state_lock();

    zo_state_init(480);

    let a = encode_length_prefixed(b"a");
    let b = encode_length_prefixed(b"b");
    let z = encode_length_prefixed(b"z");

    unsafe {
      zo_state_arr_push(475, a.as_ptr());
      zo_state_arr_push(475, b.as_ptr());
    }

    let mut scratch = Vec::new();

    drain_dirty(&mut scratch);

    unsafe { zo_state_arr_set(475, 0, z.as_ptr()) };

    assert_eq!(arr_slot_items(475), vec!["z", "b"]);

    let mut drained = Vec::new();

    drain_dirty(&mut drained);

    assert!(drained.contains(&475), "item write marks the slot dirty");

    // Out-of-range index and slot are no-ops, never panics.
    unsafe { zo_state_arr_set(475, 99, z.as_ptr()) };
    unsafe { zo_state_arr_set(999_999, 0, z.as_ptr()) };

    assert_eq!(arr_slot_items(475), vec!["z", "b"]);
  }

  #[test]
  fn arr_state_remove_drops_item_and_marks_dirty() {
    let _serial = state_lock();

    zo_state_init(480);

    let a = encode_length_prefixed(b"a");
    let b = encode_length_prefixed(b"b");
    let c = encode_length_prefixed(b"c");

    unsafe {
      zo_state_arr_push(476, a.as_ptr());
      zo_state_arr_push(476, b.as_ptr());
      zo_state_arr_push(476, c.as_ptr());
    }

    let mut scratch = Vec::new();

    drain_dirty(&mut scratch);

    // Drop the middle item from the string store.
    zo_state_arr_remove(476, 1);

    assert_eq!(
      arr_slot_items(476),
      vec!["a", "c"],
      "the []str item is gone"
    );

    let mut drained = Vec::new();

    drain_dirty(&mut drained);

    assert!(drained.contains(&476), "a removal marks the slot dirty");

    // Out-of-range index and slot are no-ops — no panic, no dirty.
    zo_state_arr_remove(476, 99);
    zo_state_arr_remove(999_999, 0);

    assert_eq!(arr_slot_items(476), vec!["a", "c"]);

    let mut after = Vec::new();

    drain_dirty(&mut after);

    assert!(
      !after.contains(&476),
      "an out-of-range remove leaves the slot clean"
    );
  }

  #[test]
  fn list_write_reports_keyed_edit_script() {
    let _serial = state_lock();

    zo_state_init(470);

    // Seed slot 460 = ["a", "b"] before the registry builds, so
    // the key cache starts from the initial render.
    let a = encode_length_prefixed(b"a");
    let b = encode_length_prefixed(b"b");

    unsafe {
      zo_state_arr_push(460, a.as_ptr());
      zo_state_arr_push(460, b.as_ptr());
    }

    let base = vec![
      UiCommand::Event {
        widget_id: "1".into(),
        event_kind: EventKind::Click,
        handler: "__push".into(),
      },
      li(),
    ];

    let report = Arc::new(Mutex::new(UpdateReport::default()));
    let shared = Arc::new(Mutex::new(base.clone()));
    let registry = build_registry(
      SendPtr(noop_dispatch as _),
      Arc::clone(&shared),
      RegistryInputs {
        base,
        lists: vec![ListBindingDecoded {
          cmd_idx: 1,
          items_slot: 460,
          recipe: li_recipe(),
        }],
        attrs: Vec::new(),
        bindings_ptr: SendPtr(std::ptr::null()),
        bindings_count: 0,
        report: Arc::clone(&report),
        conditionals: Vec::new(),
        computed: Vec::new(),
      },
    );

    // Clear the seeding pushes' dirty marks — a real program's
    // initial render drains before any event.
    let mut scratch = Vec::new();

    drain_dirty(&mut scratch);

    // The "tap": the handler pushes "c" (the noop dispatcher runs
    // no zo code, so the test performs the handler's write).
    let c = encode_length_prefixed(b"c");

    unsafe { zo_state_arr_push(460, c.as_ptr()) };
    registry.dispatch("__push", &EventPayload::default());

    {
      let report = report.lock().unwrap_or_else(|e| e.into_inner());

      assert!(
        matches!(report.delta, ViewDelta::Appended(_)),
        "a push is a structural tail append, got {:?}",
        report.delta
      );
      assert_eq!(
        report.list_edits,
        vec![(0, vec![ListEdit::Insert { to: 2 }])],
        "push diffs to one insert at the tail"
      );
    }

    // Second event: the cache moved with the last write, so the
    // next push diffs against [a, b, c], not the seed.
    let d = encode_length_prefixed(b"d");

    unsafe { zo_state_arr_push(460, d.as_ptr()) };
    registry.dispatch("__push", &EventPayload::default());

    let report = report.lock().unwrap_or_else(|e| e.into_inner());

    assert_eq!(
      report.list_edits,
      vec![(0, vec![ListEdit::Insert { to: 3 }])],
      "the key cache advances with each write"
    );

    // The stream itself grew by one recipe stride per push.
    let cmds = shared.lock().unwrap_or_else(|e| e.into_inner());
    let li_count = cmds
      .iter()
      .filter(
        |c| matches!(c, UiCommand::Element { tag, .. } if *tag == ElementTag::Li),
      )
      .count();

    assert_eq!(li_count, 4, "four items rendered after two pushes");
  }

  fn li() -> UiCommand {
    UiCommand::Element {
      tag: ElementTag::Li,
      attrs: vec![],
      self_closing: false,
    }
  }

  /// `<li>{t}</li>` recipe with the per-item sentinel.
  fn li_recipe() -> Vec<UiCommand> {
    use zo_ui_protocol::LIST_ITEM_SENTINEL;

    vec![
      li(),
      UiCommand::Text(LIST_ITEM_SENTINEL.to_string()),
      UiCommand::EndElement,
    ]
  }

  #[test]
  fn decode_list_bindings_round_trip() {
    let recipe = li_recipe();
    let recipe_bytes = codec::encode(&recipe).unwrap();
    let abis = [ListBindingAbi {
      cmd_idx: 3,
      items_slot: 7,
      recipe_ptr: recipe_bytes.as_ptr(),
      recipe_len: recipe_bytes.len(),
    }];
    let template = codec::encode(&[UiCommand::Text("x".into())]).unwrap();
    let ctx = ZoRuntimeContext {
      template_ptr: template.as_ptr(),
      template_len: template.len(),
      handle_event: None,
      text_bindings_ptr: std::ptr::null(),
      text_bindings_count: 0,
      list_bindings_ptr: abis.as_ptr(),
      list_bindings_count: abis.len(),
      attr_bindings_ptr: std::ptr::null(),
      attr_bindings_count: 0,
      conditional_bindings_ptr: std::ptr::null(),
      conditional_bindings_count: 0,
      computed_bindings_ptr: std::ptr::null(),
      computed_bindings_count: 0,
    };

    let decoded = unsafe { decode_list_bindings(&ctx) };

    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].cmd_idx, 3);
    assert_eq!(decoded[0].items_slot, 7);
    assert_eq!(decoded[0].recipe, recipe);

    // Null list pointer → no bindings.
    let empty = empty_ctx_with_template(template.as_ptr(), template.len());
    assert!(unsafe { decode_list_bindings(&empty) }.is_empty());
  }

  #[test]
  fn rebuild_with_regions_splices_array_items() {
    let _serial = state_lock();
    // Array slot 420 is unique to this test.
    zo_state_init(430);

    unsafe {
      zo_state_arr_push(420, encode_length_prefixed(b"buy milk").as_ptr());
      zo_state_arr_push(420, encode_length_prefixed(b"walk dog").as_ptr());
    }

    let ul = || UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    };
    // `<ul>{placeholder}</ul>` — the list anchor at index 1.
    let base =
      vec![ul(), UiCommand::Text(String::new()), UiCommand::EndElement];
    let lists = vec![ListBindingDecoded {
      cmd_idx: 1,
      items_slot: 420,
      recipe: li_recipe(),
    }];

    let rebuilt = unsafe {
      rebuild_with_regions(RebuildInputs {
        base: &base,
        text_bindings_ptr: std::ptr::null(),
        text_bindings_count: 0,
        attrs: &[],
        lists: &lists,
        conditionals: &[],
        computed: &[],
      })
    };

    assert_eq!(
      rebuilt,
      vec![
        ul(),
        li(),
        UiCommand::Text("buy milk".into()),
        UiCommand::EndElement,
        li(),
        UiCommand::Text("walk dog".into()),
        UiCommand::EndElement,
        UiCommand::EndElement,
      ]
    );
  }

  #[test]
  fn attr_binding_abi_layout_matches_codegen_pack() {
    // Codegen emits 16 bytes per entry: cmd_idx@0, attr_idx@4,
    // slot@8, slot_kind@12.
    use std::mem::{align_of, offset_of, size_of};

    assert_eq!(size_of::<AttrBindingAbi>(), 16);
    assert_eq!(align_of::<AttrBindingAbi>(), 4);
    assert_eq!(offset_of!(AttrBindingAbi, cmd_idx), 0);
    assert_eq!(offset_of!(AttrBindingAbi, attr_idx), 4);
    assert_eq!(offset_of!(AttrBindingAbi, slot), 8);
    assert_eq!(offset_of!(AttrBindingAbi, slot_kind), 12);
  }

  #[test]
  fn apply_attr_bindings_sets_value_from_state() {
    let _serial = state_lock();
    use zo_ui_protocol::{Attr, PropValue};

    // Slot 430 = the input's `value` (a string), set to "typed".
    zo_state_init(440);
    zo_state_set_str_slot(430, b"typed");

    let mut cmds = vec![UiCommand::Element {
      tag: ElementTag::Input,
      attrs: vec![Attr::Dynamic {
        name: "value".into(),
        var: 0,
        initial: PropValue::Str(String::new()),
      }],
      self_closing: true,
    }];
    let attrs = vec![AttrBindingDecoded {
      cmd_idx: 0,
      attr_idx: 0,
      slot: 430,
      kind: SlotKind::Str,
    }];

    apply_attr_bindings(&mut cmds, &attrs, |_| true);

    if let UiCommand::Element { attrs: a, .. } = &cmds[0] {
      assert_eq!(a[0].as_str(), Some("typed"), "value attr repatched");
    } else {
      panic!("expected Element");
    }

    // A slot the filter rejects is left untouched.
    zo_state_set_str_slot(430, b"later");
    apply_attr_bindings(&mut cmds, &attrs, |_| false);

    if let UiCommand::Element { attrs: a, .. } = &cmds[0] {
      assert_eq!(a[0].as_str(), Some("typed"), "filtered slot unchanged");
    }
  }

  #[test]
  fn out_of_range_write_does_not_mark_dirty() {
    let _serial = state_lock();
    zo_state_init(8);

    let mut drained = Vec::new();
    drain_dirty(&mut drained);
    drained.clear();

    zo_state_set(900_001, 1);

    drain_dirty(&mut drained);

    assert!(!drained.contains(&900_001), "dropped write stays clean");
  }

  /// Test helper: write `bytes` into string slot `slot` via the
  /// public FFI, building the length-prefixed buffer the ABI
  /// expects.
  fn zo_state_set_str_slot(slot: u32, bytes: &[u8]) {
    let payload = encode_length_prefixed(bytes);

    unsafe { zo_state_set_str(slot, payload.as_ptr()) };
  }

  // --- dispatcher index assignment ---

  unsafe extern "C" fn noop_dispatch(
    _idx: u32,
    _kind: u32,
    _value_ptr: *const u8,
  ) {
  }

  fn registered_handlers(cmds: &[UiCommand]) -> Vec<String> {
    let registry = build_registry(
      SendPtr(noop_dispatch as _),
      Arc::new(Mutex::new(vec![])),
      RegistryInputs {
        base: cmds.to_vec(),
        lists: Vec::new(),
        attrs: Vec::new(),
        bindings_ptr: SendPtr(std::ptr::null()),
        bindings_count: 0,
        report: Arc::new(Mutex::new(UpdateReport::default())),
        conditionals: Vec::new(),
        computed: Vec::new(),
      },
    );
    let mut out: Vec<String> = cmds
      .iter()
      .filter_map(|c| match c {
        UiCommand::Event { handler, .. } => {
          registry.has(handler).then_some(handler.clone())
        }
        _ => None,
      })
      .collect();

    out.sort();
    out.dedup();
    out
  }

  #[test]
  fn build_registry_dedupes_handlers() {
    // Same handler on two widgets = one registry entry.
    let cmds = vec![
      UiCommand::Event {
        widget_id: "1".into(),
        event_kind: EventKind::Click,
        handler: "__closure_0".into(),
      },
      UiCommand::Event {
        widget_id: "2".into(),
        event_kind: EventKind::Click,
        handler: "__closure_0".into(),
      },
    ];

    let names = registered_handlers(&cmds);

    assert_eq!(names, vec!["__closure_0".to_string()]);
  }

  #[test]
  fn build_registry_distinct_handlers() {
    let cmds = vec![
      UiCommand::Event {
        widget_id: "1".into(),
        event_kind: EventKind::Click,
        handler: "__closure_0".into(),
      },
      UiCommand::Event {
        widget_id: "2".into(),
        event_kind: EventKind::Click,
        handler: "__closure_1".into(),
      },
    ];

    let names = registered_handlers(&cmds);

    assert_eq!(
      names,
      vec!["__closure_0".to_string(), "__closure_1".to_string()]
    );
  }

  #[test]
  fn build_registry_registers_list_recipe_handlers() {
    let recipe = vec![
      li(),
      UiCommand::Text(zo_ui_protocol::list_item_field_sentinel(0)),
      UiCommand::Element {
        tag: ElementTag::Button,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Event {
        widget_id: "__row_toggle".into(),
        event_kind: EventKind::Click,
        handler: "__row_toggle".into(),
      },
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let registry = build_registry(
      SendPtr(noop_dispatch as _),
      Arc::new(Mutex::new(vec![])),
      RegistryInputs {
        base: Vec::new(),
        lists: vec![ListBindingDecoded {
          cmd_idx: 0,
          items_slot: 1,
          recipe,
        }],
        attrs: Vec::new(),
        bindings_ptr: SendPtr(std::ptr::null()),
        bindings_count: 0,
        report: Arc::new(Mutex::new(UpdateReport::default())),
        conditionals: Vec::new(),
        computed: Vec::new(),
      },
    );

    assert!(
      registry.has("__row_toggle"),
      "the list recipe's per-row handler must be registered"
    );
  }

  #[test]
  fn per_instance_stored_closure_dispatches_through_the_box() {
    // Reads its captures at the layout codegen emits — the same
    // `closure_box` offsets the runtime untags and dispatches through.
    extern "C" fn toggle_captured_row(env: u64) {
      let slot = unsafe {
        *((env + closure_box::capture_offset(0) as u64) as *const u64)
      } as u32;
      let row = unsafe {
        *((env + closure_box::capture_offset(1) as u64) as *const u64)
      } as u32;
      let done = zo_state_arr_row_field_get(slot, row, 1);

      zo_state_arr_row_field_set_bool(slot, row, 1, (done == 0) as i64);
    }

    let _serial = state_lock();
    zo_state_init(460);
    let slot: u32 = 451;

    for row in 0u64..2 {
      zo_state_arr_row_begin(slot);
      let task = encode_length_prefixed(b"x");
      unsafe { zo_state_arr_row_field(slot, task.as_ptr()) };
      zo_state_arr_row_field_bool(slot, 0);

      let code_ptr = toggle_captured_row as *const () as u64;
      let boxed = Box::into_raw(Box::new([code_ptr, slot as u64, row]));
      let tagged = (boxed as u64) | closure_box::TAG;
      zo_state_arr_row_field_int(slot, tagged as i64);
      zo_state_arr_row_end(slot);
    }

    let recipe = vec![
      li(),
      UiCommand::Element {
        tag: ElementTag::Input,
        attrs: vec![],
        self_closing: true,
      },
      UiCommand::Event {
        widget_id: "c".into(),
        event_kind: EventKind::Change,
        handler: zo_ui_protocol::list_item_closure_handler(2),
      },
      UiCommand::EndElement,
    ];

    let registry = build_registry(
      SendPtr(noop_dispatch as _),
      Arc::new(Mutex::new(vec![])),
      RegistryInputs {
        base: Vec::new(),
        lists: vec![ListBindingDecoded {
          cmd_idx: 0,
          items_slot: slot,
          recipe,
        }],
        attrs: Vec::new(),
        bindings_ptr: SendPtr(std::ptr::null()),
        bindings_count: 0,
        report: Arc::new(Mutex::new(UpdateReport::default())),
        conditionals: Vec::new(),
        computed: Vec::new(),
      },
    );

    set_event_row(1);
    let fired = registry.dispatch(
      &zo_ui_protocol::list_item_closure_handler_in(
        &zo_ui_protocol::list_item_closure_handler(2),
        0,
      )
      .expect("an item-closure handler"),
      &crate::render::EventPayload::with_value(""),
    );
    set_event_row(-1);

    assert!(fired, "the per-row closure handler must be registered");
    assert_eq!(
      zo_state_arr_row_field_get(slot, 0, 1),
      0,
      "row 0's closure must NOT run"
    );
    assert_eq!(
      zo_state_arr_row_field_get(slot, 1, 1),
      1,
      "row 1's OWN stored closure ran and toggled its `done`"
    );
  }

  #[test]
  fn item_closures_of_two_lists_run_their_own_row() {
    extern "C" fn toggle_first() {
      let done = zo_state_arr_row_field_get(471, 0, 1);

      zo_state_arr_row_field_set_bool(471, 0, 1, (done == 0) as i64);
    }

    extern "C" fn toggle_second() {
      let done = zo_state_arr_row_field_get(472, 0, 1);

      zo_state_arr_row_field_set_bool(472, 0, 1, (done == 0) as i64);
    }

    let _serial = state_lock();

    zo_state_init(480);

    // One row per list: a label, a `done` flag, and the row's own
    // closure at field 2, the same field in both lists.
    for (slot, closure) in [
      (471u32, toggle_first as *const () as i64),
      (472u32, toggle_second as *const () as i64),
    ] {
      let task = encode_length_prefixed(b"x");

      zo_state_arr_row_begin(slot);
      unsafe { zo_state_arr_row_field(slot, task.as_ptr()) };
      zo_state_arr_row_field_bool(slot, 0);
      zo_state_arr_row_field_int(slot, closure);
      zo_state_arr_row_end(slot);
    }

    let recipe = vec![
      li(),
      UiCommand::Element {
        tag: ElementTag::Input,
        attrs: vec![],
        self_closing: true,
      },
      UiCommand::Event {
        widget_id: "c".into(),
        event_kind: EventKind::Change,
        handler: zo_ui_protocol::list_item_closure_handler(2),
      },
      UiCommand::EndElement,
    ];

    let registry = build_registry(
      SendPtr(noop_dispatch as _),
      Arc::new(Mutex::new(vec![])),
      RegistryInputs {
        base: Vec::new(),
        lists: vec![
          ListBindingDecoded {
            cmd_idx: 0,
            items_slot: 471,
            recipe: recipe.clone(),
          },
          ListBindingDecoded {
            cmd_idx: 1,
            items_slot: 472,
            recipe: recipe.clone(),
          },
        ],
        attrs: Vec::new(),
        bindings_ptr: SendPtr(std::ptr::null()),
        bindings_count: 0,
        report: Arc::new(Mutex::new(UpdateReport::default())),
        conditionals: Vec::new(),
        computed: Vec::new(),
      },
    );

    // The handler name the second list's row carries when rendered.
    let handler = render_list_rows(&arr_slot_rows(472), &recipe, 1)
      .iter()
      .find_map(|cmd| match cmd {
        UiCommand::Event { handler, .. } => Some(handler.clone()),
        _ => None,
      })
      .expect("the row has an event");

    set_event_row(0);

    let fired =
      registry.dispatch(&handler, &crate::render::EventPayload::with_value(""));

    set_event_row(-1);

    assert!(fired);
    assert_eq!(
      zo_state_arr_row_field_get(471, 0, 1),
      0,
      "the first list's closure must not run",
    );
    assert_eq!(
      zo_state_arr_row_field_get(472, 0, 1),
      1,
      "the second list's row ran its own closure",
    );
  }

  #[test]
  fn per_instance_bare_closure_dispatches_directly() {
    extern "C" fn toggle_row_zero() {
      let done = zo_state_arr_row_field_get(453, 0, 1);
      zo_state_arr_row_field_set_bool(453, 0, 1, (done == 0) as i64);
    }

    let _serial = state_lock();
    zo_state_init(460);
    let slot: u32 = 453;

    zo_state_arr_row_begin(slot);
    let task = encode_length_prefixed(b"x");
    unsafe { zo_state_arr_row_field(slot, task.as_ptr()) };
    zo_state_arr_row_field_bool(slot, 0);
    let bare = toggle_row_zero as *const () as i64;
    assert_eq!(
      bare & closure_box::TAG as i64,
      0,
      "a bare fn must be untagged"
    );
    zo_state_arr_row_field_int(slot, bare);
    zo_state_arr_row_end(slot);

    let recipe = vec![
      li(),
      UiCommand::Element {
        tag: ElementTag::Input,
        attrs: vec![],
        self_closing: true,
      },
      UiCommand::Event {
        widget_id: "c".into(),
        event_kind: EventKind::Change,
        handler: zo_ui_protocol::list_item_closure_handler(2),
      },
      UiCommand::EndElement,
    ];

    let registry = build_registry(
      SendPtr(noop_dispatch as _),
      Arc::new(Mutex::new(vec![])),
      RegistryInputs {
        base: Vec::new(),
        lists: vec![ListBindingDecoded {
          cmd_idx: 0,
          items_slot: slot,
          recipe,
        }],
        attrs: Vec::new(),
        bindings_ptr: SendPtr(std::ptr::null()),
        bindings_count: 0,
        report: Arc::new(Mutex::new(UpdateReport::default())),
        conditionals: Vec::new(),
        computed: Vec::new(),
      },
    );

    set_event_row(0);
    let fired = registry.dispatch(
      &zo_ui_protocol::list_item_closure_handler_in(
        &zo_ui_protocol::list_item_closure_handler(2),
        0,
      )
      .expect("an item-closure handler"),
      &crate::render::EventPayload::with_value(""),
    );
    set_event_row(-1);

    assert!(fired);
    assert_eq!(
      zo_state_arr_row_field_get(slot, 0, 1),
      1,
      "the bare (non-capturing) closure ran and flipped its row"
    );
  }
}
