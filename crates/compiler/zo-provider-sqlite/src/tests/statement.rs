use super::common::{exec, open_memory, query_int};

use crate::{
  zo_sqlite_bind_float, zo_sqlite_bind_int, zo_sqlite_bind_null,
  zo_sqlite_bind_str, zo_sqlite_close, zo_sqlite_column_float,
  zo_sqlite_column_int, zo_sqlite_column_is_null, zo_sqlite_column_str,
  zo_sqlite_finalize, zo_sqlite_prepare, zo_sqlite_reset, zo_sqlite_step,
};

use std::ffi::CString;

fn prepare(db: i64, sql: &str) -> i64 {
  let sql = CString::new(sql).expect("no interior NUL");

  // SAFETY: `sql` is a live NUL-terminated UTF-8 string.
  unsafe { zo_sqlite_prepare(db, sql.as_ptr()) }
}

fn bind_str(statement: i64, index: i64, value: &str) -> i64 {
  let value = CString::new(value).expect("no interior NUL");

  // SAFETY: `value` is a live NUL-terminated UTF-8 string.
  unsafe { zo_sqlite_bind_str(statement, index, value.as_ptr()) }
}

fn column_str(statement: i64, index: i64) -> String {
  let bytes = zo_sqlite_column_str(statement, index);

  // SAFETY: the provider staged `len` bytes at `ptr`, valid
  // until this thread's next column read.
  let slice = unsafe {
    std::slice::from_raw_parts(bytes.ptr.cast::<u8>(), bytes.len as usize)
  };

  String::from_utf8(slice.to_vec()).expect("the column is UTF-8")
}

fn scores(db: i64) {
  assert_eq!(
    exec(
      db,
      "CREATE TABLE scores (player TEXT, score INTEGER, ratio REAL)"
    ),
    0,
  );
}

#[test]
fn a_bound_text_is_a_value_not_sql() {
  let db = open_memory();

  scores(db);

  let hostile = "x'); DROP TABLE scores; --";
  let insert = prepare(db, "INSERT INTO scores VALUES (?, ?, ?)");

  assert!(insert > 0);
  assert_eq!(bind_str(insert, 1, hostile), 0);
  assert_eq!(zo_sqlite_bind_int(insert, 2, 5_000_000_000), 0);
  assert_eq!(zo_sqlite_bind_float(insert, 3, 0.5), 0);
  assert_eq!(zo_sqlite_step(insert), 0);
  assert_eq!(zo_sqlite_finalize(insert), 0);

  let select = prepare(db, "SELECT player, score, ratio FROM scores");

  assert_eq!(zo_sqlite_step(select), 1);
  assert_eq!(column_str(select, 0), hostile);
  assert_eq!(zo_sqlite_column_int(select, 1), 5_000_000_000);
  assert_eq!(zo_sqlite_column_float(select, 2), 0.5);
  assert_eq!(zo_sqlite_step(select), 0);
  assert_eq!(zo_sqlite_finalize(select), 0);

  assert_eq!(query_int(db, "SELECT COUNT(*) FROM scores"), 1);

  zo_sqlite_close(db);
}

#[test]
fn prepare_refuses_a_second_statement() {
  let db = open_memory();

  scores(db);

  assert_eq!(prepare(db, "SELECT 1; DROP TABLE scores"), 0);
  assert_eq!(prepare(db, "not sql"), 0);
  assert_eq!(prepare(db, ""), 0);
  assert!(prepare(db, "SELECT 1;  ") > 0);
  assert_eq!(query_int(db, "SELECT COUNT(*) FROM scores"), 0);

  zo_sqlite_close(db);
}

#[test]
fn a_statement_runs_again_after_reset() {
  let db = open_memory();

  scores(db);

  let insert = prepare(db, "INSERT INTO scores VALUES (?, ?, NULL)");

  for (player, score) in [("alice", 42), ("bob", 17), ("carol", 88)] {
    assert_eq!(bind_str(insert, 1, player), 0);
    assert_eq!(zo_sqlite_bind_int(insert, 2, score), 0);
    assert_eq!(zo_sqlite_step(insert), 0);
    assert_eq!(zo_sqlite_reset(insert), 0);
  }

  assert_eq!(zo_sqlite_finalize(insert), 0);
  assert_eq!(query_int(db, "SELECT SUM(score) FROM scores"), 147);

  zo_sqlite_close(db);
}

