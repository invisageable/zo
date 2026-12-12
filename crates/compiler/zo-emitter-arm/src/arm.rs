use crate::register::{FpRegister, Register};

// --- ARM64 Instruction Opcodes ---
const MOVZ: u32 = 0xD2800000;
const MOVK: u32 = 0xF2800000;
const MOV_REG: u32 = 0xAA0003E0;
const MOV_REG_W: u32 = 0x2A0003E0;
const ADR: u32 = 0x10000000;
const ADRP: u32 = 0x90000000;
const STR: u32 = 0xF9000000;
const STRB: u32 = 0x39000000;
const STRB_POST: u32 = 0x38000400;
const LDRB: u32 = 0x39400000;
const LDRW: u32 = 0xB9400000;
const LDR: u32 = 0xF9400000;
const STRW: u32 = 0xB9000000;
/// `STR Xt, [Xn, Xm, LSL #3]`: a 64-bit store at a word index.
const STR_WORD_INDEX: u32 = 0xF8207800;
/// `LDR Xt, [Xn, Xm, LSL #3]`: a 64-bit load at a word index.
const LDR_WORD_INDEX: u32 = 0xF8607800;
const ADD_IMM: u32 = 0x91000000;
const SUB_IMM: u32 = 0xD1000000;
const B: u32 = 0x14000000;
const BL: u32 = 0x94000000;
const RET_INSN: u32 = 0xD65F03C0;
const SVC: u32 = 0xD4000001;
const NOP_INSN: u32 = 0xD503201F;
const ADD_REG: u32 = 0x8B000000;
/// Largest left shift the 6-bit amount of a 64-bit shifted add
/// holds.
const ADD_SHIFT_MAX: u8 = 63;
const SUB_REG: u32 = 0xCB000000;
// Extended register forms — treats register 31 as SP.
const ADD_EXT: u32 = 0x8B206000; // UXTX, shift=0
const SUB_EXT: u32 = 0xCB206000; // UXTX, shift=0
const MUL: u32 = 0x9B007C00;
/// SMULH Xd, Xn, Xm — signed high 64 bits of a 64×64 product.
/// Data-processing 3-source with Ra fixed to xzr (bits 10..14
/// = 0x1F). Verified `9b407c00` for all-zero regs against the
/// system assembler.
const SMULH: u32 = 0x9B407C00;
/// UMULH Xd, Xn, Xm — unsigned high 64 bits of a 64×64
/// product. Same family, U bit set (`9bc07c00`).
const UMULH: u32 = 0x9BC07C00;
const SDIV: u32 = 0x9AC00C00;
const UDIV: u32 = 0x9AC00800;
const AND: u32 = 0x8A000000;
const ORR: u32 = 0xAA000000;
const EOR: u32 = 0xCA000000;
/// Bit 31 of a data-processing instruction: set for the 64-bit
/// form, clear for the 32-bit one.
const SF_BIT: u32 = 1 << 31;
const CMP_REG: u32 = 0xEB00001F;
const CMP_IMM: u32 = 0xF100001F;
const CSEL: u32 = 0x9A800000;
const CBZ: u32 = 0xB4000000;
const CBNZ: u32 = 0xB5000000;
const MSUB: u32 = 0x9B008000;
const BCOND: u32 = 0x54000000;
const UBFM: u32 = 0xD3400000;
const SBFM: u32 = 0x93400000;
/// Data-processing (2 source), variable shifts — LSLV /
/// LSRV / ASRV. Common base: `sf 0 0 11010110 Rm 0010 xx Rn
/// Rd`. Low bits `op2[15:10]` select the flavour:
/// `001000` = LSLV, `001001` = LSRV, `001010` = ASRV.
const LSLV: u32 = 0x9AC02000;
const LSRV: u32 = 0x9AC02400;
const ASRV: u32 = 0x9AC02800;
const STP_PRE: u32 = 0xA9800000;
const LDP_POST: u32 = 0xA8C00000;
const FMOV_GP_FP: u32 = 0x9E670000;
const FMOV_FP_GP: u32 = 0x9E660000;
const FMOV_FP_FP: u32 = 0x1E604000;
const FADD: u32 = 0x1E602800;
const FSUB: u32 = 0x1E603800;
const FMUL: u32 = 0x1E600800;
const FDIV: u32 = 0x1E601800;
const FNEG: u32 = 0x1E614000;
/// FMADD Dd, Dn, Dm, Da — fused multiply-add (double):
/// `Dd = Da + Dn * Dm`. FP data-processing 3-source, ptype=01
/// (double), o1=0, o0=0. Verified `1f400000` for all-zero regs
/// against the system assembler.
const FMADD: u32 = 0x1F400000;
/// FMSUB Dd, Dn, Dm, Da — fused multiply-subtract (double):
/// `Dd = Da - Dn * Dm`. Same family with o0=1 (bit 15).
const FMSUB: u32 = 0x1F408000;
/// FNMADD Dd, Dn, Dm, Da — fused negate-multiply-add (double):
/// `Dd = -Da - Dn * Dm`. Same family with o1=1 (bit 21).
const FNMADD: u32 = 0x1F600000;
/// FNMSUB Dd, Dn, Dm, Da — fused negate-multiply-subtract
/// (double): `Dd = -Da + Dn * Dm`. Same family with o1=1,o0=1.
const FNMSUB: u32 = 0x1F608000;
const FCMP: u32 = 0x1E602000;
const FSQRT: u32 = 0x1E61C000;
const FRINTM: u32 = 0x1E654000; // floor
const FRINTP: u32 = 0x1E64C000; // ceil
const FRINTZ: u32 = 0x1E65C000; // trunc
const FRINTN: u32 = 0x1E644000; // round nearest
const FCVTZS: u32 = 0x9E780000;
const SCVTF: u32 = 0x9E620000;
/// FCVTZU Xd, Dn — double to unsigned 64-bit, toward zero.
const FCVTZU: u32 = 0x9E790000;
/// FCVTZS Wd, Dn — double to signed 32-bit, toward zero.
const FCVTZS_W: u32 = 0x1E780000;
/// FCVTZU Wd, Dn — double to unsigned 32-bit, toward zero.
const FCVTZU_W: u32 = 0x1E790000;
/// UCVTF Dd, Xn — unsigned 64-bit to double.
const UCVTF: u32 = 0x9E630000;
/// SCVTF Sd, Xn — signed 64-bit to single.
const SCVTF_S: u32 = 0x9E220000;
/// UCVTF Sd, Xn — unsigned 64-bit to single.
const UCVTF_S: u32 = 0x9E230000;
/// FCVT Sd, Dn — type=01 (double source), opcode=100 (to single).
const FCVT_D_TO_S: u32 = 0x1E624000;
/// FCVT Dd, Sn — type=00 (single source), opcode=101 (to double).
const FCVT_S_TO_D: u32 = 0x1E22C000;
const LDR_FP: u32 = 0xFD400000;
const STR_FP: u32 = 0xFD000000;
const BR: u32 = 0xD61F0000;
const BLR: u32 = 0xD63F0000;

