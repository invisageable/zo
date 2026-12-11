//! The exit code of the `zo` binary and what it leaves behind.
//!
//! ```sh
//! cargo test -p zo --test exit
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A `samples/` file of this crate's tests.
fn sample(name: &str) -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .join("tests/samples")
    .join(name)
}

/// An empty directory for one test, given to `zo` as its
/// temporary directory so the test sees what `zo` leaves there.
fn scratch(test: &str) -> PathBuf {
  let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);

  if dir.exists() {
    fs::remove_dir_all(&dir).unwrap();
  }

  fs::create_dir_all(&dir).unwrap();

  dir
}

/// The code of the diagnostic both samples are refused with:
/// an undefined variable. It tells a refused program from a
/// run that failed for another reason with the same exit code.
const UNDEFINED_VARIABLE: &str = "[E0301]";

/// Runs `zo` with `args`, its temporary directory set to `tmp`.
fn zo(args: &[&str], tmp: &Path) -> Output {
  Command::new(env!("CARGO_BIN_EXE_zo"))
    .args(args)
    .env("TMPDIR", tmp)
    .env_remove("ZO_CORE_PATH")
    .output()
    .unwrap()
}

#[test]
fn a_missing_source_file_exits_with_the_io_code() {
  let tmp = scratch("missing_source");
  let output = zo(&["build", "no/such/file.zo"], &tmp);

  assert_eq!(output.status.code(), Some(3));
  assert_eq!(
    String::from_utf8_lossy(&output.stderr),
    "Error: File not found: no/such/file.zo\n",
  );
}

#[test]
fn an_ill_formed_program_exits_with_the_error_code() {
  let tmp = scratch("ill_formed_build");
  let source = sample("ill_formed.zo");
  let output = zo(
    &[
      "build",
      source.to_str().unwrap(),
      "--out-dir",
      tmp.to_str().unwrap(),
    ],
    &tmp,
  );

  assert_eq!(output.status.code(), Some(1));
  assert!(String::from_utf8_lossy(&output.stderr).contains(UNDEFINED_VARIABLE));
}

#[test]
fn a_failed_test_command_leaves_no_directory_behind() {
  let tmp = scratch("ill_formed_test");
  let source = sample("ill_formed_test.zo");
  let output = zo(&["test", source.to_str().unwrap()], &tmp);

  assert_eq!(output.status.code(), Some(1));
  assert!(String::from_utf8_lossy(&output.stderr).contains(UNDEFINED_VARIABLE));

  let left = fs::read_dir(&tmp)
    .unwrap()
    .map(|entry| entry.unwrap().file_name())
    .collect::<Vec<_>>();

  assert!(left.is_empty(), "left behind: {left:?}");
}

#[test]
fn a_failed_run_command_leaves_no_directory_behind() {
  let tmp = scratch("ill_formed_run");
  let source = sample("ill_formed.zo");
  let output = zo(&["run", source.to_str().unwrap()], &tmp);

  assert_eq!(output.status.code(), Some(1));
  assert!(String::from_utf8_lossy(&output.stderr).contains(UNDEFINED_VARIABLE));

  let left = fs::read_dir(&tmp)
    .unwrap()
    .map(|entry| entry.unwrap().file_name())
    .collect::<Vec<_>>();

  assert!(left.is_empty(), "left behind: {left:?}");
}
