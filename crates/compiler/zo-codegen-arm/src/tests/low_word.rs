use super::common::insn_words;
use super::{compile_to_code, compile_to_code_with_type_view};

/// `sxtw xN, wM`: the extension a signed 32-bit result gets.
fn is_sign_extend_word(insn: u32) -> bool {
  insn & 0xFFFF_FC00 == 0x9340_7C00
}

/// `cmp wN, wM` or `cmp wN, #imm`.
fn is_compare_word(insn: u32) -> bool {
  insn & 0xFFE0_FC1F == 0x6B00_001F || insn & 0xFFC0_001F == 0x7100_001F
}

/// `cmp xN, xM` or `cmp xN, #imm`.
fn is_compare_whole(insn: u32) -> bool {
  insn & 0xFFE0_FC1F == 0xEB00_001F || insn & 0xFFC0_001F == 0xF100_001F
}

/// `b` or `b.cond` to an earlier address: the branch that closes
/// a loop.
fn is_backward_jump(insn: u32) -> bool {
  let is_jump = insn >> 26 == 0b000101 && insn & (1 << 25) != 0;
  let is_conditional =
    insn & 0xFF00_0010 == 0x5400_0000 && insn & (1 << 23) != 0;

  is_jump || is_conditional
}

fn sign_extensions(code: &[u8]) -> usize {
  insn_words(code)
    .filter(|insn| is_sign_extend_word(*insn))
    .count()
}

/// A running sum and a countdown, whose only readers are adds,
/// subtracts and compares.
const SUM_COMPARED: &str = r#"
fun matches(n: int, step: int) -> bool {
  mut sum: int = 0;
  mut left: int = n;

  while left > 0 {
    sum = sum + step;
    left = left - 1;
  }

  return sum == n;
}

fun main() {
  matches(3, 1);
}"#;

/// The same loop, whose sum leaves through a return.
const SUM_RETURNED: &str = r#"
fun total(n: int, step: int) -> int {
  mut sum: int = 0;
  mut left: int = n;

  while left > 0 {
    sum = sum + step;
    left = left - 1;
  }

  return sum;
}

fun main() {
  total(3, 1);
}"#;

#[test]
fn a_sum_only_compared_is_never_extended() {
  for code in [
    compile_to_code(SUM_COMPARED),
    compile_to_code_with_type_view(SUM_COMPARED),
  ] {
    assert_eq!(sign_extensions(&code), 0);
  }
}

#[test]
fn an_int_compare_reads_32_bits() {
  let code = compile_to_code(SUM_COMPARED);
  let words = insn_words(&code).filter(|i| is_compare_word(*i)).count();
  let wholes = insn_words(&code).filter(|i| is_compare_whole(*i)).count();

  // `left > 0` at the top and at the bottom of the loop, and
  // `sum == n`.
  assert_eq!(words, 3);
  assert_eq!(wholes, 0);
}

#[test]
fn a_returned_sum_is_extended_once_after_its_loop() {
  for code in [
    compile_to_code(SUM_RETURNED),
    compile_to_code_with_type_view(SUM_RETURNED),
  ] {
    let insns: Vec<u32> = insn_words(&code).collect();
    let extension = insns
      .iter()
      .position(|insn| is_sign_extend_word(*insn))
      .expect("the returned sum is extended");
    let loop_end = insns
      .iter()
      .position(|insn| is_backward_jump(*insn))
      .expect("the loop closes with a backward branch");

    assert_eq!(sign_extensions(&code), 1);
    assert!(loop_end < extension);
  }
}

#[test]
fn a_result_passed_to_a_call_is_extended_where_it_is_made() {
  let code = compile_to_code(
    r#"
fun same(x: int) -> int {
  x
}

fun sum(a: int, b: int) -> int {
  return same(a + b);
}

fun main() {
  sum(1, 2);
}"#,
  );

  assert_eq!(sign_extensions(&code), 1);
}

#[test]
fn a_local_read_whole_as_often_as_written_stays_extended() {
  // `i` is passed to a call on each turn, so extending it at
  // that read would cost what extending `i + 1` costs: the
  // extension stays where it was.
  let code = compile_to_code(
    r#"
fun same(x: int) -> int {
  x
}

fun last(n: int) -> int {
  mut i: int = 0;
  mut seen: int = 0;

  while i < n {
    seen = same(i);
    i = i + 1;
  }

  return seen;
}

fun main() {
  last(3);
}"#,
  );
  let insns: Vec<u32> = insn_words(&code).collect();
  let extension = insns
    .iter()
    .position(|insn| is_sign_extend_word(*insn))
    .expect("`i + 1` is extended");
  let loop_end = insns
    .iter()
    .position(|insn| is_backward_jump(*insn))
    .expect("the loop closes with a backward branch");

  assert_eq!(sign_extensions(&code), 1);
  assert!(extension < loop_end);
}

#[test]
fn a_parameter_written_in_the_body_stays_extended() {
  let code = compile_to_code(
    r#"
fun bump(mut n: int) -> bool {
  n = n + 1;

  return n > 0;
}

fun main() {
  bump(1);
}"#,
  );

  assert_eq!(sign_extensions(&code), 1);
}

#[test]
fn a_char_compare_orders_as_unsigned() {
  // A `char` is an unsigned 32-bit scalar. At 32 bits a signed
  // condition would order one past 0x7FFF_FFFF below zero.
  let code = compile_to_code(
    r#"
fun above(c: char, d: char) -> bool {
  return c > d;
}

fun main() {
  above('b', 'a');
}"#,
  );
  // `csel xD, xN, xM, cond`: the condition sits in bits 12..16.
  let conditions: Vec<u32> = insn_words(&code)
    .filter(|insn| insn & 0xFFE0_0C00 == 0x9A80_0000)
    .map(|insn| (insn >> 12) & 0xF)
    .collect();
  const HIGHER: u32 = 0b1000;

  assert_eq!(conditions, [HIGHER]);
}
