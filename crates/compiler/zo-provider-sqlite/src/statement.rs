//! One prepared SQL statement, over the raw SQLite C API.
//!
//! `rusqlite::Statement` borrows its connection, so it cannot
//! sit in a registry next to it. This wrapper owns the raw
//! statement and finalizes it on drop.

use rusqlite::{Connection, ffi};

use std::os::raw::{c_char, c_int};
use std::ptr;

/// What one `step` produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
  /// A row is ready to read.
  Row,
  /// The statement ran to its end.
  Done,
  /// SQLite reported an error.
  Error,
}

/// A prepared statement and the database it belongs to.
pub(crate) struct Statement {
  /// The raw statement. Never null.
  raw: *mut ffi::sqlite3_stmt,
  /// Handle of the owning database, so closing it can finalize
  /// its statements first.
  database: i64,
  /// Whether the last `step` left a row to read. SQLite leaves
  /// a column read without one undefined.
  has_row: bool,
}

// SAFETY: the bundled SQLite is built thread-safe, and the
// provider reaches a statement only while it holds the registry
// lock, so two threads never use one at the same time.
unsafe impl Send for Statement {}

impl Statement {
  /// Compile `sql`, which must hold exactly one statement.
  /// `None` on a syntax error, on empty SQL, and when anything
  /// but spaces and `;` follows the first statement: running
  /// only that first statement would hide the rest.
  pub(crate) fn prepare(
    connection: &Connection,
    database: i64,
    sql: &str,
  ) -> Option<Self> {
    let len = c_int::try_from(sql.len()).ok()?;
    let mut raw = ptr::null_mut();
    let mut tail = ptr::null();

    // SAFETY: the connection is open, `sql` is live for the
    // call and `len` is its length in bytes.
    let code = unsafe {
      ffi::sqlite3_prepare_v2(
        connection.handle(),
        sql.as_ptr().cast::<c_char>(),
        len,
        &mut raw,
        &mut tail,
      )
    };

    if code != ffi::SQLITE_OK || raw.is_null() {
      return None;
    }

    // From here the statement is owned: an early return drops
    // and finalizes it.
    let statement = Self {
      raw,
      database,
      has_row: false,
    };

    let consumed = (tail as usize).checked_sub(sql.as_ptr() as usize)?;
    let rest = sql.get(consumed..)?;

    rest
      .chars()
      .all(|c| c.is_whitespace() || c == ';')
      .then_some(statement)
  }

  /// Handle of the database this statement belongs to.
  pub(crate) fn database(&self) -> i64 {
    self.database
  }

  /// Bind an integer to the parameter at `index`, from 1.
  pub(crate) fn bind_int(&mut self, index: c_int, value: i64) -> bool {
    // SAFETY: `raw` is a live statement. SQLite rejects an
    // index out of range.
    unsafe { ffi::sqlite3_bind_int64(self.raw, index, value) == ffi::SQLITE_OK }
  }

  /// Bind a float to the parameter at `index`, from 1.
  pub(crate) fn bind_float(&mut self, index: c_int, value: f64) -> bool {
    // SAFETY: as `bind_int`.
    unsafe {
      ffi::sqlite3_bind_double(self.raw, index, value) == ffi::SQLITE_OK
    }
  }

  /// Bind text to the parameter at `index`, from 1. SQLite
  /// copies it, and never reads it as SQL.
  pub(crate) fn bind_text(&mut self, index: c_int, value: &str) -> bool {
    let Ok(len) = c_int::try_from(value.len()) else {
      return false;
    };

    // SAFETY: as `bind_int`. `SQLITE_TRANSIENT` makes SQLite
    // copy the bytes before the call returns.
    unsafe {
      ffi::sqlite3_bind_text(
        self.raw,
        index,
        value.as_ptr().cast::<c_char>(),
        len,
        ffi::SQLITE_TRANSIENT(),
      ) == ffi::SQLITE_OK
    }
  }

