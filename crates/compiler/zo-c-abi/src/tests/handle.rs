use crate::HandleTable;

#[test]
fn a_handle_reads_its_value() {
  let mut table = HandleTable::new();
  let first = table.insert("first");
  let second = table.insert("second");

  assert_ne!(first, 0);
  assert_ne!(first, second);
  assert_eq!(table.get(first), Some(&"first"));
  assert_eq!(table.get(second), Some(&"second"));
  assert_eq!(table.len(), 2);
}

#[test]
fn zero_and_negative_values_are_not_handles() {
  let mut table = HandleTable::new();

  table.insert(1);

  assert_eq!(table.get(0), None);
  assert_eq!(table.get(-1), None);
  assert_eq!(table.get(i64::MIN), None);
  assert_eq!(table.remove(0), None);
}

#[test]
fn a_second_remove_finds_nothing() {
  let mut table = HandleTable::new();
  let handle = table.insert(7);

  assert_eq!(table.remove(handle), Some(7));
  assert_eq!(table.remove(handle), None);
  assert_eq!(table.get(handle), None);
  assert!(table.is_empty());
}

#[test]
fn a_freed_slot_is_reused() {
  let mut table = HandleTable::new();

  for round in 0..10_000 {
    let handle = table.insert(round);

    assert_eq!(table.remove(handle), Some(round));
  }

  assert_eq!(table.slot_count(), 1);
}

#[test]
fn a_stale_handle_does_not_read_the_new_value() {
  let mut table = HandleTable::new();
  let stale = table.insert("old");

  table.remove(stale);

  let fresh = table.insert("new");

  assert_eq!(table.slot_count(), 1);
  assert_ne!(stale, fresh);
  assert_eq!(table.get(stale), None);
  assert_eq!(table.remove(stale), None);
  assert_eq!(table.get(fresh), Some(&"new"));
}

#[test]
fn a_handle_past_the_table_finds_nothing() {
  let mut table = HandleTable::new();

  table.insert(1);

  assert_eq!(table.get(2), None);
  assert_eq!(table.get(i64::MAX), None);
}

#[test]
fn get_mut_changes_the_stored_value() {
  let mut table = HandleTable::new();
  let handle = table.insert(1);

  if let Some(value) = table.get_mut(handle) {
    *value = 2;
  }

  assert_eq!(table.get(handle), Some(&2));
}

#[test]
fn retain_removes_and_retires_the_rejected_values() {
  let mut table = HandleTable::new();
  let odd = table.insert(1);
  let even = table.insert(2);

  assert_eq!(table.retain(|value| value % 2 == 0), [1]);
  assert_eq!(table.get(odd), None);
  assert_eq!(table.get(even), Some(&2));
  assert_eq!(table.len(), 1);
}
