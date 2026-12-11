//! JS-style regex engine backed by Rust's `regex` crate.
//!
//! A handle names a slot and the value it was made for; `0` is
//! the "invalid / no match" sentinel. String returns ride a 16B `(ptr, len)` struct
//! (`CBytes` on the zo side) lifted through the AAPCS
//! `Composite` return path so the zo wrapper materialises a
//! real `str` via `.to_str()` without a companion FFI call.

use zo_c_abi::{CBytes, cstr_to_str, stage_cbytes};

use std::borrow::Cow;
use std::cell::RefCell;
use std::os::raw::c_char;
use std::thread::LocalKey;

use regex::{Regex, RegexBuilder};

/// Thread-local cache backing `with_slot` / `free_slot`.
type SlotCache<T> = LocalKey<RefCell<SlotTable<T>>>;

/// Bits of a handle that hold the position of its slot, plus one.
/// The zo side keeps a handle in an `int`, so position and
/// generation share 31 bits.
const HANDLE_INDEX_BITS: u32 = 20;

/// Mask of the position bits of a handle.
const HANDLE_INDEX_MASK: i64 = (1 << HANDLE_INDEX_BITS) - 1;

/// Largest generation a handle carries: the 11 bits left above
/// the position.
const HANDLE_GENERATION_MASK: u32 = (1 << (31 - HANDLE_INDEX_BITS)) - 1;

/// One slot of a [`SlotTable`].
struct Slot<T> {
  /// How many values this slot has held before the current one.
  /// A handle carries the generation it was made with, so a
  /// handle to a freed value does not reach the next one.
  generation: u32,
  /// The value, `None` once freed.
  value: Option<T>,
}

/// Values addressed by handle, whose freed slots are used again.
///
/// A table that only appended would grow by one slot for every
/// value ever made: a regex compiled per request, a match per
/// line. This one grows by one slot for every 2048 of them.
struct SlotTable<T> {
  /// Every slot, live or free.
  slots: Vec<Slot<T>>,
  /// Positions of the free slots.
  free: Vec<usize>,
}

impl<T> SlotTable<T> {
  /// An empty table.
  const fn new() -> Self {
    Self {
      slots: Vec::new(),
      free: Vec::new(),
    }
  }

  /// The handle of the slot at `index` for its current value.
  fn handle(&self, index: usize) -> i64 {
    let generation = self.slots[index].generation;

    (i64::from(generation) << HANDLE_INDEX_BITS) | (index as i64 + 1)
  }

  /// Position of the slot `handle` names, when it still holds the
  /// value the handle was made for.
  fn index_of(&self, handle: i64) -> Option<usize> {
    let index = ((handle & HANDLE_INDEX_MASK) as usize).checked_sub(1)?;

    (handle > 0 && self.slots.get(index)?.value.is_some())
      .then_some(index)
      .filter(|&index| self.handle(index) == handle)
  }

  /// Store `value` and return its handle, `0` when every
  /// position a handle can name is taken.
  fn insert(&mut self, value: T) -> i64 {
    let index = match self.free.pop() {
      Some(index) => index,
      None if self.slots.len() < HANDLE_INDEX_MASK as usize => {
        self.slots.push(Slot {
          generation: 0,
          value: None,
        });

        self.slots.len() - 1
      }
      None => return 0,
    };

    self.slots[index].value = Some(value);
    self.handle(index)
  }

  /// The value `handle` names.
  fn get(&self, handle: i64) -> Option<&T> {
    self.slots[self.index_of(handle)?].value.as_ref()
  }

  /// Drop the value `handle` names. A handle already freed does
  /// nothing.
  fn free(&mut self, handle: i64) {
    let Some(index) = self.index_of(handle) else {
      return;
    };

    let slot = &mut self.slots[index];

    slot.value = None;

    // A slot that has used every generation a handle can carry
    // is retired: used once more, it would answer to the handle
    // of its first value. One slot in 2048 values is lost.
    if slot.generation < HANDLE_GENERATION_MASK {
      slot.generation += 1;
      self.free.push(index);
    }
  }
}

