use super::common::{exec, open_memory, query_int};

use crate::zo_sqlite_close;

#[test]
fn exec_runs_one_statement() {
  let db = open_memory();

  assert_eq!(
    exec(db, "CREATE TABLE scores (player TEXT, score INTEGER)"),
    0
  );
  assert_eq!(exec(db, "INSERT INTO scores VALUES ('alice', 42);"), 0);
  assert_eq!(query_int(db, "SELECT COUNT(*) FROM scores"), 1);

  zo_sqlite_close(db);
}

#[test]
fn exec_refuses_a_second_statement() {
  let db = open_memory();

  assert_eq!(
    exec(db, "CREATE TABLE scores (player TEXT, score INTEGER)"),
    0
  );

  let stacked = "INSERT INTO scores VALUES ('eve', 1); DROP TABLE scores";

  assert_ne!(exec(db, stacked), 0, "two statements in one call");
  assert_eq!(exec(db, "INSERT INTO scores VALUES ('bob', 2)"), 0);
  assert_eq!(
    query_int(db, "SELECT COUNT(*) FROM scores"),
    1,
    "neither half of the refused call ran",
  );

  zo_sqlite_close(db);
}

#[test]
fn a_closed_database_refuses_every_call() {
  let db = open_memory();

  zo_sqlite_close(db);
  zo_sqlite_close(db);

  assert_ne!(exec(db, "CREATE TABLE t (x INTEGER)"), 0);
  assert_eq!(query_int(db, "SELECT 1"), 0);
}
