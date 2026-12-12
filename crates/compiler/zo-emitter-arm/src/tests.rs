//! Unit tests for the ARM64 emitter — focused on the branch
//! fix-up primitives that the enum pretty-printer in
//! `zo-codegen-arm` depends on. Decoded byte-level assertions
//! so a regression in the patch math is caught at this layer,
//! not downstream in codegen.

use crate::{
  ARM64Emitter, COND_EQ, COND_NE, D0, D1, D2, D3, D4, D5, D6, D7, FmaOperands,
  FpRegister, Register, X0,
};

// Expected encodings (re-derived from the ARM64 reference so
// the tests fail loudly if the emitter constants drift):
const BCOND_OPCODE: u32 = 0x54000000;
const B_OPCODE: u32 = 0x14000000;
const IMM19_MASK: u32 = 0x7FFFF;
const IMM26_MASK: u32 = 0x3FFFFFF;

/// Read one little-endian u32 instruction at `pos` bytes.
fn read_insn(code: &[u8], pos: usize) -> u32 {
  u32::from_le_bytes([code[pos], code[pos + 1], code[pos + 2], code[pos + 3]])
}

#[test]
fn patch_bcond_at_preserves_condition_code() {
  // Emit `b.ne 0` so the condition code bits are NE.
  let mut emitter = ARM64Emitter::new();
  let pos = emitter.current_offset() as usize;

  emitter.emit_bne(0);

  // Patch with a 32-byte forward offset. Condition must
  // survive the rewrite — otherwise the patcher is blowing
  // the cmp-chain's control flow by rewriting NE as EQ.
  emitter.patch_bcond_at(pos, 32);

  let insn = read_insn(&emitter.code(), pos);
  let cond = insn & 0xF;

  assert_eq!(
    cond, COND_NE as u32,
    "patch_bcond_at clobbered the condition code: got {cond:#x}, expected NE ({:#x})",
    COND_NE as u32,
  );
}

#[test]
fn patch_bcond_at_writes_correct_imm19() {
  let mut emitter = ARM64Emitter::new();
  let pos = emitter.current_offset() as usize;

  emitter.emit_beq(0);
  emitter.patch_bcond_at(pos, 64);

  let insn = read_insn(&emitter.code(), pos);
  let expected_imm19 = ((64_i32 >> 2) as u32) & IMM19_MASK;
  let got_imm19 = (insn >> 5) & IMM19_MASK;

  assert_eq!(got_imm19, expected_imm19);

  // And the cond must still be EQ.
  assert_eq!(insn & 0xF, COND_EQ as u32);

  // And the top opcode bits must still identify a B.cond.
  assert_eq!(insn & 0xFF000000, BCOND_OPCODE & 0xFF000000);
}

#[test]
fn patch_bcond_at_handles_negative_offset() {
  // Backward branches (to a label earlier in the code) use
  // negative offsets. The emitter masks into 19 bits, so the
  // sign bit flows into imm19 via the mask — verify a round
  // trip matches what `emit_bcond` would have produced directly.
  let mut emitter = ARM64Emitter::new();

  // Emit some filler so the branch has somewhere to jump back.
  for _ in 0..4 {
    emitter.emit_mov_reg(X0, X0);
  }

  let pos = emitter.current_offset() as usize;

  emitter.emit_bne(0);
  emitter.patch_bcond_at(pos, -16);

  let got = read_insn(&emitter.code(), pos);

  // What a freshly-emitted bne(-16) would have produced at the
  // same position.
  let mut reference = ARM64Emitter::new();

  for _ in 0..4 {
    reference.emit_mov_reg(X0, X0);
  }

  reference.emit_bne(-16);

  let expected = read_insn(&reference.code(), pos);

  assert_eq!(got, expected);
}

#[test]
fn patch_b_at_writes_correct_imm26() {
  let mut emitter = ARM64Emitter::new();
  let pos = emitter.current_offset() as usize;

  emitter.emit_b(0);
  emitter.patch_b_at(pos, 128);

  let insn = read_insn(&emitter.code(), pos);
  let expected_imm26 = ((128_i32 >> 2) as u32) & IMM26_MASK;
  let got_imm26 = insn & IMM26_MASK;

  assert_eq!(got_imm26, expected_imm26);
  // Top bits must still identify a plain B (opcode 0x14).
  assert_eq!(insn & 0xFC000000, B_OPCODE);
}

