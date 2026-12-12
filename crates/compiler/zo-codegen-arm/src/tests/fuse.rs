use super::common::insn_words;
use super::compile_to_code_with_type_view;

/// How far back `insn` jumps, in instructions, when it is a `b`
/// to an earlier address.
fn backward_jump(insn: u32) -> Option<usize> {
  let is_jump = insn >> 26 == 0b000101;
  let is_backward = insn & (1 << 25) != 0;
  let offset = (insn & 0x03FF_FFFF) as i32 | !0x03FF_FFFF;

  (is_jump && is_backward).then_some(offset.unsigned_abs() as usize)
}

/// How far back `insn` jumps, in instructions, when it is a
/// `b.cond` to an earlier address.
fn backward_conditional(insn: u32) -> Option<usize> {
  let is_conditional = insn & 0xFF00_0010 == 0x5400_0000;
  let is_backward = insn & (1 << 23) != 0;
  let offset = ((insn >> 5) & 0x7_FFFF) as i32 | !0x7_FFFF;

  (is_conditional && is_backward).then_some(offset.unsigned_abs() as usize)
}

/// The instructions of the one loop in `code`, from the target
/// of the backward branch that closes it to that branch.
fn loop_body(code: &[u8]) -> Vec<u32> {
  let insns: Vec<u32> = insn_words(code).collect();
  let (end, distance) = insns
    .iter()
    .enumerate()
    .find_map(|(at, insn)| {
      backward_jump(*insn)
        .or_else(|| backward_conditional(*insn))
        .map(|distance| (at, distance))
    })
    .expect("the loop closes with a backward branch");

  insns[end - distance..=end].to_vec()
}

/// `mov xD, xM`: `orr xD, xzr, xM`.
fn is_register_move(insn: u32) -> bool {
  insn & 0xFFE0_FFE0 == 0xAA00_03E0
}

/// `mul xD, xN, xM`: `madd` onto the zero register.
fn is_multiply(insn: u32) -> bool {
  insn & 0xFFE0_FC00 == 0x9B00_7C00
}

/// `msub xD, xN, xM, xA`.
fn is_multiply_subtract(insn: u32) -> bool {
  insn & 0xFFE0_8000 == 0x9B00_8000 && !is_multiply(insn)
}

#[test]
fn a_result_stored_to_a_local_is_computed_in_its_register() {
  let code = compile_to_code_with_type_view(
    r#"
fun total(n: int) -> int {
  mut sum: int = 0;
  mut left: int = n;

  while left > 0 {
    sum = sum + left;
    left = left - 1;
  }

  return sum;
}

fun main() {
  total(3);
}"#,
  );
  let body = loop_body(&code);

  assert_eq!(body.iter().filter(|i| is_register_move(**i)).count(), 0);
}

#[test]
fn a_product_subtracted_at_once_is_one_multiply_subtract() {
  let code = compile_to_code_with_type_view(
    r#"
fun digits(n: int, weights: []int) -> int {
  mut sum: int = 0;
  mut left: int = n;

  while left > 0 {
    imu rest: int = left / 10;

    sum = sum + weights[left - rest * 10];
    left = rest;
  }

  return sum;
}

fun main() {
  digits(123, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
}"#,
  );
  let body = loop_body(&code);

  assert_eq!(body.iter().filter(|i| is_multiply(**i)).count(), 0);
  assert_eq!(body.iter().filter(|i| is_multiply_subtract(**i)).count(), 1);
}

#[test]
fn a_loop_tests_its_condition_at_the_bottom() {
  let code = compile_to_code_with_type_view(
    r#"
fun total(n: int) -> int {
  mut sum: int = 0;
  mut left: int = n;

  while left > 0 {
    sum = sum + left;
    left = left - 1;
  }

  return sum;
}

fun main() {
  total(3);
}"#,
  );
  let insns: Vec<u32> = insn_words(&code).collect();

  assert_eq!(insns.iter().filter_map(|i| backward_jump(*i)).count(), 0);
  assert_eq!(
    insns
      .iter()
      .filter_map(|i| backward_conditional(*i))
      .count(),
    1
  );
  // `add`, `sub`, `cmp`, `b.gt`.
  assert_eq!(loop_body(&code).len(), 4);
}
