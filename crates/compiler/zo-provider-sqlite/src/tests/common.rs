use crate::{zo_sqlite_exec, zo_sqlite_open, zo_sqlite_query_int};

use std::ffi::CString;

/// Open a private in-memory database.
pub(crate) fn open_memory() -> i64 {
  let path = CString::new(":memory:").expect("no interior NUL");

  // SAFETY: `path` is a live NUL-terminated UTF-8 string.
  let db = unsafe { zo_sqlite_open(path.as_ptr()) };

  assert!(db > 0, "the in-memory database opens");

  db
}

/// Run `sql` through `zo_sqlite_exec` and return its status.
pub(crate) fn exec(db: i64, sql: &str) -> i64 {
  let sql = CString::new(sql).expect("no interior NUL");

  // SAFETY: `sql` is a live NUL-terminated UTF-8 string.
  unsafe { zo_sqlite_exec(db, sql.as_ptr()) }
}

/// Run `sql` through `zo_sqlite_query_int`.
pub(crate) fn query_int(db: i64, sql: &str) -> i64 {
  let sql = CString::new(sql).expect("no interior NUL");

  // SAFETY: `sql` is a live NUL-terminated UTF-8 string.
  unsafe { zo_sqlite_query_int(db, sql.as_ptr()) }
}