#[test]
fn a_null_column_reads_as_null() {
  let db = open_memory();

  scores(db);

  let insert = prepare(db, "INSERT INTO scores VALUES (?, ?, ?)");

  assert_eq!(zo_sqlite_bind_null(insert, 1), 0);
  assert_eq!(zo_sqlite_bind_int(insert, 2, 1), 0);
  assert_eq!(zo_sqlite_bind_null(insert, 3), 0);
  assert_eq!(zo_sqlite_step(insert), 0);
  assert_eq!(zo_sqlite_finalize(insert), 0);

  let select = prepare(db, "SELECT player, score FROM scores");

  assert_eq!(zo_sqlite_step(select), 1);
  assert_eq!(zo_sqlite_column_is_null(select, 0), 1);
  assert_eq!(zo_sqlite_column_is_null(select, 1), 0);
  assert_eq!(column_str(select, 0), "");

  zo_sqlite_close(db);
}

#[test]
fn a_column_read_without_a_row_is_empty() {
  let db = open_memory();
  let select = prepare(db, "SELECT 7, 'seven'");

  assert_eq!(zo_sqlite_column_int(select, 0), 0, "before the first step");
  assert_eq!(zo_sqlite_step(select), 1);
  assert_eq!(zo_sqlite_column_int(select, 0), 7);
  assert_eq!(zo_sqlite_column_int(select, 2), 0, "past the last column");
  assert_eq!(zo_sqlite_column_int(select, -1), 0);
  assert_eq!(zo_sqlite_column_is_null(select, 2), 1);
  assert_eq!(zo_sqlite_step(select), 0);
  assert_eq!(column_str(select, 1), "", "after the last row");

  zo_sqlite_close(db);
}

#[test]
fn a_bind_past_the_parameters_fails() {
  let db = open_memory();
  let select = prepare(db, "SELECT ?");

  assert_eq!(zo_sqlite_bind_int(select, 1, 1), 0);
  assert_eq!(zo_sqlite_bind_int(select, 2, 1), 1);
  assert_eq!(zo_sqlite_bind_int(select, 0, 1), 1);
  assert_eq!(zo_sqlite_bind_int(select, i64::MAX, 1), 1);

  zo_sqlite_close(db);
}

#[test]
fn a_second_finalize_is_refused() {
  let db = open_memory();
  let select = prepare(db, "SELECT 1");

  assert_eq!(zo_sqlite_finalize(select), 0);
  assert_eq!(zo_sqlite_finalize(select), 1);
  assert_eq!(zo_sqlite_step(select), -1);
  assert_eq!(zo_sqlite_bind_int(select, 1, 1), 1);
  assert_eq!(zo_sqlite_column_int(select, 0), 0);

  zo_sqlite_close(db);
}

#[test]
fn closing_a_database_retires_its_statements() {
  let db = open_memory();
  let other = open_memory();
  let closed = prepare(db, "SELECT 1");
  let kept = prepare(other, "SELECT 2");

  zo_sqlite_close(db);

  assert_eq!(zo_sqlite_step(closed), -1);
  assert_eq!(zo_sqlite_finalize(closed), 1);
  assert_eq!(zo_sqlite_step(kept), 1);
  assert_eq!(zo_sqlite_column_int(kept, 0), 2);
  assert_eq!(prepare(db, "SELECT 1"), 0, "the database handle is retired");

  zo_sqlite_close(other);
}

#[test]
fn a_retired_handle_does_not_reach_the_next_database() {
  let old = open_memory();

  assert_eq!(exec(old, "CREATE TABLE secret (x INTEGER)"), 0);

  zo_sqlite_close(old);

  let fresh = open_memory();

  assert_ne!(old, fresh);
  assert_ne!(exec(old, "CREATE TABLE t (x INTEGER)"), 0);
  assert_eq!(
    query_int(fresh, "SELECT COUNT(*) FROM sqlite_master"),
    0,
    "the stale handle wrote nothing to the new database",
  );

  zo_sqlite_close(fresh);
}
