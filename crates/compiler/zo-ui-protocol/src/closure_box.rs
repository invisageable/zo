//! The first-class closure-box ABI — the single contract between
//! codegen (which builds the box) and the runtime (which invokes a
//! stored closure through a `transmute`).
//!
//! A capturing closure is a heap box `{ code_ptr, cap_0, cap_1, … }`
//! whose pointer carries [`TAG`] in its low bit, so a call site tells
//! it from a bare, even code pointer (a non-capturing closure / `fun`
//! reference). The code pointer is an `extern "C" fn(env)` taking the
//! box as its trailing (env-last) argument; the captures follow it.

/// Low-bit tag on a closure-box pointer. Box allocations are 8-aligned,
/// so bit 0 is free to mark a tagged box.
pub const TAG: u64 = 1;

/// Byte offset of the code pointer within the box.
pub const CODE_PTR_OFFSET: usize = 0;

/// Bytes before the first capture — the code-pointer slot.
pub const HEADER_SIZE: usize = 8;

/// Bytes per capture slot.
pub const CAPTURE_STRIDE: usize = 8;

/// Byte offset of capture `index` within the box.
pub const fn capture_offset(index: usize) -> usize {
  HEADER_SIZE + index * CAPTURE_STRIDE
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn layout_is_consistent() {
    // The code pointer leads the box; captures follow the header at a
    // fixed stride.
    assert_eq!(CODE_PTR_OFFSET, 0);
    assert_eq!(capture_offset(0), HEADER_SIZE);
    assert_eq!(capture_offset(1), HEADER_SIZE + CAPTURE_STRIDE);
    assert_eq!(capture_offset(2), HEADER_SIZE + 2 * CAPTURE_STRIDE);
  }

  #[test]
  fn tag_is_a_single_low_bit_below_alignment() {
    // A box pointer is `HEADER_SIZE`-aligned, so the tag must be a
    // single bit below that alignment to never collide with a real
    // address and to untag cleanly with `ptr - TAG`.
    assert_eq!(TAG.count_ones(), 1);
    assert!(TAG < HEADER_SIZE as u64);
  }
}