#[test]
fn patch_b_at_matches_direct_emit_b() {
  // `emit_b(N)` and `emit_b(0) + patch_b_at(pos, N)` must be
  // byte-identical — otherwise the enum pretty-printer's jump
  // to `.done` will end up at the wrong address.
  for offset in [0, 4, 64, 1024, -8, -1024] {
    let mut patched = ARM64Emitter::new();
    let pos = patched.current_offset() as usize;

    patched.emit_b(0);
    patched.patch_b_at(pos, offset);

    let mut direct = ARM64Emitter::new();

    direct.emit_b(offset);

    assert_eq!(
      patched.code(),
      direct.code(),
      "patch_b_at diverged from emit_b for offset {offset}",
    );
  }
}

#[test]
fn patch_bcond_at_matches_direct_emit_bcond() {
  // Round-trip for each of the common condition codes that the
  // enum pretty-printer actually uses.
  for (emit_fn, cond) in [
    (
      ARM64Emitter::emit_bne as fn(&mut ARM64Emitter, i32),
      COND_NE,
    ),
    (
      ARM64Emitter::emit_beq as fn(&mut ARM64Emitter, i32),
      COND_EQ,
    ),
  ] {
    for offset in [0, 4, 64, 1024, -16, -1024] {
      let mut patched = ARM64Emitter::new();
      let pos = patched.current_offset() as usize;

      emit_fn(&mut patched, 0);
      patched.patch_bcond_at(pos, offset);

      let mut direct = ARM64Emitter::new();

      emit_fn(&mut direct, offset);

      assert_eq!(
        patched.code(),
        direct.code(),
        "patch_bcond_at diverged from emit_b.cond ({cond}) for offset {offset}",
      );
    }
  }
}

/// BLR Xn pins the encoding `1101011_0001_11111_000000_Xn_00000` —
/// 0xD63F0000 | (Xn << 5). A regression here would silently
/// reroute every dynamic-dispatch site, so check every Xn in
/// the standard call-clobbered range.
#[test]
fn emit_blr_encoding_per_register() {
  for n in 0u8..=16 {
    let mut emitter = ARM64Emitter::new();
    let reg = Register::new(n);

    emitter.emit_blr(reg);

    let insn = read_insn(&emitter.code(), 0);
    let expected = 0xD63F_0000 | ((n as u32) << 5);

    assert_eq!(
      insn, expected,
      "BLR x{n}: got {insn:#010x}, expected {expected:#010x}",
    );
  }
}

/// One fused-multiply-add emitter method, for table-driven
/// encoding checks.
type FmaEmit = fn(&mut ARM64Emitter, FmaOperands);

/// Exact words for the four fused multiply-add forms with all
/// operands `d0`. Reference taken from the system assembler
/// (`clang -c` + `otool -t`): each is a distinct word in the
/// FP data-processing 3-source family.
#[test]
fn emit_fma_zero_register_encodings() {
  let ops = FmaOperands {
    dst: D0,
    mul_lhs: D0,
    mul_rhs: D0,
    addend: D0,
  };

  let cases: [(FmaEmit, u32, &str); 4] = [
    (ARM64Emitter::emit_fmadd, 0x1F40_0000, "fmadd"),
    (ARM64Emitter::emit_fmsub, 0x1F40_8000, "fmsub"),
    (ARM64Emitter::emit_fnmadd, 0x1F60_0000, "fnmadd"),
    (ARM64Emitter::emit_fnmsub, 0x1F60_8000, "fnmsub"),
  ];

  for (emit, expected, name) in cases {
    let mut emitter = ARM64Emitter::new();

    emit(&mut emitter, ops);

    let insn = read_insn(&emitter.code(), 0);

    assert_eq!(
      insn, expected,
      "{name} d0,d0,d0,d0: got {insn:#010x}, expected {expected:#010x}",
    );
  }
}

/// Distinct registers in every field, checked against the
/// assembler reference `fmadd d3, d1, d2, d4 = 1f421023` and
/// `fmadd d5, d6, d7, d8 = 1f4720c5`. Confirms the field
/// placement: Rd[0..4], Rn[5..9], Ra[10..14], Rm[16..20].
#[test]
fn emit_fmadd_distinct_registers() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_fmadd(FmaOperands {
    dst: D3,
    mul_lhs: D1,
    mul_rhs: D2,
    addend: D4,
  });
  emitter.emit_fmadd(FmaOperands {
    dst: D5,
    mul_lhs: D6,
    mul_rhs: D7,
    addend: FpRegister::new(8),
  });

  assert_eq!(read_insn(&emitter.code(), 0), 0x1F42_1023);
  assert_eq!(read_insn(&emitter.code(), 4), 0x1F47_20C5);
}

