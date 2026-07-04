//! ```sh
//! cargo test -p zo-interner
//! ```

pub(crate) mod common;
pub(crate) mod errors;

use crate::interner::Interner;
use crate::symbol::Symbol;

#[test]
fn test_interner_basic() {
  let mut interner = Interner::new();

  assert_eq!(interner.get(Symbol::FUN), "fun");
  assert_eq!(interner.get(Symbol::IF), "if");

  let hello1 = interner.intern("hello");
  let world = interner.intern("world");
  let hello2 = interner.intern("hello");

  assert_eq!(hello1, hello2);
  assert_ne!(hello1, world);

  assert_eq!(interner.get(hello1), "hello");
  assert_eq!(interner.get(world), "world");
}

#[test]
fn serde_round_trip_rehydrates_the_reverse_map() {
  let mut interner = Interner::new();
  let hello = interner.intern("hello");
  let world = interner.intern("world");

  let bytes = postcard::to_allocvec(&interner).expect("serialize");
  let mut restored: Interner = postcard::from_bytes(&bytes).expect("bytes");

  restored.rehydrate();

  // Symbol ids survive as-is — strings load in index order.
  assert_eq!(restored.get(hello), "hello");
  assert_eq!(restored.get(world), "world");

  // The rebuilt map dedups exactly like the original…
  assert_eq!(restored.intern("hello"), hello);

  // …and new strings intern past the restored tail.
  let fresh = restored.intern("fresh");

  assert_ne!(fresh, hello);
  assert_ne!(fresh, world);
  assert_eq!(restored.get(fresh), "fresh");
}
