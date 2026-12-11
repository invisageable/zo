use crate::position::LineIndex;

use tower_lsp::lsp_types::Position;

/// A column is a count of UTF-16 code units. `é` is two bytes and
/// one unit, `😀` is four bytes and two units, so the byte offset
/// of what follows them is not the column the editor sends.
#[test]
fn column_counts_utf16_units_not_bytes() {
  let index = LineIndex::new("imu é = 1;\nimu 😀x = 2;\n");

  // After `é`: column 5, byte 6.
  assert_eq!(index.offset(Position::new(0, 5)), 6);
  assert_eq!(index.position(6), Position::new(0, 5));

  // `x` on the second line: column 6, byte 12 + 8.
  assert_eq!(index.offset(Position::new(1, 6)), 20);
  assert_eq!(index.position(20), Position::new(1, 6));
}

/// A position the editor made up stays inside the file: a column
/// past the end of its line is the end of that line, and a line
/// past the last one is the end of the file.
#[test]
fn positions_outside_the_file_are_clamped() {
  let index = LineIndex::new("ab\ncd");

  assert_eq!(index.offset(Position::new(0, u32::MAX)), 2);
  assert_eq!(index.offset(Position::new(1, u32::MAX)), 5);
  assert_eq!(index.offset(Position::new(u32::MAX, u32::MAX)), 5);
  assert_eq!(index.position(u32::MAX), Position::new(1, 2));
}

/// A plain ASCII file converts both ways without change.
#[test]
fn ascii_offsets_round_trip() {
  let source = "fun main() {\n  showln(1);\n}\n";
  let index = LineIndex::new(source);

  for offset in 0..source.len() as u32 {
    assert_eq!(index.offset(index.position(offset)), offset);
  }
}