/// Exact words for SMULH / UMULH against the system assembler
/// (`smulh x0,x0,x0 = 9b407c00`, `umulh x0,x0,x0 = 9bc07c00`,
/// `smulh x3,x1,x2 = 9b427c23`, `umulh x5,x6,x7 = 9bc77cc5`).
/// These back the magic-number divide-by-constant sequence.
#[test]
fn emit_mulh_encodings() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_smulh(X0, X0, X0);
  emitter.emit_umulh(X0, X0, X0);
  emitter.emit_smulh(Register::new(3), Register::new(1), Register::new(2));
  emitter.emit_umulh(Register::new(5), Register::new(6), Register::new(7));

  assert_eq!(read_insn(&emitter.code(), 0), 0x9B40_7C00);
  assert_eq!(read_insn(&emitter.code(), 4), 0x9BC0_7C00);
  assert_eq!(read_insn(&emitter.code(), 8), 0x9B42_7C23);
  assert_eq!(read_insn(&emitter.code(), 12), 0x9BC7_7CC5);
}

/// Exact words for FMOV Xd, Dn — the FP-to-GP bit-copy that hands a
/// `float` reactive value's bit pattern to the integer state FFI.
/// Verified against `llvm-mc -triple=arm64` (`fmov x0,d0 = 9e660000`,
/// `fmov x1,d5 = 9e6600a1`, `fmov x9,d31 = 9e6603e9`).
#[test]
fn emit_fmov_fp_to_gp_encodings() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_fmov_fp_to_gp(X0, D0);
  emitter.emit_fmov_fp_to_gp(Register::new(1), D5);
  emitter.emit_fmov_fp_to_gp(Register::new(9), FpRegister::new(31));

  assert_eq!(read_insn(&emitter.code(), 0), 0x9E66_0000);
  assert_eq!(read_insn(&emitter.code(), 4), 0x9E66_00A1);
  assert_eq!(read_insn(&emitter.code(), 8), 0x9E66_03E9);
}

/// Exact words for the FCVT pair behind `as f32`: narrow to single,
/// then widen back so the register stays an f64. Verified against
/// `llvm-mc -triple=arm64` (`fcvt s16,d16 = 1e624210`,
/// `fcvt d16,s16 = 1e22c210`, `fcvt s0,d0 = 1e624000`,
/// `fcvt d0,s0 = 1e22c000`).
#[test]
fn emit_fcvt_narrow_widen_encodings() {
  let mut emitter = ARM64Emitter::new();
  let d16 = FpRegister::new(16);

  emitter.emit_fcvt_d_to_s(d16, d16);
  emitter.emit_fcvt_s_to_d(d16, d16);
  emitter.emit_fcvt_d_to_s(D0, D0);
  emitter.emit_fcvt_s_to_d(D0, D0);

  assert_eq!(read_insn(&emitter.code(), 0), 0x1E62_4210);
  assert_eq!(read_insn(&emitter.code(), 4), 0x1E22_C210);
  assert_eq!(read_insn(&emitter.code(), 8), 0x1E62_4000);
  assert_eq!(read_insn(&emitter.code(), 12), 0x1E22_C000);
}

/// Exact words for the conversions behind integer and float `as`
/// casts. Verified against the clang assembler for arm64
/// (`fcvtzu x1,d2 = 9e790041`, `fcvtzs w1,d2 = 1e780041`,
/// `fcvtzu w1,d2 = 1e790041`, `ucvtf d3,x4 = 9e630083`,
/// `scvtf s3,x4 = 9e220083`, `ucvtf s3,x4 = 9e230083`).
#[test]
fn emit_float_int_conversion_encodings() {
  let mut emitter = ARM64Emitter::new();
  let x1 = Register::new(1);
  let x4 = Register::new(4);
  let d2 = FpRegister::new(2);
  let d3 = FpRegister::new(3);

  emitter.emit_fcvtzu(x1, d2);
  emitter.emit_fcvtzs_w(x1, d2);
  emitter.emit_fcvtzu_w(x1, d2);
  emitter.emit_ucvtf(d3, x4);
  emitter.emit_scvtf_s(d3, x4);
  emitter.emit_ucvtf_s(d3, x4);

  assert_eq!(read_insn(&emitter.code(), 0), 0x9E79_0041);
  assert_eq!(read_insn(&emitter.code(), 4), 0x1E78_0041);
  assert_eq!(read_insn(&emitter.code(), 8), 0x1E79_0041);
  assert_eq!(read_insn(&emitter.code(), 12), 0x9E63_0083);
  assert_eq!(read_insn(&emitter.code(), 16), 0x9E22_0083);
  assert_eq!(read_insn(&emitter.code(), 20), 0x9E23_0083);
}