// --- Encoding Masks ---
const IMM2_MASK: u32 = 0x3;
const IMM6_MASK: u32 = 0x3F;
const IMM7_MASK: u32 = 0x7F;
const IMM9_NEG1: u32 = 0x1FF;
const IMM12_MASK: u32 = 0xFFF;
/// Largest value of an unshifted 12-bit immediate.
const IMM12_MAX: u32 = 0xFFF;
/// Bit that selects `LSL #12` on an add/sub immediate.
const IMM12_SHIFT_12: u32 = 1 << 22;
const IMM19_MASK: u32 = 0x7FFFF;
const PAGE_MASK: u64 = 0xFFF;
const PAGE_SHIFT: u32 = 12;

/// Bits of a compare-and-branch word that say which one it is:
/// register width and CBZ against CBNZ.
const COMPARE_BRANCH_KIND_MASK: u32 = 0xFF00_0000;
/// Reach of an `ADR` in bytes, either way.
const ADR_REACH: i32 = 1 << 20;
/// Number of bytes `emit_address_placeholder` emits.
pub const ADDRESS_PLACEHOLDER_SIZE: u32 = 8;
/// Width of a conditional branch's offset field.
const IMM19_BITS: u32 = 19;
/// Width of an unconditional branch's offset field.
const IMM26_BITS: u32 = 26;

/// The offset field of a branch `bits` wide, from a byte offset.
///
/// The field counts instructions and is signed. A target out of
/// its reach would wrap to another address, so this stops the
/// compiler.
fn branch_field(offset: i32, bits: u32) -> u32 {
  let words = offset >> 2;
  let limit = 1 << (bits - 1);

  assert!(
    offset % 4 == 0 && (-limit..limit).contains(&words),
    "branch offset {offset} has no encoding in {bits} bits",
  );

  (words as u32) & ((1 << bits) - 1)
}

/// Where a location of the text section sits for page-relative
/// addressing.
#[derive(Clone, Copy)]
pub struct TextAddress {
  /// Byte offset of the location from the start of the section.
  pub offset: u32,
  /// Offset of the start of the section inside its 4 KiB page.
  pub page_offset: u32,
}

impl TextAddress {
  /// Position counted from the page that holds the section start.
  fn absolute(self) -> i64 {
    self.page_offset as i64 + self.offset as i64
  }
}

/// Fill the placeholder emitted by `emit_address_placeholder` at
/// `site` so that its register receives the address of `target`.
///
/// `ADRP` counts in 4 KiB pages from the page of the instruction,
/// so the two positions are taken from the same page origin.
pub fn patch_page_address(
  code: &mut [u8],
  site: TextAddress,
  target: TextAddress,
) {
  let pos = site.offset as usize;
  let adrp = u32::from_le_bytes(code[pos..pos + 4].try_into().unwrap());
  let add = u32::from_le_bytes(code[pos + 4..pos + 8].try_into().unwrap());

  debug_assert_eq!(adrp & !0x1F, ADRP, "not an address placeholder");

  let page_delta =
    (target.absolute() >> PAGE_SHIFT) - (site.absolute() >> PAGE_SHIFT);
  let limit = 1 << (ADRP_PAGE_BITS - 1);

  assert!(
    (-limit..limit).contains(&page_delta),
    "address {page_delta} pages away has no encoding",
  );

  let page_delta = page_delta as u32;
  let immlo = page_delta & IMM2_MASK;
  let immhi = (page_delta >> 2) & IMM19_MASK;
  let low = (target.absolute() as u64 & PAGE_MASK) as u32;

  let adrp = (adrp & 0x9F00_001F) | (immlo << 29) | (immhi << 5);
  let add = (add & !(IMM12_MASK << 10)) | (low << 10);

  code[pos..pos + 4].copy_from_slice(&adrp.to_le_bytes());
  code[pos + 4..pos + 8].copy_from_slice(&add.to_le_bytes());
}

/// Width of the page count an `ADRP` holds.
const ADRP_PAGE_BITS: u32 = 21;

/// The 12-bit field of a load or store whose offset is a multiple
/// of `scale`, the access size in bytes.
///
/// Masking an offset that does not fit would address another
/// location without any sign of it, so this stops the compiler.
fn scaled_imm12(offset: impl Into<i32>, scale: i32) -> u32 {
  let offset = offset.into();

  assert!(
    offset >= 0 && offset % scale == 0 && offset / scale <= IMM12_MAX as i32,
    "offset {offset} has no encoding for a {scale}-byte access",
  );

  (offset / scale) as u32
}

// --- Condition Codes ---
pub const COND_EQ: u8 = 0x0;
pub const COND_NE: u8 = 0x1;
pub const COND_GE: u8 = 0xA;
pub const COND_LT: u8 = 0xB;
pub const COND_GT: u8 = 0xC;
pub const COND_LE: u8 = 0xD;
pub const COND_CS: u8 = 0x2; // carry set / unsigned >= (B.HS)
pub const COND_CC: u8 = 0x3; // carry clear / unsigned < (B.LO)
pub const COND_VS: u8 = 0x6; // overflow set (NaN)
pub const COND_VC: u8 = 0x7; // overflow clear (not NaN)
pub const COND_HI: u8 = 0x8; // unsigned > (C=1 AND Z=0)
pub const COND_LS: u8 = 0x9; // unsigned <= (C=0 OR Z=1)

