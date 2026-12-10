//! zo-provider-sqlite — runtime backing the user-facing
//! `compiler-lib/provider/sqlite`. The user opens a database,
//! runs statements and reads rows; this crate forwards each
//! call to the SQLite that `rusqlite` bundles.
//!
//! Values reach SQL through bound parameters (`prepare`,
//! `bind_*`, `step`). Text built into the SQL string is still
//! SQL, so `exec` and `prepare` take one statement: a value
//! that smuggles in a `;` cannot start a second one.
//!
//! Handle protocol: databases and statements are `i64` handles
//! from a `HandleTable`. `0` is "the call failed". Closing or
//! finalizing retires the handle, so a later call with it is
//! refused instead of reaching another database.

mod statement;
#[cfg(test)]
mod tests;

use statement::{Statement, Step};

use zo_c_abi::{CBytes, HandleTable, stage_cbytes};

use rusqlite::Connection;

use std::cell::RefCell;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Status returned to zo when a call did its work.
const STATUS_OK: i64 = 0;
/// Status returned to zo when a call is refused or fails.
const STATUS_ERROR: i64 = 1;
/// `zo_sqlite_step` result: a row is ready to read.
const STEP_ROW: i64 = 1;
/// `zo_sqlite_step` result: the statement ran to its end.
const STEP_DONE: i64 = 0;
/// `zo_sqlite_step` result: the handle is refused or SQLite
/// reported an error.
const STEP_ERROR: i64 = -1;

thread_local! {
  // Text of the last column read on this thread. The zo side
  // copies it before its next call.
  static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Open databases and their prepared statements, behind one
/// lock so a statement is never used while its database closes.
struct Registry {
  /// Open databases.
  databases: HandleTable<Connection>,
  /// Prepared statements of the open databases.
  statements: HandleTable<Statement>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
  databases: HandleTable::new(),
  statements: HandleTable::new(),
});

/// The registry, usable after a panic in another thread: each
/// table operation completes or does nothing.
fn registry() -> MutexGuard<'static, Registry> {
  REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Borrow the C string zo passed. `None` for null or bytes that
/// are not UTF-8.
///
/// # Safety
///
/// `ptr` must be null or a NUL-terminated string that outlives
/// the returned borrow.
unsafe fn read_c_str<'a>(ptr: *const c_char) -> Option<&'a str> {
  if ptr.is_null() {
    return None;
  }

  unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}

/// Run `apply` on the statement `handle` names. `None` when the
/// handle is not a prepared statement.
fn with_statement<T>(
  handle: i64,
  apply: impl FnOnce(&mut Statement) -> T,
) -> Option<T> {
  registry().statements.get_mut(handle).map(apply)
}

/// `0` when a statement call succeeded, `1` when it failed or
/// its handle was refused.
fn status(outcome: Option<bool>) -> i64 {
  match outcome {
    Some(true) => STATUS_OK,
    _ => STATUS_ERROR,
  }
}

/// A parameter or column index as SQLite takes it. An index
/// that does not fit becomes one SQLite refuses.
fn sqlite_index(index: i64) -> c_int {
  c_int::try_from(index).unwrap_or(-1)
}

/// Open the database at `path`. Returns a handle, or `0` on
/// failure.
///
/// # Safety
///
/// `path` must be null or a NUL-terminated string live for the
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_sqlite_open(path: *const c_char) -> i64 {
  let Some(path) = (unsafe { read_c_str(path) }) else {
    return 0;
  };

  let Ok(connection) = Connection::open(path) else {
    return 0;
  };

  registry().databases.insert(connection)
}

/// Close a database and finalize its statements. A handle that
/// is not an open database is ignored.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_close(handle: i64) {
  let mut registry = registry();

  // SQLite refuses to close a database that still has
  // statements, so they go first.
  let finalized = registry
    .statements
    .retain(|statement| statement.database() != handle);

  drop(finalized);
  registry.databases.remove(handle);
}

/// Run one statement and discard its rows. Returns `0` on
/// success, `1` on failure, which includes SQL that holds more
/// than one statement.
///
/// # Safety
///
/// `sql` must be null or a NUL-terminated string live for the
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_sqlite_exec(
  handle: i64,
  sql: *const c_char,
) -> i64 {
  let Some(sql) = (unsafe { read_c_str(sql) }) else {
    return STATUS_ERROR;
  };

  let registry = registry();

  let ran = registry
    .databases
    .get(handle)
    .and_then(|connection| Statement::prepare(connection, handle, sql))
    .map(|mut statement| statement.run());

  status(ran)
}

