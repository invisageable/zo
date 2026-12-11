use zo_span::Span;

use tower_lsp::lsp_types::{Position, Range};

/// The text of one file with the byte offset each line starts at,
/// to convert between the byte offsets the compiler uses and the
/// positions an editor sends.
///
/// An editor counts a column in UTF-16 code units, not bytes: on
/// a line with `é` or an emoji the two differ, so each conversion
/// walks the characters of the line.
pub struct LineIndex {
  /// The file's text.
  source: String,
  /// Byte offset of the first character of each line.
  line_starts: Vec<u32>,
}

impl LineIndex {
  /// Build from source text. O(n) scan, done once per file.
  pub fn new(source: &str) -> Self {
    let mut line_starts = vec![0u32];

    for (i, byte) in source.bytes().enumerate() {
      if byte == b'\n' {
        line_starts.push((i + 1) as u32);
      }
    }

    Self {
      source: source.to_owned(),
      line_starts,
    }
  }

  /// The text of line `line` without its line break, and the
  /// byte offset it starts at. `None` past the last line.
  fn line(&self, line: usize) -> Option<(&str, u32)> {
    let start = *self.line_starts.get(line)?;

    let end = self
      .line_starts
      .get(line + 1)
      .map_or(self.source.len(), |next| *next as usize);

    let text = self.source.get(start as usize..end)?;

    Some((text.trim_end_matches(['\n', '\r']), start))
  }

  /// LSP position to byte offset.
  ///
  /// The editor is not trusted: a line past the end of the file
  /// gives the end of the file, and a column past the end of its
  /// line gives the end of that line.
  pub fn offset(&self, position: Position) -> u32 {
    let Some((text, start)) = self.line(position.line as usize) else {
      return self.source.len() as u32;
    };

    let mut units = 0u32;

    for (bytes, character) in text.char_indices() {
      if units >= position.character {
        return start + bytes as u32;
      }

      units += character.len_utf16() as u32;
    }

    start + text.len() as u32
  }

  /// Byte offset to LSP position. An offset past the end of the
  /// file gives the end of the file.
  pub fn position(&self, offset: u32) -> Position {
    let offset = (offset as usize).min(self.source.len());

    let line = self
      .line_starts
      .partition_point(|&start| start as usize <= offset)
      .saturating_sub(1);

    let start = self.line_starts[line] as usize;

    // An offset inside a character counts the characters before
    // it.
    let units = self.source[start..]
      .char_indices()
      .take_while(|(bytes, _)| start + bytes < offset)
      .map(|(_, character)| character.len_utf16() as u32)
      .sum();

    Position::new(line as u32, units)
  }

  /// Span to LSP Range.
  pub fn range(&self, span: Span) -> Range {
    Range::new(self.position(span.start), self.position(span.end()))
  }
}