/// Owned capture data for one regex match.
///
/// @note — `groups[0]` is the whole match, `groups[1..]`
/// are capture groups. `None` entries appear for non-
/// participating groups in alternations like `(a)|(b)`.
/// Strings are cloned out of `regex::Captures` so a `Match`
/// survives the haystack buffer being freed.
struct MatchSlot {
  start: i64,
  end: i64,
  groups: Vec<Option<String>>,
}

thread_local! {
  /// Compiled regexes, by handle.
  static REGEX_CACHE: RefCell<SlotTable<Regex>> =
    const { RefCell::new(SlotTable::new()) };

  /// Captured matches, by handle.
  static MATCH_CACHE: RefCell<SlotTable<MatchSlot>> =
    const { RefCell::new(SlotTable::new()) };

  /// Per-thread byte buffer for the most recent string return.
  static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Borrow the slot at `handle` and run `f`, else `default()`.
///
/// @note — `default` is lazy so cheap Copy paths stay zero-
/// cost (the closure inlines), while side-effectful fallbacks
/// like `CBytes::empty` only fire when the slot is actually
/// missing.
fn with_slot<T, R>(
  cache: &'static SlotCache<T>,
  handle: i64,
  default: impl FnOnce() -> R,
  f: impl FnOnce(&T) -> R,
) -> R {
  cache.with(|cell| cell.borrow().get(handle).map(f).unwrap_or_else(default))
}

/// Drop the value at `handle`; idempotent.
fn free_slot<T>(cache: &'static SlotCache<T>, handle: i64) {
  cache.with(|cell| cell.borrow_mut().free(handle));
}

/// Run `op` over the regex at `handle` against `haystack`.
///
/// @note — `Cow::Borrowed` (no-match) passes through without
/// forcing an allocation; the FFI wrappers handle the
/// pointer-to-str conversion so this helper stays safe.
fn replace_via<'h>(
  handle: i64,
  haystack: &'h str,
  replacement: &str,
  op: impl FnOnce(&Regex, &'h str, &str) -> Cow<'h, str>,
) -> CBytes {
  with_slot(&REGEX_CACHE, handle, CBytes::empty, |re| {
    stage_cbytes(&SCRATCH, op(re, haystack, replacement).as_bytes())
  })
}

/// Compile a pattern with JS-style flags; return 1-indexed handle.
///
/// @note — flags: `i` case-insensitive, `m` multiline, `s`
/// dotall, `x` extended. `g`/`y`/`u` are accepted for paste-
/// from-JS compatibility but have no effect. Returns `0` on
/// compile failure OR when `pattern` is null (the zo-side
/// `CStr::new` sentinel for interior-NUL inputs).
///
/// # Safety
///
/// `pattern` and `flags` must be NUL-terminated UTF-8 or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_compile(
  pattern: *const c_char,
  flags: *const c_char,
) -> i64 {
  if pattern.is_null() {
    return 0;
  }

  let pattern = unsafe { cstr_to_str(pattern) };
  let flags = unsafe { cstr_to_str(flags) };

  let mut builder = RegexBuilder::new(pattern);

  // Flags are ASCII; byte iteration skips UTF-8 decode.
  for &flag in flags.as_bytes() {
    match flag {
      b'i' => {
        builder.case_insensitive(true);
      }
      b'm' => {
        builder.multi_line(true);
      }
      b's' => {
        builder.dot_matches_new_line(true);
      }
      b'x' => {
        builder.ignore_whitespace(true);
      }
      _ => {}
    }
  }

  let Ok(re) = builder.build() else { return 0 };

  REGEX_CACHE.with(|cell| cell.borrow_mut().insert(re))
}

/// Free the compiled regex at `handle`; idempotent.
#[unsafe(no_mangle)]
pub extern "C" fn zo_regex_free(handle: i64) {
  free_slot(&REGEX_CACHE, handle);
}