/// Exact words for the extensions behind narrowing integer casts.
/// Verified against the clang assembler for arm64
/// (`ubfx x1,x2,#0,#8 = d3401c41`, `sbfx x1,x2,#0,#16 = 93403c41`,
/// `sxtw x1,w2 = 93407c41`).
#[test]
fn emit_low_bits_extend_encodings() {
  let mut emitter = ARM64Emitter::new();
  let x1 = Register::new(1);
  let x2 = Register::new(2);

  emitter.emit_zero_extend(x1, x2, 8);
  emitter.emit_sign_extend(x1, x2, 16);
  emitter.emit_sign_extend(x1, x2, 32);

  assert_eq!(read_insn(&emitter.code(), 0), 0xD340_1C41);
  assert_eq!(read_insn(&emitter.code(), 4), 0x9340_3C41);
  assert_eq!(read_insn(&emitter.code(), 8), 0x9340_7C41);
}

/// An add or subtract immediate holds 12 bits. Past 4095 the value
/// is split into a shifted high part and a low part. Verified
/// against the clang assembler for arm64
/// (`add x1,x2,#4095 = 913ffc41`, `add x1,x2,#1,lsl #12 = 91400441`,
/// `sub sp,sp,#1,lsl #12 = d14007ff`, `sub sp,sp,#8 = d10023ff`,
/// `add x1,x2,#15,lsl #12 = 91403c41`, `add x1,x1,#4095 = 913ffc21`).
#[test]
fn emit_add_sub_imm_past_twelve_bits() {
  let mut emitter = ARM64Emitter::new();
  let x1 = Register::new(1);
  let x2 = Register::new(2);
  let sp = Register::new(31);

  emitter.emit_add_imm(x1, x2, 4095);
  emitter.emit_add_imm(x1, x2, 4096);
  emitter.emit_sub_imm(sp, sp, 4104);
  emitter.emit_add_imm(x1, x2, u16::MAX);

  let code = emitter.code();

  assert_eq!(read_insn(&code, 0), 0x913F_FC41);
  assert_eq!(read_insn(&code, 4), 0x9140_0441);
  assert_eq!(read_insn(&code, 8), 0xD140_07FF);
  assert_eq!(read_insn(&code, 12), 0xD100_23FF);
  assert_eq!(read_insn(&code, 16), 0x9140_3C41);
  assert_eq!(read_insn(&code, 20), 0x913F_FC21);
  assert_eq!(code.len(), 24);
}

/// The last offset a 64-bit store encodes
/// (`str x1,[x2,#32760] = f93ffc41`).
#[test]
fn emit_str_at_the_largest_offset() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_str(Register::new(1), Register::new(2), 32760);

  assert_eq!(read_insn(&emitter.code(), 0), 0xF93F_FC41);
}

#[test]
#[should_panic(expected = "has no encoding")]
fn emit_str_refuses_an_unaligned_offset() {
  ARM64Emitter::new().emit_str(Register::new(1), Register::new(2), 12);
}

#[test]
#[should_panic(expected = "has no encoding")]
fn emit_ldr_refuses_a_negative_offset() {
  ARM64Emitter::new().emit_ldr(Register::new(1), Register::new(2), -8);
}

#[test]
#[should_panic(expected = "has no encoding")]
fn emit_ldrb_refuses_an_offset_past_twelve_bits() {
  ARM64Emitter::new().emit_ldrb(Register::new(1), Register::new(2), 4096);
}

#[test]
#[should_panic(expected = "has no encoding")]
fn emit_cmp_imm_refuses_a_value_past_twelve_bits() {
  ARM64Emitter::new().emit_cmp_imm(Register::new(1), 4096);
}

/// Offset of the text section inside its page in these tests.
const TEXT_IN_PAGE: u32 = 0x800;

fn text_address(offset: u32) -> crate::TextAddress {
  crate::TextAddress {
    offset,
    page_offset: TEXT_IN_PAGE,
  }
}

/// `ADRP` counts pages from the page of the instruction, with the
/// section starting 0x800 into its page. A site at offset 0 sits in
/// page 0 and a target at offset 0x1000 in page 1, 0x800 into it:
/// `adrp x1, +1` is `b0000001`, `add x1, x1, #0x800` is `91200021`.
#[test]
fn patch_page_address_forward_across_a_page() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_address_placeholder(Register::new(1));

  let mut code = emitter.code();

  crate::patch_page_address(&mut code, text_address(0), text_address(0x1000));

  assert_eq!(read_insn(&code, 0), 0xB000_0001);
  assert_eq!(read_insn(&code, 4), 0x9120_0021);
}