/// Operands for a fused multiply-add family instruction
/// (`FMADD` / `FMSUB` / `FNMADD` / `FNMSUB`). The fused op
/// computes `dst = ±addend ± mul_lhs * mul_rhs` in one
/// rounding step. Grouped into a struct because the
/// instruction reads four registers — past the codebase's
/// argument limit for a bare emitter signature.
#[derive(Clone, Copy)]
pub struct FmaOperands {
  /// Destination register `Dd` (Rd, bits 0..4).
  pub dst: FpRegister,
  /// Left multiplicand `Dn` (Rn, bits 5..9).
  pub mul_lhs: FpRegister,
  /// Right multiplicand `Dm` (Rm, bits 16..20).
  pub mul_rhs: FpRegister,
  /// Accumulator `Da` (Ra, bits 10..14).
  pub addend: FpRegister,
}

/// A captured forward branch awaiting its target. Returned
/// by `forward_bne` / `forward_b` / etc. and consumed by
/// `bind_here`. Packages the branch position and kind so
/// the caller can't accidentally patch the wrong shape.
pub struct PatchSite {
  patch_pos: u32,
  kind: PatchKind,
}

enum PatchKind {
  Bcond,
  B,
}

/// Represents an [`ARM64Emitter`] instance.
pub struct ARM64Emitter {
  code: Vec<u8>,
}
impl ARM64Emitter {
  /// Creates a new [`ARM64Emitter`] instance.
  pub fn new() -> Self {
    Self { code: Vec::new() }
  }

  /// Gets the generated binary code.
  pub fn code(&self) -> Vec<u8> {
    self.code.clone()
  }

  /// Gets current code position (PC-relative calculations).
  pub fn current_offset(&self) -> u32 {
    self.code.len() as u32
  }

  // Emits a 32-bit instruction in little-endian.
  fn emit_u32(&mut self, insn: u32) {
    self.code.extend(&insn.to_le_bytes());
  }

