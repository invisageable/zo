/// Decode an emitted byte stream into its 32-bit little-endian
/// instruction words — A64 instructions are fixed-width, so the
/// stream is exactly a sequence of `u32`s.
pub(crate) fn insn_words(code: &[u8]) -> impl Iterator<Item = u32> + '_ {
  code
    .as_chunks::<4>()
    .0
    .iter()
    .copied()
    .map(u32::from_le_bytes)
}