/// `1` when `haystack` contains a match, `0` otherwise.
///
/// # Safety
///
/// `haystack` must be a NUL-terminated UTF-8 string or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_matches(
  handle: i64,
  haystack: *const c_char,
) -> i64 {
  let haystack = unsafe { cstr_to_str(haystack) };

  with_slot(
    &REGEX_CACHE,
    handle,
    || 0,
    |re| i64::from(re.is_match(haystack)),
  )
}

/// Byte offset of the first match's start, or `-1`.
///
/// # Safety
///
/// `haystack` must be a NUL-terminated UTF-8 string or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_find(
  handle: i64,
  haystack: *const c_char,
) -> i64 {
  let haystack = unsafe { cstr_to_str(haystack) };

  with_slot(
    &REGEX_CACHE,
    handle,
    || -1,
    |re| re.find(haystack).map_or(-1, |m| m.start() as i64),
  )
}

/// Byte offset of the first match's end (exclusive), or `-1`.
///
/// # Safety
///
/// `haystack` must be a NUL-terminated UTF-8 string or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_find_end(
  handle: i64,
  haystack: *const c_char,
) -> i64 {
  let haystack = unsafe { cstr_to_str(haystack) };

  with_slot(
    &REGEX_CACHE,
    handle,
    || -1,
    |re| re.find(haystack).map_or(-1, |m| m.end() as i64),
  )
}

/// Find the first match and return a 1-indexed `Match` handle.
///
/// @note — captures are cloned out of `regex::Captures` so
/// the returned handle survives the haystack buffer being
/// freed. Returns `0` on no match / invalid regex.
///
/// # Safety
///
/// `haystack` must be a NUL-terminated UTF-8 string or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_exec(
  handle: i64,
  haystack: *const c_char,
) -> i64 {
  let haystack = unsafe { cstr_to_str(haystack) };

  let slot = with_slot(
    &REGEX_CACHE,
    handle,
    || None,
    |re| {
      let caps = re.captures(haystack)?;
      let whole = caps.get(0)?;
      let groups = (0..caps.len())
        .map(|i| caps.get(i).map(|m| m.as_str().to_owned()))
        .collect();

      Some(MatchSlot {
        start: whole.start() as i64,
        end: whole.end() as i64,
        groups,
      })
    },
  );

  let Some(slot) = slot else { return 0 };

  MATCH_CACHE.with(|cell| cell.borrow_mut().insert(slot))
}

/// Free the match at `handle`; idempotent.
#[unsafe(no_mangle)]
pub extern "C" fn zo_regex_match_free(handle: i64) {
  free_slot(&MATCH_CACHE, handle);
}

/// Byte offset of the match's start, or `-1` if freed.
#[unsafe(no_mangle)]
pub extern "C" fn zo_regex_match_start(handle: i64) -> i64 {
  with_slot(&MATCH_CACHE, handle, || -1, |m| m.start)
}

/// Byte offset of the match's end (exclusive), or `-1`.
#[unsafe(no_mangle)]
pub extern "C" fn zo_regex_match_end(handle: i64) -> i64 {
  with_slot(&MATCH_CACHE, handle, || -1, |m| m.end)
}

/// Capture-group count, excluding the whole match.
#[unsafe(no_mangle)]
pub extern "C" fn zo_regex_match_group_count(handle: i64) -> i64 {
  with_slot(
    &MATCH_CACHE,
    handle,
    || 0,
    |m| (m.groups.len().saturating_sub(1)) as i64,
  )
}

/// Return the i-th capture's bytes as a `CBytes` value.
///
/// @note — `0` is the whole match; `1..N` are capture
/// groups. Empty bytes for out-of-range indices or non-
/// participating groups.
#[unsafe(no_mangle)]
pub extern "C" fn zo_regex_match_group(handle: i64, index: i64) -> CBytes {
  with_slot(&MATCH_CACHE, handle, CBytes::empty, |m| {
    let Ok(idx) = usize::try_from(index) else {
      return CBytes::empty();
    };

    m.groups
      .get(idx)
      .and_then(|g| g.as_deref())
      .map_or_else(CBytes::empty, |s| stage_cbytes(&SCRATCH, s.as_bytes()))
  })
}