/// Run one query and return the first column of its first row.
/// `0` when there is no row or the call fails.
///
/// # Safety
///
/// `sql` must be null or a NUL-terminated string live for the
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_sqlite_query_int(
  handle: i64,
  sql: *const c_char,
) -> i64 {
  let Some(sql) = (unsafe { read_c_str(sql) }) else {
    return 0;
  };

  let registry = registry();

  let Some(mut statement) = registry
    .databases
    .get(handle)
    .and_then(|connection| Statement::prepare(connection, handle, sql))
  else {
    return 0;
  };

  match statement.step() {
    Step::Row => statement.column_int(0),
    Step::Done | Step::Error => 0,
  }
}

/// Compile one statement. `?` marks a parameter to bind.
/// Returns a statement handle, or `0` on failure, which
/// includes SQL that holds more than one statement.
///
/// # Safety
///
/// `sql` must be null or a NUL-terminated string live for the
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_sqlite_prepare(
  handle: i64,
  sql: *const c_char,
) -> i64 {
  let Some(sql) = (unsafe { read_c_str(sql) }) else {
    return 0;
  };

  let mut registry = registry();
  let Registry {
    databases,
    statements,
  } = &mut *registry;

  databases
    .get(handle)
    .and_then(|connection| Statement::prepare(connection, handle, sql))
    .map_or(0, |statement| statements.insert(statement))
}

/// Bind an integer to the parameter at `index`, from 1.
/// Returns `0` on success, `1` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_bind_int(
  statement: i64,
  index: i64,
  value: i64,
) -> i64 {
  status(with_statement(statement, |statement| {
    statement.bind_int(sqlite_index(index), value)
  }))
}

/// Bind a float to the parameter at `index`, from 1. Returns
/// `0` on success, `1` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_bind_float(
  statement: i64,
  index: i64,
  value: f64,
) -> i64 {
  status(with_statement(statement, |statement| {
    statement.bind_float(sqlite_index(index), value)
  }))
}

/// Bind text to the parameter at `index`, from 1. The text is a
/// value: SQLite never reads it as SQL. Returns `0` on success,
/// `1` on failure.
///
/// # Safety
///
/// `value` must be null or a NUL-terminated string live for the
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_sqlite_bind_str(
  statement: i64,
  index: i64,
  value: *const c_char,
) -> i64 {
  let Some(value) = (unsafe { read_c_str(value) }) else {
    return STATUS_ERROR;
  };

  status(with_statement(statement, |statement| {
    statement.bind_text(sqlite_index(index), value)
  }))
}

/// Bind NULL to the parameter at `index`, from 1. Returns `0`
/// on success, `1` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_bind_null(statement: i64, index: i64) -> i64 {
  status(with_statement(statement, |statement| {
    statement.bind_null(sqlite_index(index))
  }))
}

/// Run the statement to its next row or to its end. Returns `1`
/// when a row is ready, `0` at the end, `-1` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_step(statement: i64) -> i64 {
  match with_statement(statement, Statement::step) {
    Some(Step::Row) => STEP_ROW,
    Some(Step::Done) => STEP_DONE,
    Some(Step::Error) | None => STEP_ERROR,
  }
}

/// Rewind the statement and drop its bindings, ready to bind
/// and step again. Returns `0` on success, `1` on failure.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_reset(statement: i64) -> i64 {
  status(with_statement(statement, Statement::reset))
}

/// The column at `index`, from 0, of the current row as an
/// integer. `0` without a row.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_column_int(statement: i64, index: i64) -> i64 {
  with_statement(statement, |statement| {
    statement.column_int(sqlite_index(index))
  })
  .unwrap_or(0)
}

/// The column at `index`, from 0, of the current row as a
/// float. `0.0` without a row.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_column_float(statement: i64, index: i64) -> f64 {
  with_statement(statement, |statement| {
    statement.column_float(sqlite_index(index))
  })
  .unwrap_or(0.0)
}

/// The column at `index`, from 0, of the current row as text.
/// Empty without a row and for NULL. The bytes are valid until
/// this thread's next `zo_sqlite_column_str`.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_column_str(statement: i64, index: i64) -> CBytes {
  with_statement(statement, |statement| {
    stage_cbytes(&OUT, statement.column_bytes(sqlite_index(index)))
  })
  .unwrap_or_else(CBytes::empty)
}

/// `1` when the column at `index`, from 0, of the current row
/// is NULL or there is no such column, `0` otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_column_is_null(statement: i64, index: i64) -> i64 {
  with_statement(statement, |statement| {
    statement.column_is_null(sqlite_index(index))
  })
  .map_or(1, i64::from)
}

/// Finalize a statement and retire its handle. Returns `0` on
/// success, `1` when the handle is not a prepared statement,
/// which includes a second finalize.
#[unsafe(no_mangle)]
pub extern "C" fn zo_sqlite_finalize(statement: i64) -> i64 {
  match registry().statements.remove(statement) {
    Some(_) => STATUS_OK,
    None => STATUS_ERROR,
  }
}