  /// MOV immediate (actually MOVZ for 16-bit immediates).
  ///
  /// MOVZ Xd, #imm16, LSL #0
  /// Encoding: sf=1 opc=10 100101 hw=00 imm16 Rd
  pub fn emit_mov_imm(&mut self, reg: Register, imm: u16) {
    let insn = MOVZ | ((imm as u32) << 5) | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// MOVK - move 16-bit immediate to register keeping
  /// other bits.
  ///
  /// MOVK Xd, #imm16, LSL #shift
  /// Encoding: sf=1 opc=11 100101 hw imm16 Rd
  pub fn emit_movk(&mut self, reg: Register, imm: u16, shift: u8) {
    let hw = (shift / 16) as u32;

    let insn = MOVK | (hw << 21) | ((imm as u32) << 5) | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// MOV register to register (64-bit).
  pub fn emit_mov_reg(&mut self, dst: Register, src: Register) {
    let insn = MOV_REG | ((src.index() as u32) << 16) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// MOV register to register (32-bit, zero-extends).
  pub fn emit_mov_reg_w(&mut self, dst: Register, src: Register) {
    let insn = MOV_REG_W | ((src.index() as u32) << 16) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// ADR - form PC-relative address, within 1 MiB.
  pub fn emit_adr(&mut self, reg: Register, offset: i32) {
    assert!(
      (-ADR_REACH..ADR_REACH).contains(&offset),
      "ADR offset {offset} has no encoding",
    );

    let imm = offset;
    let immlo = (imm as u32) & IMM2_MASK;
    let immhi = ((imm >> 2) as u32) & IMM19_MASK;
    let insn = ADR | (immlo << 29) | (immhi << 5) | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// `ADRP reg, 0` then `ADD reg, reg, #0`: room for the address
  /// of a location in the text section, at any distance.
  /// `patch_page_address` fills both words once the location is
  /// known.
  pub fn emit_address_placeholder(&mut self, reg: Register) {
    self.emit_adrp(reg, 0);
    self.emit_add_imm(reg, reg, 0);
  }

  // ADRP - form page address (4KB aligned).
  pub fn emit_adrp(&mut self, reg: Register, page_offset: i32) {
    let imm = page_offset;
    let immlo = (imm as u32) & IMM2_MASK;
    let immhi = ((imm >> 2) as u32) & IMM19_MASK;
    let insn = ADRP | (immlo << 29) | (immhi << 5) | (reg.index() as u32);

    self.emit_u32(insn);
  }

  // ADRP with PC and target address calculation.
  pub fn emit_adrp_to_addr(
    &mut self,
    reg: Register,
    current_pc: u64,
    target_addr: u64,
  ) {
    let current_page = current_pc & !PAGE_MASK;
    let target_page = target_addr & !PAGE_MASK;
    let page_diff =
      ((target_page as i64) - (current_page as i64)) >> PAGE_SHIFT;

    self.emit_adrp(reg, page_diff as i32);
  }

  // Store register (64-bit).
  pub fn emit_str(&mut self, reg: Register, base: Register, offset: i16) {
    let imm12 = scaled_imm12(offset, 8);

    let insn =
      STR | (imm12 << 10) | ((base.index() as u32) << 5) | (reg.index() as u32);

    self.emit_u32(insn);
  }

  // Store register byte.
  pub fn emit_strb(&mut self, reg: Register, base: Register, offset: i16) {
    let imm12 = scaled_imm12(offset, 1);

    let insn = STRB
      | (imm12 << 10)
      | ((base.index() as u32) << 5)
      | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// LDRB Wt, [Xn, #offset] — load byte (zero-extend).
  pub fn emit_ldrb(&mut self, reg: Register, base: Register, offset: i16) {
    let imm12 = scaled_imm12(offset, 1);

    let insn = LDRB
      | (imm12 << 10)
      | ((base.index() as u32) << 5)
      | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// 32-bit load (zero-extends to 64-bit register).
  pub fn emit_ldr_w(&mut self, reg: Register, base: Register, offset: i16) {
    let imm12 = scaled_imm12(offset, 4);

    let insn = LDRW
      | (imm12 << 10)
      | ((base.index() as u32) << 5)
      | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// 32-bit store.
  pub fn emit_str_w(&mut self, reg: Register, base: Register, offset: i16) {
    let imm12 = scaled_imm12(offset, 4);

    let insn = STRW
      | (imm12 << 10)
      | ((base.index() as u32) << 5)
      | (reg.index() as u32);

    self.emit_u32(insn);
  }

  // Loads register (64-bit).
  pub fn emit_ldr(&mut self, reg: Register, base: Register, offset: i16) {
    let imm12 = scaled_imm12(offset, 8);

    let insn =
      LDR | (imm12 << 10) | ((base.index() as u32) << 5) | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// LDR Xt, [Xn, Xm, LSL #3]. Loads the word `index` words past
  /// `base`. The index is a register, so one instruction reaches
  /// every word of a block whose size is known only as a count.
  pub fn emit_ldr_word_index(
    &mut self,
    reg: Register,
    base: Register,
    index: Register,
  ) {
    self.emit_word_index(LDR_WORD_INDEX, reg, (base, index));
  }

  /// STR Xt, [Xn, Xm, LSL #3]. Stores `reg` in the word `index`
  /// words past `base`.
  pub fn emit_str_word_index(
    &mut self,
    reg: Register,
    base: Register,
    index: Register,
  ) {
    self.emit_word_index(STR_WORD_INDEX, reg, (base, index));
  }

  /// A 64-bit load or store addressed by `(base, index)`.
  ///
  /// Register 31 means the stack pointer as a base and has no
  /// meaning as an index, so the index must be a general register.
  fn emit_word_index(
    &mut self,
    opcode: u32,
    reg: Register,
    address: (Register, Register),
  ) {
    let (base, index) = address;

    assert!(index.index() < 31, "a word index needs a general register");

    let insn = opcode
      | ((index.index() as u32) << 16)
      | ((base.index() as u32) << 5)
      | (reg.index() as u32);

    self.emit_u32(insn);
  }

  /// ADD Xd, Xn, #imm. One instruction up to 4095, two above.
  pub fn emit_add_imm(&mut self, dst: Register, src: Register, imm: u16) {
    self.emit_add_sub_imm(ADD_IMM, dst, src, imm);
  }

  /// SUB Xd, Xn, #imm. One instruction up to 4095, two above.
  pub fn emit_sub_imm(&mut self, dst: Register, src: Register, imm: u16) {
    self.emit_add_sub_imm(SUB_IMM, dst, src, imm);
  }

  /// An add or subtract of any 16-bit immediate.
  ///
  /// The instruction holds 12 bits, optionally shifted left by 12.
  /// A larger value is split into its high part, applied shifted,
  /// then its low part.
  fn emit_add_sub_imm(
    &mut self,
    opcode: u32,
    dst: Register,
    src: Register,
    imm: u16,
  ) {
    let imm = imm as u32;
    let high = imm >> 12;
    let low = imm & IMM12_MASK;
    let dst_bits = dst.index() as u32;
    let mut src_bits = (src.index() as u32) << 5;

    if high != 0 {
      self
        .emit_u32(opcode | IMM12_SHIFT_12 | (high << 10) | src_bits | dst_bits);

      if low == 0 {
        return;
      }

      src_bits = dst_bits << 5;
    }

    self.emit_u32(opcode | (low << 10) | src_bits | dst_bits);
  }

  /// Branch (unconditional).
  pub fn emit_b(&mut self, offset: i32) {
    let imm26 = branch_field(offset, IMM26_BITS);
    let insn = B | imm26;

    self.emit_u32(insn);
  }

  /// Branch with link (call).
  pub fn emit_bl(&mut self, offset: i32) {
    let imm26 = branch_field(offset, IMM26_BITS);
    let insn = BL | imm26;

    self.emit_u32(insn);
  }

  /// Patches a previously emitted BL at `pos` with a new
  /// offset. Used for forward-reference fixups (closures).
  pub fn patch_bl(&mut self, pos: u32, offset: i32) {
    let imm26 = branch_field(offset, IMM26_BITS);
    let insn = BL | imm26;
    let bytes = insn.to_le_bytes();
    let p = pos as usize;

    self.code[p..p + 4].copy_from_slice(&bytes);
  }

  /// Emits return.
  pub fn emit_ret(&mut self) {
    self.emit_u32(RET_INSN);
  }

  /// Emits Supervisor call (system call).
  pub fn emit_svc(&mut self, imm: u16) {
    let insn = SVC | ((imm as u32) << 5);

    self.emit_u32(insn);
  }

  /// Emits NOP.
  pub fn emit_nop(&mut self) {
    self.emit_u32(NOP_INSN);
  }

  /// Emits `ADD` register to register (shifted form).
  /// Register 31 = XZR in this encoding.
  pub fn emit_add(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = ADD_REG
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Emits `SUB` register from register (shifted form).
  /// Register 31 = XZR in this encoding.
  pub fn emit_sub(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = SUB_REG
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Emits `ADD dst, src1, src2, LSL #shift`: one instruction
  /// for a base plus a scaled index. Register 31 = XZR in this
  /// encoding.
  pub fn emit_add_lsl(
    &mut self,
    dst: Register,
    operands: (Register, Register),
    shift: u8,
  ) {
    assert!(
      shift <= ADD_SHIFT_MAX,
      "shift {shift} does not fit the shifted add",
    );

    let (src1, src2) = operands;
    let insn = ADD_REG
      | ((src2.index() as u32) << 16)
      | ((shift as u32) << 10)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Emits `ADD` with extended register form where
  /// register 31 = SP (not XZR). Use for SP arithmetic.
  pub fn emit_add_ext(
    &mut self,
    dst: Register,
    src1: Register,
    src2: Register,
  ) {
    let insn = ADD_EXT
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Emits `SUB` with extended register form where
  /// register 31 = SP (not XZR). Use for SP arithmetic.
  pub fn emit_sub_ext(
    &mut self,
    dst: Register,
    src1: Register,
    src2: Register,
  ) {
    let insn = SUB_EXT
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Emits `MUL` Multiply register by register.
  pub fn emit_mul(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = MUL
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Emits `SDIV` (Signed divide).
  pub fn emit_sdiv(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = SDIV
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Unsigned divide.
  pub fn emit_udiv(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = UDIV
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// SMULH Xd, Xn, Xm — high 64 bits of the signed 128-bit
  /// product `Xn * Xm`. The magic-number divide-by-constant
  /// sequence multiplies the dividend by a precomputed signed
  /// reciprocal and keeps this high half.
  pub fn emit_smulh(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = SMULH
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// UMULH Xd, Xn, Xm — high 64 bits of the unsigned 128-bit
  /// product `Xn * Xm`. Unsigned counterpart of `emit_smulh`
  /// for the unsigned divide-by-constant sequence.
  pub fn emit_umulh(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = UMULH
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Logical AND.
  pub fn emit_and(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = AND
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Logical OR.
  pub fn emit_orr(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = ORR
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Logical XOR.
  pub fn emit_eor(&mut self, dst: Register, src1: Register, src2: Register) {
    let insn = EOR
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Compare (sets flags).
  pub fn emit_cmp(&mut self, src1: Register, src2: Register) {
    let insn =
      CMP_REG | ((src2.index() as u32) << 16) | ((src1.index() as u32) << 5);

    self.emit_u32(insn);
  }

  // Compare with immediate.
  pub fn emit_cmp_imm(&mut self, src: Register, imm: u16) {
    assert!(
      imm as u32 <= IMM12_MAX,
      "compare immediate {imm} has no encoding",
    );

    let imm12 = imm as u32;
    let insn = CMP_IMM | (imm12 << 10) | ((src.index() as u32) << 5);

    self.emit_u32(insn);
  }

  /// SUBS WZR, Wn, Wm — compare the low 32 bits of two registers.
  /// The bits above them take no part, so the operands may hold
  /// anything there.
  pub fn emit_cmp_w(&mut self, src1: Register, src2: Register) {
    let insn = (CMP_REG & !SF_BIT)
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5);

    self.emit_u32(insn);
  }

  /// SUBS WZR, Wn, #imm — compare the low 32 bits of a register
  /// with an immediate.
  pub fn emit_cmp_imm_w(&mut self, src: Register, imm: u16) {
    assert!(
      imm as u32 <= IMM12_MAX,
      "compare immediate {imm} has no encoding",
    );

    let imm12 = imm as u32;
    let insn =
      (CMP_IMM & !SF_BIT) | (imm12 << 10) | ((src.index() as u32) << 5);

    self.emit_u32(insn);
  }

  // Conditional select (CSEL).
  pub fn emit_csel(
    &mut self,
    dst: Register,
    src1: Register,
    src2: Register,
    cond: u8,
  ) {
    let insn = CSEL
      | ((src2.index() as u32) << 16)
      | ((cond as u32) << 12)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// CSET Xd, cond — set register to 1 if condition true,
  /// 0 otherwise. Encoded as CSINC Xd, XZR, XZR, !cond.
  pub fn emit_cset(&mut self, dst: Register, cond: u8) {
    // CSINC: 0x9A9F0400 | (invert_cond << 12) | Rd
    // XZR = register 31
    let inv_cond = cond ^ 1; // invert condition
    let insn: u32 =
      0x9A9F07E0 | ((inv_cond as u32) << 12) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Branch if equal.
  pub fn emit_beq(&mut self, offset: i32) {
    self.emit_bcond(COND_EQ, offset);
  }

  // Branch if not equal.
  pub fn emit_bne(&mut self, offset: i32) {
    self.emit_bcond(COND_NE, offset);
  }

  // Branch if less than (signed).
  pub fn emit_blt(&mut self, offset: i32) {
    self.emit_bcond(COND_LT, offset);
  }

  // Branch if greater than (signed).
  pub fn emit_bgt(&mut self, offset: i32) {
    self.emit_bcond(COND_GT, offset);
  }

  // Branch if less than or equal (signed).
  pub fn emit_ble(&mut self, offset: i32) {
    self.emit_bcond(COND_LE, offset);
  }

  // Branch if greater than or equal (signed).
  pub fn emit_bge(&mut self, offset: i32) {
    self.emit_bcond(COND_GE, offset);
  }

  // Branch if carry set (unsigned >=, macOS syscall error).
  pub fn emit_bcs(&mut self, offset: i32) {
    self.emit_bcond(COND_CS, offset);
  }

  /// Branch if carry clear (unsigned <, B.LO).
  pub fn emit_bcc(&mut self, offset: i32) {
    self.emit_bcond(COND_CC, offset);
  }

  /// Compare and branch if zero.
  pub fn emit_cbz(&mut self, rt: Register, offset: i32) {
    let imm19 = branch_field(offset, IMM19_BITS);
    let insn = CBZ | (imm19 << 5) | (rt.index() as u32);

    self.emit_u32(insn);
  }

  /// Patch a previously emitted CBZ at `pos` (byte offset)
  /// with `imm19` (already shifted by 2).
  pub fn patch_cbz_at(&mut self, pos: usize, imm19: i32) {
    let existing =
      u32::from_le_bytes(self.code[pos..pos + 4].try_into().unwrap());
    // Keep the width and the zero/non-zero sense of the branch
    // being patched: it may be a CBNZ.
    let kept = existing & (COMPARE_BRANCH_KIND_MASK | 0x1F);
    let insn = kept | (branch_field(imm19 << 2, IMM19_BITS) << 5);

    self.code[pos..pos + 4].copy_from_slice(&insn.to_le_bytes());
  }

  /// Patch a previously emitted conditional branch (B.cond)
  /// at `pos` (byte offset) with a new PC-relative `offset` in
  /// bytes. Preserves the original condition code. Used by the
  /// enum pretty-printer to fix up forward jumps once the
  /// matching arm body's length is known.
  pub fn patch_bcond_at(&mut self, pos: usize, offset: i32) {
    let existing =
      u32::from_le_bytes(self.code[pos..pos + 4].try_into().unwrap());
    let cond = existing & 0xF;
    let imm19 = branch_field(offset, IMM19_BITS);
    let insn = BCOND | (imm19 << 5) | cond;

    self.code[pos..pos + 4].copy_from_slice(&insn.to_le_bytes());
  }

  /// Patch a previously emitted unconditional branch (B) at
  /// `pos` (byte offset) with a new PC-relative `offset` in
  /// bytes. Mirror of `patch_bl` but for plain B, used by the
  /// enum pretty-printer to jump out of a matched variant's
  /// body to the shared `done` label.
  pub fn patch_b_at(&mut self, pos: usize, offset: i32) {
    let imm26 = branch_field(offset, IMM26_BITS);
    let insn = B | imm26;

    self.code[pos..pos + 4].copy_from_slice(&insn.to_le_bytes());
  }

  /// Emit `B.NE 0` and return a `PatchSite` that
  /// resolves to the branch's target address when
  /// `bind_here` is called. Eliminates the off-by-one
  /// footgun of the manual `current_offset() / emit / patch`
  /// triplet — the site captures the branch position and
  /// kind together; `bind_here` computes the displacement.
  pub fn forward_bne(&mut self) -> PatchSite {
    let patch_pos = self.current_offset();

    self.emit_bne(0);

    PatchSite {
      patch_pos,
      kind: PatchKind::Bcond,
    }
  }

  /// Emit `B.LT 0` returning a `PatchSite`. See
  /// `forward_bne`.
  pub fn forward_blt(&mut self) -> PatchSite {
    let patch_pos = self.current_offset();

    self.emit_blt(0);

    PatchSite {
      patch_pos,
      kind: PatchKind::Bcond,
    }
  }

  /// Emit `B.CS 0` returning a `PatchSite`. See
  /// `forward_bne`.
  pub fn forward_bcs(&mut self) -> PatchSite {
    let patch_pos = self.current_offset();

    self.emit_bcs(0);

    PatchSite {
      patch_pos,
      kind: PatchKind::Bcond,
    }
  }

  /// Emit unconditional `B 0` returning a `PatchSite`.
  /// See `forward_bne`.
  pub fn forward_b(&mut self) -> PatchSite {
    let patch_pos = self.current_offset();

    self.emit_b(0);

    PatchSite {
      patch_pos,
      kind: PatchKind::B,
    }
  }

  /// Patch the branch at `site` to land here.
  pub fn bind_here(&mut self, site: PatchSite) {
    let here = self.current_offset();
    let offset = here as i32 - site.patch_pos as i32;

    match site.kind {
      PatchKind::Bcond => {
        self.patch_bcond_at(site.patch_pos as usize, offset);
      }
      PatchKind::B => {
        self.patch_b_at(site.patch_pos as usize, offset);
      }
    }
  }

  /// AND Xd, Xn, #~15 — clear bottom 4 bits (align down
  /// to 16). Used for stack alignment.
  pub fn emit_and_align16(&mut self, dst: Register, src: Register) {
    // AND (immediate) 64-bit: sf=1, opc=00, N=1,
    // immr=0, imms=59 encodes mask 0xFFFFFFFFFFFFFFF0.
    let insn: u32 =
      0x9240EC00 | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// CBNZ Xt, label — branch if register is non-zero.
  pub fn emit_cbnz(&mut self, rt: Register, offset: i32) {
    let imm19 = branch_field(offset, IMM19_BITS);
    let insn = CBNZ | (imm19 << 5) | (rt.index() as u32);

    self.emit_u32(insn);
  }

  /// MSUB Xd, Xn, Xm, Xa — Xd = Xa - Xn * Xm.
  pub fn emit_msub(
    &mut self,
    dst: Register,
    src1: Register,
    src2: Register,
    acc: Register,
  ) {
    let insn = MSUB
      | ((src2.index() as u32) << 16)
      | ((acc.index() as u32) << 10)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// STRB Wt, [Xn], #-1 — store byte with
  /// post-decrement.
  pub fn emit_strb_post_dec(&mut self, reg: Register, base: Register) {
    let insn = STRB_POST
      | (IMM9_NEG1 << 12)
      | ((base.index() as u32) << 5)
      | (reg.index() as u32);

    self.emit_u32(insn);
  }

  pub fn emit_bcond(&mut self, cond: u8, offset: i32) {
    let imm19 = branch_field(offset, IMM19_BITS);
    let insn = BCOND | (imm19 << 5) | (cond as u32);

    self.emit_u32(insn);
  }

  // Left shift.
  pub fn emit_lsl(&mut self, dst: Register, src: Register, shift: u8) {
    debug_assert!(shift < 64, "shift amount {shift} has no encoding");

    let immr = (64 - (shift as u32)) & IMM6_MASK;
    let imms = 63 - (shift as u32);

    let insn = UBFM
      | (immr << 16)
      | (imms << 10)
      | ((src.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Logical right shift.
  pub fn emit_lsr(&mut self, dst: Register, src: Register, shift: u8) {
    debug_assert!(shift < 64, "shift amount {shift} has no encoding");

    let immr = shift as u32;
    let imms = IMM6_MASK;

    let insn = UBFM
      | (immr << 16)
      | (imms << 10)
      | ((src.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Logical shift left by a variable amount held in `amount`.
  /// Distinct from `emit_lsl` (immediate-only, encoded via
  /// UBFM) — this is ARM64's LSLV instruction, needed when
  /// the shift count is known only at runtime (e.g.
  /// `acc << digits` in a parse loop). Low 6 bits of
  /// `amount` are used; higher bits ignored by the CPU.
  pub fn emit_lslv(&mut self, dst: Register, src: Register, amount: Register) {
    let insn = LSLV
      | ((amount.index() as u32) << 16)
      | ((src.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Logical shift right by a variable amount (LSRV).
  /// Variable-shift counterpart of `emit_lsr`.
  pub fn emit_lsrv(&mut self, dst: Register, src: Register, amount: Register) {
    let insn = LSRV
      | ((amount.index() as u32) << 16)
      | ((src.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Arithmetic shift right by a variable amount (ASRV).
  /// Sign-extending counterpart of `emit_lsrv` — required
  /// for signed `>>` on `s*` types. LSR fills with zeros,
  /// corrupting the value when the source is negative.
  pub fn emit_asrv(&mut self, dst: Register, src: Register, amount: Register) {
    let insn = ASRV
      | ((amount.index() as u32) << 16)
      | ((src.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Arithmetic right shift.
  pub fn emit_asr(&mut self, dst: Register, src: Register, shift: u8) {
    debug_assert!(shift < 64, "shift amount {shift} has no encoding");

    let immr = shift as u32;
    let imms = IMM6_MASK;

    let insn = SBFM
      | (immr << 16)
      | (imms << 10)
      | ((src.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  // Store pair of registers.
  pub fn emit_stp(
    &mut self,
    rt1: Register,
    rt2: Register,
    base: Register,
    offset: i16,
  ) {
    let imm7 = ((offset >> 3) as u32) & IMM7_MASK;

    let insn = STP_PRE
      | (imm7 << 15)
      | ((rt2.index() as u32) << 10)
      | ((base.index() as u32) << 5)
      | (rt1.index() as u32);

    self.emit_u32(insn);
  }

  // Load pair of registers.
  pub fn emit_ldp(
    &mut self,
    rt1: Register,
    rt2: Register,
    base: Register,
    offset: i16,
  ) {
    let imm7 = ((offset >> 3) as u32) & IMM7_MASK;

    let insn = LDP_POST
      | (imm7 << 15)
      | ((rt2.index() as u32) << 10)
      | ((base.index() as u32) << 5)
      | (rt1.index() as u32);

    self.emit_u32(insn);
  }

  // === FLOATING-POINT INSTRUCTIONS ===

  /// FMOV Dd, Xn — move GP register to FP register.
  pub fn emit_fmov_gp_to_fp(&mut self, dst: FpRegister, src: Register) {
    let insn = FMOV_GP_FP | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FMOV Xd, Dn — move FP register bit-pattern to a GP register.
  /// The reverse of [`emit_fmov_gp_to_fp`]: copies the raw 64 bits
  /// (no conversion), which is how a `float` reactive state value
  /// crosses to the integer `zo_state_set` FFI (`sf=1, type=01,
  /// rmode=00, opcode=110`).
  pub fn emit_fmov_fp_to_gp(&mut self, dst: Register, src: FpRegister) {
    let insn = FMOV_FP_GP | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FMOV Dd, Dn — move between FP registers (double).
  pub fn emit_fmov_fp(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FMOV_FP_FP | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FNEG Dd, Dn — FP negate (double).
  pub fn emit_fneg(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FNEG | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FADD Dd, Dn, Dm — FP add (double).
  pub fn emit_fadd(
    &mut self,
    dst: FpRegister,
    src1: FpRegister,
    src2: FpRegister,
  ) {
    let insn = FADD
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FSUB Dd, Dn, Dm — FP subtract (double).
  pub fn emit_fsub(
    &mut self,
    dst: FpRegister,
    src1: FpRegister,
    src2: FpRegister,
  ) {
    let insn = FSUB
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FMUL Dd, Dn, Dm — FP multiply (double).
  pub fn emit_fmul(
    &mut self,
    dst: FpRegister,
    src1: FpRegister,
    src2: FpRegister,
  ) {
    let insn = FMUL
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FDIV Dd, Dn, Dm — FP divide (double).
  pub fn emit_fdiv(
    &mut self,
    dst: FpRegister,
    src1: FpRegister,
    src2: FpRegister,
  ) {
    let insn = FDIV
      | ((src2.index() as u32) << 16)
      | ((src1.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// Encode a 3-source FP op (`FMADD` family) from its base
  /// word and operands: Rd in 0..4, Rn in 5..9, Ra in 10..14,
  /// Rm in 16..20. Single source of truth for the four fused
  /// emitters below.
  fn emit_fma_family(&mut self, base: u32, ops: FmaOperands) {
    let insn = base
      | ((ops.mul_rhs.index() as u32) << 16)
      | ((ops.addend.index() as u32) << 10)
      | ((ops.mul_lhs.index() as u32) << 5)
      | (ops.dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FMADD Dd, Dn, Dm, Da — fused multiply-add (double):
  /// `Dd = Da + Dn * Dm`, rounded once.
  pub fn emit_fmadd(&mut self, ops: FmaOperands) {
    self.emit_fma_family(FMADD, ops);
  }

  /// FMSUB Dd, Dn, Dm, Da — fused multiply-subtract (double):
  /// `Dd = Da - Dn * Dm`, rounded once.
  pub fn emit_fmsub(&mut self, ops: FmaOperands) {
    self.emit_fma_family(FMSUB, ops);
  }

  /// FNMADD Dd, Dn, Dm, Da — fused negate-multiply-add
  /// (double): `Dd = -Da - Dn * Dm`, rounded once.
  pub fn emit_fnmadd(&mut self, ops: FmaOperands) {
    self.emit_fma_family(FNMADD, ops);
  }

  /// FNMSUB Dd, Dn, Dm, Da — fused negate-multiply-subtract
  /// (double): `Dd = -Da + Dn * Dm`, rounded once.
  pub fn emit_fnmsub(&mut self, ops: FmaOperands) {
    self.emit_fma_family(FNMSUB, ops);
  }

  /// FCMP Dn, Dm — FP compare (sets NZCV flags).
  pub fn emit_fcmp(&mut self, src1: FpRegister, src2: FpRegister) {
    let insn =
      FCMP | ((src2.index() as u32) << 16) | ((src1.index() as u32) << 5);

    self.emit_u32(insn);
  }

  /// FCVTZS Xd, Dn — convert double to signed int
  /// (truncate toward zero).
  pub fn emit_fcvtzs(&mut self, dst: Register, src: FpRegister) {
    let insn = FCVTZS | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FCVT Sd, Dn — convert double-precision float to
  /// single-precision (`f64 → f32`). Used at the FFI
  /// boundary when a C function expects `float` (S-reg
  /// arg) but zo passes `float` as f64 in a D-reg, and by
  /// the `as f32` cast, which widens straight back so the
  /// register keeps zo's f64 representation.
  ///
  /// Writing the S view zeroes the upper half of the V
  /// register: the result is only meaningful as an S
  /// operand until it is widened again.
  pub fn emit_fcvt_d_to_s(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FCVT_D_TO_S | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FCVT Dd, Sn — convert single-precision float to
  /// double-precision (`f32 → f64`). Used to widen a C
  /// function's `float` return into zo's f64
  /// representation.
  pub fn emit_fcvt_s_to_d(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FCVT_S_TO_D | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// SCVTF Dd, Xn — convert signed int to double.
  pub fn emit_scvtf(&mut self, dst: FpRegister, src: Register) {
    let insn = SCVTF | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FCVTZU Xd, Dn — convert double to unsigned 64-bit int
  /// (truncate toward zero). Saturates at the `u64` range and
  /// maps NaN to 0.
  pub fn emit_fcvtzu(&mut self, dst: Register, src: FpRegister) {
    self.emit_fp_int_conversion(FCVTZU, dst.index(), src.index());
  }

  /// FCVTZS Wd, Dn — convert double to signed 32-bit int
  /// (truncate toward zero). Saturates at the `s32` range and
  /// maps NaN to 0. Writing the W view zeroes the upper half of
  /// the X register: sign-extend before using it as 64-bit.
  pub fn emit_fcvtzs_w(&mut self, dst: Register, src: FpRegister) {
    self.emit_fp_int_conversion(FCVTZS_W, dst.index(), src.index());
  }

  /// FCVTZU Wd, Dn — convert double to unsigned 32-bit int
  /// (truncate toward zero). Saturates at the `u32` range and
  /// maps NaN to 0.
  pub fn emit_fcvtzu_w(&mut self, dst: Register, src: FpRegister) {
    self.emit_fp_int_conversion(FCVTZU_W, dst.index(), src.index());
  }

  /// UCVTF Dd, Xn — convert unsigned 64-bit int to double.
  pub fn emit_ucvtf(&mut self, dst: FpRegister, src: Register) {
    self.emit_fp_int_conversion(UCVTF, dst.index(), src.index());
  }

  /// SCVTF Sd, Xn — convert signed 64-bit int to single. The
  /// result is an S operand: widen it before reading it as D.
  pub fn emit_scvtf_s(&mut self, dst: FpRegister, src: Register) {
    self.emit_fp_int_conversion(SCVTF_S, dst.index(), src.index());
  }

  /// UCVTF Sd, Xn — convert unsigned 64-bit int to single. The
  /// result is an S operand: widen it before reading it as D.
  pub fn emit_ucvtf_s(&mut self, dst: FpRegister, src: Register) {
    self.emit_fp_int_conversion(UCVTF_S, dst.index(), src.index());
  }

  /// Every float/int conversion shares one layout: opcode, source
  /// register in bits 5..10, destination in bits 0..5.
  fn emit_fp_int_conversion(&mut self, opcode: u32, dst: u8, src: u8) {
    self.emit_u32(opcode | ((src as u32) << 5) | (dst as u32));
  }

  /// UBFM Xd, Xn, #0, #(bits - 1) — keep the low `bits` bits of
  /// `src` and zero the rest.
  pub fn emit_zero_extend(&mut self, dst: Register, src: Register, bits: u8) {
    self.emit_low_bits_extend(UBFM, dst, src, bits);
  }

  /// SBFM Xd, Xn, #0, #(bits - 1) — keep the low `bits` bits of
  /// `src` and fill the rest with copies of bit `bits - 1`.
  pub fn emit_sign_extend(&mut self, dst: Register, src: Register, bits: u8) {
    self.emit_low_bits_extend(SBFM, dst, src, bits);
  }

  fn emit_low_bits_extend(
    &mut self,
    opcode: u32,
    dst: Register,
    src: Register,
    bits: u8,
  ) {
    debug_assert!((1..=64).contains(&bits), "bit count {bits} has no encoding");

    let imms = (bits as u32) - 1;
    let insn = opcode
      | (imms << 10)
      | ((src.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FSQRT Dd, Dn — FP square root (double).
  pub fn emit_fsqrt(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FSQRT | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FRINTM Dd, Dn — round toward minus infinity (floor).
  pub fn emit_frintm(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FRINTM | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FRINTP Dd, Dn — round toward plus infinity (ceil).
  pub fn emit_frintp(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FRINTP | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FRINTZ Dd, Dn — round toward zero (trunc).
  pub fn emit_frintz(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FRINTZ | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// FRINTN Dd, Dn — round to nearest (round).
  pub fn emit_frintn(&mut self, dst: FpRegister, src: FpRegister) {
    let insn = FRINTN | ((src.index() as u32) << 5) | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// LDR Dt, [Xn, #offset] — load double from memory.
  pub fn emit_ldr_fp(&mut self, dst: FpRegister, base: Register, offset: u16) {
    let imm12 = scaled_imm12(offset, 8);
    let insn = LDR_FP
      | (imm12 << 10)
      | ((base.index() as u32) << 5)
      | (dst.index() as u32);

    self.emit_u32(insn);
  }

  /// STR Dt, [Xn, #offset] — store double to memory.
  pub fn emit_str_fp(&mut self, src: FpRegister, base: Register, offset: u16) {
    let imm12 = scaled_imm12(offset, 8);
    let insn = STR_FP
      | (imm12 << 10)
      | ((base.index() as u32) << 5)
      | (src.index() as u32);

    self.emit_u32(insn);
  }

  /// BR Xn — branch to register (indirect jump).
  ///
  /// Encoding: 1101011_0000_11111_000000_Xn_00000
  pub fn emit_br(&mut self, reg: Register) {
    let insn = BR | ((reg.index() as u32) << 5);

    self.emit_u32(insn);
  }

  /// BLR Xn — branch with link to register (indirect
  /// call). Stores PC+4 into X30 then branches to the
  /// address held in `reg`. Used by dynamic-dispatch
  /// vtable invocations (`Insn::DynDispatch` lowering)
  /// where the call target is loaded from memory at
  /// runtime, not known at link time.
  ///
  /// Encoding: 1101011_0001_11111_000000_Xn_00000 = 0xD63F0000 | (Xn << 5)
  pub fn emit_blr(&mut self, reg: Register) {
    let insn = BLR | ((reg.index() as u32) << 5);

    self.emit_u32(insn);
  }
}
impl Default for ARM64Emitter {
  fn default() -> Self {
    Self::new()
  }
}