/// Replace the first match in `haystack` with `replacement`.
///
/// @note — replacement supports `$0` (whole match) and
/// `$1`/`$2`/… (capture groups).
///
/// # Safety
///
/// `haystack` and `replacement` must be NUL-terminated UTF-8
/// or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_replace(
  handle: i64,
  haystack: *const c_char,
  replacement: *const c_char,
) -> CBytes {
  let haystack = unsafe { cstr_to_str(haystack) };
  let replacement = unsafe { cstr_to_str(replacement) };

  replace_via(handle, haystack, replacement, |re, h, r| {
    re.replacen(h, 1, r)
  })
}

/// Replace every match in `haystack` with `replacement`.
///
/// @note — replacement supports `$0` and `$1`/`$2`/…
/// backreferences.
///
/// # Safety
///
/// `haystack` and `replacement` must be NUL-terminated UTF-8
/// or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_replace_all(
  handle: i64,
  haystack: *const c_char,
  replacement: *const c_char,
) -> CBytes {
  let haystack = unsafe { cstr_to_str(haystack) };
  let replacement = unsafe { cstr_to_str(replacement) };

  replace_via(handle, haystack, replacement, |re, h, r| {
    re.replace_all(h, r)
  })
}

/// Split `haystack` on every match; return a zo `[]str`.
///
/// @note — layout matches `zo_args` so codegen lifts this
/// with the same single-MOV path used for any
/// `pub ffi -> []str`. Empty array on invalid handle.
///
/// # Safety
///
/// `haystack` must be a NUL-terminated UTF-8 string or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_regex_split(
  handle: i64,
  haystack: *const c_char,
) -> *const u8 {
  let haystack = unsafe { cstr_to_str(haystack) };

  let pieces: Vec<*const u8> =
    with_slot(&REGEX_CACHE, handle, Vec::new, |re| {
      re.split(haystack)
        .map(|piece| crate::str::alloc_str(piece.as_bytes()))
        .collect()
    });

  crate::arr::alloc_ptr_array(&pieces)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Compiling and freeing a regex ten thousand times takes a
  /// handful of slots, not ten thousand: each compile takes the
  /// slot the last free gave back, until that slot is retired.
  #[test]
  fn freed_regex_slots_are_used_again() {
    let slots = || REGEX_CACHE.with(|cell| cell.borrow().slots.len());
    let before = slots();

    for _ in 0..10_000 {
      let handle = unsafe { zo_regex_compile(c"a+".as_ptr(), c"".as_ptr()) };

      assert_ne!(handle, 0);

      zo_regex_free(handle);
    }

    assert!(slots() - before <= 10_000 / 2048 + 1);
  }

  /// A slot never answers to a handle it gave out before, however
  /// many values it has held.
  #[test]
  fn stale_handle_stays_stale_past_every_generation() {
    let first = unsafe { zo_regex_compile(c"a+".as_ptr(), c"".as_ptr()) };

    zo_regex_free(first);

    for _ in 0..5_000 {
      let handle = unsafe { zo_regex_compile(c"a+".as_ptr(), c"".as_ptr()) };

      assert_ne!(handle, first);
      assert_eq!(unsafe { zo_regex_matches(first, c"aaa".as_ptr()) }, 0);

      zo_regex_free(handle);
    }
  }

  /// A handle to a freed regex does not reach the regex that took
  /// its slot.
  #[test]
  fn stale_handle_does_not_reach_the_next_value() {
    let first = unsafe { zo_regex_compile(c"a+".as_ptr(), c"".as_ptr()) };

    zo_regex_free(first);

    let second = unsafe { zo_regex_compile(c"b+".as_ptr(), c"".as_ptr()) };

    assert_ne!(first, second);
    assert_eq!(unsafe { zo_regex_matches(first, c"bbb".as_ptr()) }, 0);
    assert_eq!(unsafe { zo_regex_matches(second, c"bbb".as_ptr()) }, 1);

    zo_regex_free(first);

    assert_eq!(unsafe { zo_regex_matches(second, c"bbb".as_ptr()) }, 1);

    zo_regex_free(second);
  }
}