  /// Bind NULL to the parameter at `index`, from 1.
  pub(crate) fn bind_null(&mut self, index: c_int) -> bool {
    // SAFETY: as `bind_int`.
    unsafe { ffi::sqlite3_bind_null(self.raw, index) == ffi::SQLITE_OK }
  }

  /// Run the statement to its next row or to its end.
  pub(crate) fn step(&mut self) -> Step {
    // SAFETY: `raw` is a live statement.
    let code = unsafe { ffi::sqlite3_step(self.raw) };

    self.has_row = code == ffi::SQLITE_ROW;

    match code {
      ffi::SQLITE_ROW => Step::Row,
      ffi::SQLITE_DONE => Step::Done,
      _ => Step::Error,
    }
  }

  /// Run the statement to its end, skipping any rows.
  pub(crate) fn run(&mut self) -> bool {
    loop {
      match self.step() {
        Step::Row => {}
        Step::Done => return true,
        Step::Error => return false,
      }
    }
  }

  /// Rewind the statement and drop its bindings, ready to bind
  /// and step again.
  pub(crate) fn reset(&mut self) -> bool {
    self.has_row = false;

    // SAFETY: `raw` is a live statement.
    unsafe {
      let reset = ffi::sqlite3_reset(self.raw);
      let cleared = ffi::sqlite3_clear_bindings(self.raw);

      reset == ffi::SQLITE_OK && cleared == ffi::SQLITE_OK
    }
  }

  /// The column at `index`, from 0, of the current row as an
  /// integer. `0` without a row or past the last column.
  pub(crate) fn column_int(&self, index: c_int) -> i64 {
    if !self.has_column(index) {
      return 0;
    }

    // SAFETY: a row is ready and `index` names one of its
    // columns.
    unsafe { ffi::sqlite3_column_int64(self.raw, index) }
  }

  /// The column at `index`, from 0, of the current row as a
  /// float. `0.0` without a row or past the last column.
  pub(crate) fn column_float(&self, index: c_int) -> f64 {
    if !self.has_column(index) {
      return 0.0;
    }

    // SAFETY: as `column_int`.
    unsafe { ffi::sqlite3_column_double(self.raw, index) }
  }

  /// The column at `index`, from 0, of the current row as
  /// bytes. Empty without a row, past the last column, or for
  /// NULL. The bytes live until the next step, reset or drop.
  pub(crate) fn column_bytes(&self, index: c_int) -> &[u8] {
    if !self.has_column(index) {
      return &[];
    }

    // SAFETY: as `column_int`. SQLite keeps the text alive
    // until the statement moves, and `&self` holds it still.
    unsafe {
      let text = ffi::sqlite3_column_text(self.raw, index);
      let len = ffi::sqlite3_column_bytes(self.raw, index);

      match usize::try_from(len) {
        Ok(len) if !text.is_null() => std::slice::from_raw_parts(text, len),
        _ => &[],
      }
    }
  }

  /// Whether the column at `index`, from 0, of the current row
  /// is NULL. `true` without a row or past the last column.
  pub(crate) fn column_is_null(&self, index: c_int) -> bool {
    if !self.has_column(index) {
      return true;
    }

    // SAFETY: as `column_int`.
    unsafe { ffi::sqlite3_column_type(self.raw, index) == ffi::SQLITE_NULL }
  }

  /// Whether a row is ready and `index` names one of its
  /// columns.
  fn has_column(&self, index: c_int) -> bool {
    // SAFETY: `raw` is a live statement.
    let count = unsafe { ffi::sqlite3_column_count(self.raw) };

    self.has_row && (0..count).contains(&index)
  }
}

impl Drop for Statement {
  fn drop(&mut self) {
    // SAFETY: `raw` is a live statement and nothing uses it
    // after this. The return code repeats the last step's
    // error, which the caller already saw.
    unsafe {
      ffi::sqlite3_finalize(self.raw);
    }
  }
}