/// A site at offset 0x2000 (page 2) and a target at offset 0x10
/// (page 0, 0x810 into it): `adrp x1, -2` is `d0ffffe1`,
/// `add x1, x1, #0x810` is `91204021`.
#[test]
fn patch_page_address_backward() {
  let mut emitter = ARM64Emitter::new();

  for _ in 0..0x800 {
    emitter.emit_nop();
  }

  emitter.emit_address_placeholder(Register::new(1));

  let mut code = emitter.code();

  crate::patch_page_address(
    &mut code,
    text_address(0x2000),
    text_address(0x10),
  );

  assert_eq!(read_insn(&code, 0x2000), 0xD0FF_FFE1);
  assert_eq!(read_insn(&code, 0x2004), 0x9120_4021);
}

/// Patching a compare-and-branch keeps which one it is.
#[test]
fn patch_cbz_at_keeps_a_cbnz() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_cbnz(Register::new(3), 0);
  emitter.patch_cbz_at(0, 2);

  let mut expected = ARM64Emitter::new();

  expected.emit_cbnz(Register::new(3), 8);

  assert_eq!(
    read_insn(&emitter.code(), 0),
    read_insn(&expected.code(), 0)
  );
}

/// A conditional branch reaches 1 MiB either way.
#[test]
fn emit_bcond_at_the_edge_of_its_reach() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_bcond(COND_EQ, (1 << 20) - 4);
  emitter.emit_bcond(COND_EQ, -(1 << 20));

  assert_eq!(emitter.code().len(), 8);
}

#[test]
#[should_panic(expected = "has no encoding")]
fn emit_bcond_refuses_a_target_past_its_reach() {
  ARM64Emitter::new().emit_bcond(COND_EQ, 1 << 20);
}

#[test]
#[should_panic(expected = "has no encoding")]
fn patch_b_at_refuses_a_target_past_its_reach() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_b(0);
  emitter.patch_b_at(0, 1 << 27);
}

#[test]
#[should_panic(expected = "has no encoding")]
fn emit_adr_refuses_a_target_past_its_reach() {
  ARM64Emitter::new().emit_adr(Register::new(1), 1 << 20);
}

/// A load and a store at a word index
/// (`ldr x16,[x17,x14,lsl #3] = f86e7a30`,
/// `str x16,[x15,x14,lsl #3] = f82e79f0`).
#[test]
fn emit_load_and_store_at_a_word_index() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_ldr_word_index(
    Register::new(16),
    Register::new(17),
    Register::new(14),
  );
  emitter.emit_str_word_index(
    Register::new(16),
    Register::new(15),
    Register::new(14),
  );

  let code = emitter.code();

  assert_eq!(read_insn(&code, 0), 0xF86E_7A30);
  assert_eq!(read_insn(&code, 4), 0xF82E_79F0);
}

/// A load whose base is the stack pointer
/// (`ldr x0,[sp,x2,lsl #3] = f8627be0`).
#[test]
fn emit_load_at_a_word_index_from_the_stack_pointer() {
  let mut emitter = ARM64Emitter::new();

  emitter.emit_ldr_word_index(
    Register::new(0),
    Register::new(31),
    Register::new(2),
  );

  assert_eq!(read_insn(&emitter.code(), 0), 0xF862_7BE0);
}

#[test]
fn add_lsl_encodes_a_base_plus_a_scaled_index() {
  let mut emitter = ARM64Emitter::new();

  // add x16, x9, x13, lsl #3
  emitter.emit_add_lsl(
    Register::new(16),
    (Register::new(9), Register::new(13)),
    3,
  );
  // add x0, x1, x2, lsl #0 is the plain register add.
  emitter.emit_add_lsl(X0, (Register::new(1), Register::new(2)), 0);
  emitter.emit_add(X0, Register::new(1), Register::new(2));

  let code = emitter.code();

  assert_eq!(read_insn(&code, 0), 0x8B0D_0D30);
  assert_eq!(read_insn(&code, 4), read_insn(&code, 8));
}

#[test]
fn cmp_w_encodes_the_32_bit_compare() {
  let mut emitter = ARM64Emitter::new();

  // cmp w20, w22
  emitter.emit_cmp_w(Register::new(20), Register::new(22));
  // cmp w19, #0 and cmp w9, #4095
  emitter.emit_cmp_imm_w(Register::new(19), 0);
  emitter.emit_cmp_imm_w(Register::new(9), 4095);

  let code = emitter.code();

  assert_eq!(read_insn(&code, 0), 0x6B16_029F);
  assert_eq!(read_insn(&code, 4), 0x7100_027F);
  assert_eq!(read_insn(&code, 8), 0x713F_FD3F);
}
