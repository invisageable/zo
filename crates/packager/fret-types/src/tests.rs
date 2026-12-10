use crate::{is_project_relative, is_valid_name};

use std::path::Path;

#[test]
fn name_accepts_one_plain_component() {
  assert!(is_valid_name("my-app"));
  assert!(is_valid_name("zoc_2.0"));
  assert!(is_valid_name("café"));
}

#[test]
fn name_rejects_paths() {
  assert!(!is_valid_name(""));
  assert!(!is_valid_name("."));
  assert!(!is_valid_name(".."));
  assert!(!is_valid_name("../../bin/git"));
  assert!(!is_valid_name("/usr/local/bin/git"));
  assert!(!is_valid_name("out/app"));
  assert!(!is_valid_name("out\\app"));
}

#[test]
fn name_rejects_characters_that_break_the_manifest() {
  assert!(!is_valid_name("a\"b"));
  assert!(!is_valid_name("a\nb"));
}

#[test]
fn project_relative_accepts_paths_below_the_root() {
  assert!(is_project_relative(Path::new("src")));
  assert!(is_project_relative(Path::new("src/main.zo")));
  assert!(is_project_relative(Path::new("./src/main.zo")));
}

#[test]
fn project_relative_rejects_escapes() {
  assert!(!is_project_relative(Path::new("")));
  assert!(!is_project_relative(Path::new("/etc")));
  assert!(!is_project_relative(Path::new("../other")));
  assert!(!is_project_relative(Path::new("src/../../other")));
}
