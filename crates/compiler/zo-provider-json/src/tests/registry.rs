use crate::json::{
  registry_slot_counts, zo_json_as_i64, zo_json_free, zo_json_get,
  zo_json_get_at, zo_json_kind, zo_json_parse_str,
};

use std::ffi::CString;

/// Rounds of parse and free. Large against `SLACK` so a
/// registry that never reuses a slot cannot pass.
const ROUNDS: usize = 2_000;
/// Slots other tests of this process may take while this one
/// runs: the registry is one per process.
const SLACK: usize = 64;

fn parse(source: &str) -> i64 {
  let source = CString::new(source).expect("no interior NUL");

  // SAFETY: `source` is a live NUL-terminated UTF-8 string.
  unsafe { zo_json_parse_str(source.as_ptr()) }
}

fn get(handle: i64, key: &str) -> i64 {
  let key = CString::new(key).expect("no interior NUL");

  // SAFETY: `key` is a live NUL-terminated UTF-8 string.
  unsafe { zo_json_get(handle, key.as_ptr()) }
}

#[test]
fn freed_slots_are_reused() {
  let (roots_before, handles_before) = registry_slot_counts();

  for _ in 0..ROUNDS {
    let doc = parse(r#"{"items": [1, 2, 3]}"#);
    let items = get(doc, "items");
    let first = zo_json_get_at(items, 0);

    assert_eq!(zo_json_as_i64(first), 1);

    zo_json_free(first);
    zo_json_free(items);
    zo_json_free(doc);
  }

  let (roots_after, handles_after) = registry_slot_counts();

  assert!(
    roots_after - roots_before < SLACK,
    "{} root slots for {ROUNDS} freed documents",
    roots_after - roots_before,
  );
  assert!(
    handles_after - handles_before < SLACK,
    "{} handle slots for {ROUNDS} freed rounds",
    handles_after - handles_before,
  );
}

#[test]
fn a_freed_handle_does_not_read_the_next_document() {
  let old = parse("41");

  zo_json_free(old);

  let fresh = parse("42");

  assert_ne!(old, fresh);
  assert_eq!(zo_json_as_i64(old), 0);
  assert_eq!(zo_json_kind(old), 0);
  assert_eq!(zo_json_as_i64(fresh), 42);

  zo_json_free(fresh);
}

#[test]
fn a_second_free_is_ignored() {
  let doc = parse(r#"{"a": 1}"#);
  let field = get(doc, "a");

  zo_json_free(doc);
  zo_json_free(doc);

  assert_eq!(zo_json_as_i64(field), 1, "the field keeps the document");

  zo_json_free(field);
  zo_json_free(field);

  assert_eq!(zo_json_as_i64(field), 0);
}
