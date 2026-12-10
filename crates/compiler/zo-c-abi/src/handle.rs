//! Handles a provider gives to a zo program in place of pointers.

/// Bits of a handle that hold the slot number plus one.
const SLOT_BITS: u32 = 32;
/// Mask of the slot part of a handle.
const SLOT_MASK: i64 = (1 << SLOT_BITS) - 1;
/// Mask of a generation. It keeps a handle positive, since zero
/// and negative values are how providers report a failure.
const GENERATION_MASK: u32 = (1 << 31) - 1;

/// One slot of a [`HandleTable`].
struct Slot<T> {
  /// How many values this slot has held before the current one.
  generation: u32,
  /// The value, or `None` once it is removed.
  value: Option<T>,
}

/// Values a provider owns, addressed by handle.
///
/// A handle names a slot and the generation of the value in it.
/// Removing a value frees its slot for the next insert and
/// retires every handle to it: a handle kept after `remove`
/// finds nothing, even when the slot holds a new value.
///
/// `0` is never a handle.
pub struct HandleTable<T> {
  /// Every slot ever used.
  slots: Vec<Slot<T>>,
  /// Slots whose value was removed, reused before the table
  /// grows.
  free: Vec<u32>,
}

impl<T> HandleTable<T> {
  /// An empty table.
  pub const fn new() -> Self {
    Self {
      slots: Vec::new(),
      free: Vec::new(),
    }
  }

  /// Store `value` and return its handle.
  pub fn insert(&mut self, value: T) -> i64 {
    let index = match self.free.pop() {
      Some(index) => {
        self.slots[index as usize].value = Some(value);

        index
      }
      None => {
        self.slots.push(Slot {
          generation: 0,
          value: Some(value),
        });

        (self.slots.len() - 1) as u32
      }
    };

    let generation = self.slots[index as usize].generation;

    (i64::from(generation) << SLOT_BITS) | (i64::from(index) + 1)
  }

  /// The value `handle` names, if it is still stored.
  pub fn get(&self, handle: i64) -> Option<&T> {
    let index = self.live_slot(handle)?;

    self.slots[index].value.as_ref()
  }

  /// The value `handle` names, mutably, if it is still stored.
  pub fn get_mut(&mut self, handle: i64) -> Option<&mut T> {
    let index = self.live_slot(handle)?;

    self.slots[index].value.as_mut()
  }

  /// Take the value `handle` names out of the table. `None` when
  /// the handle was never given or its value is already removed.
  pub fn remove(&mut self, handle: i64) -> Option<T> {
    let index = self.live_slot(handle)?;
    let slot = &mut self.slots[index];
    let value = slot.value.take()?;

    slot.generation = (slot.generation + 1) & GENERATION_MASK;
    self.free.push(index as u32);

    Some(value)
  }

  /// Take every value `keep` rejects out of the table.
  pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) -> Vec<T> {
    let mut removed = Vec::new();

    for (index, slot) in self.slots.iter_mut().enumerate() {
      if slot.value.as_ref().is_some_and(|value| !keep(value))
        && let Some(value) = slot.value.take()
      {
        slot.generation = (slot.generation + 1) & GENERATION_MASK;
        self.free.push(index as u32);
        removed.push(value);
      }
    }

    removed
  }

  /// Number of slots the table has allocated, in use or free.
  pub fn slot_count(&self) -> usize {
    self.slots.len()
  }

  /// Number of values stored.
  pub fn len(&self) -> usize {
    self.slots.len() - self.free.len()
  }

  /// Whether the table stores no value.
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// The slot index of `handle` when its generation is the
  /// slot's current one.
  fn live_slot(&self, handle: i64) -> Option<usize> {
    if handle <= 0 {
      return None;
    }

    let index = usize::try_from((handle & SLOT_MASK) - 1).ok()?;
    let generation = u32::try_from(handle >> SLOT_BITS).ok()?;
    let slot = self.slots.get(index)?;

    (slot.generation == generation).then_some(index)
  }
}

impl<T> Default for HandleTable<T> {
  fn default() -> Self {
    Self::new()
  }
}
