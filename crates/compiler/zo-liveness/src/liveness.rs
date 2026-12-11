//! Backward bitvector liveness analysis.

use crate::bitvec::BitVec;
use crate::insn::{insn_var_def, insn_var_use, visit_uses};

use zo_interner::Symbol;
use zo_sir::Insn;
use zo_value::ValueId;

use rustc_hash::FxHashMap as HashMap;

/// Marks a missing entry: a value with no bit, a successor that
/// does not exist.
const ABSENT: u32 = u32::MAX;

/// Bits in one word of a liveness row.
const WORD_BITS: usize = 64;

/// How many table slots per instruction a function may spend on
/// the dense value index before the index falls back to a hash
/// map. A function's values are numbered in a run, so the dense
/// table fits; the limit only stops a function that names two
/// values numbered far apart from allocating the gap.
const DENSE_SLOTS_PER_INSN: usize = 8;

/// Slots the dense value index may always use, whatever the
/// function's length.
const DENSE_SLOTS_MIN: usize = 64;

/// The bit a function gives each `ValueId` it names.
enum ValueIndex {
  /// `bits[value - base]`, [`ABSENT`] for a value the function
  /// does not name.
  Dense { base: u32, bits: Vec<u32> },
  /// Values numbered too far apart for a table.
  Sparse(HashMap<u32, u32>),
}

impl ValueIndex {
  /// An empty index for values in `low..=high`, named by a
  /// function of `len` instructions.
  fn new(low: u32, high: u32, len: usize) -> Self {
    let span = (high as usize).saturating_sub(low as usize) + 1;

    if low > high {
      Self::Dense {
        base: 0,
        bits: Vec::new(),
      }
    } else if span <= DENSE_SLOTS_MIN + len * DENSE_SLOTS_PER_INSN {
      Self::Dense {
        base: low,
        bits: vec![ABSENT; span],
      }
    } else {
      Self::Sparse(HashMap::default())
    }
  }

  /// The bit of `value`, taking `next` and advancing it when
  /// the value has none yet.
  #[inline]
  fn bit_or_insert(&mut self, value: u32, next: &mut u32) -> u32 {
    let slot = match self {
      Self::Dense { base, bits } => &mut bits[(value - *base) as usize],
      Self::Sparse(bits) => bits.entry(value).or_insert(ABSENT),
    };

    if *slot == ABSENT {
      *slot = *next;
      *next += 1;
    }

    *slot
  }

  /// The bit of `value`, if the function names it.
  #[inline]
  fn bit(&self, value: u32) -> Option<u32> {
    let bit = match self {
      Self::Dense { base, bits } => {
        *bits.get(value.checked_sub(*base)? as usize)?
      }
      Self::Sparse(bits) => *bits.get(&value)?,
    };

    (bit != ABSENT).then_some(bit)
  }
}

/// Which values are live after each instruction of a function
/// body.
///
/// A liveness row per instruction costs instructions × values
/// bits, which one long function turns into gigabytes. Rows are
/// kept per basic block instead. Inside a block control only
/// falls through, so what happens to a value after an
/// instruction is read off the value's own events: its next use
/// or definition in the block decides, and with neither left the
/// block's live-out row does.
pub struct LivenessInfo {
  /// `ValueId` → bit inside a row.
  index: ValueIndex,
  /// Every use and definition of every value, grouped by the
  /// value's bit and ascending inside a group. An event is
  /// `instruction * 2`, plus [`EVENT_DEFINITION`] for a
  /// definition, so the uses of an instruction sort before its
  /// definition: an instruction reads its operands before it
  /// writes its result.
  events: Vec<u32>,
  /// Where the group of each bit starts in `events`; one entry
  /// past the last bit closes the last group.
  event_starts: Vec<u32>,
  /// The basic block of each instruction, by local index.
  block_of: Vec<u32>,
  /// The local index one past the last instruction of each
  /// block.
  block_ends: Vec<u32>,
  /// One live-out row of `words` words per block.
  live_out: Vec<u64>,
  /// Words in one row.
  words: usize,
}

/// The low bit of an event that is a definition.
const EVENT_DEFINITION: u32 = 1;

impl LivenessInfo {
  /// Returns true if `ValueId(vid_raw)` is live-out at
  /// local instruction index `i`. A value the function does
  /// not name is not live.
  #[inline]
  pub fn is_live_out_raw(&self, i: usize, vid_raw: u32) -> bool {
    let Some(bit) = self.index.bit(vid_raw) else {
      return false;
    };

    let bit = bit as usize;
    let block = self.block_of[i] as usize;
    let events = &self.events
      [self.event_starts[bit] as usize..self.event_starts[bit + 1] as usize];
    let after = i as u32 * 2 + EVENT_DEFINITION;
    let next = events.partition_point(|&event| event <= after);

    match events.get(next) {
      Some(&event) if event / 2 < self.block_ends[block] => {
        event & EVENT_DEFINITION == 0
      }
      _ => {
        let word = self.live_out[block * self.words + bit / WORD_BITS];

        word >> (bit % WORD_BITS) & 1 == 1
      }
    }
  }
}

/// True for an instruction control never falls out of into the
/// next one without a choice: the last of its basic block.
fn ends_block(insn: &Insn) -> bool {
  matches!(
    insn,
    Insn::Jump { .. } | Insn::BranchIfNot { .. } | Insn::Return { .. }
  )
}

/// The instructions control can reach next from the instruction
/// at local index `i` of `insns[start..end]`, as local indices.
/// An instruction has at most two; [`ABSENT`] fills the rest.
fn successors(
  insns: &[Insn],
  i: usize,
  labels: &HashMap<u32, u32>,
) -> [u32; 2] {
  let next = if i + 1 < insns.len() {
    i as u32 + 1
  } else {
    ABSENT
  };
  let label = |target: &u32| labels.get(target).copied().unwrap_or(ABSENT);

  match &insns[i] {
    Insn::Jump { target } => [label(target), ABSENT],
    Insn::BranchIfNot { target, .. } => [next, label(target)],
    Insn::Return { .. } => [ABSENT, ABSENT],
    _ => [next, ABSENT],
  }
}

/// The local index of every label in `insns`.
fn label_positions(insns: &[Insn]) -> HashMap<u32, u32> {
  let mut labels = HashMap::default();

  for (i, insn) in insns.iter().enumerate() {
    if let Insn::Label { id } = insn {
      labels.insert(*id, i as u32);
    }
  }

  labels
}

/// Backward bitvector liveness of the `ValueId`s in the function
/// body `insns[start..end]`, to a fixed point over its control
/// flow.
pub fn analyze(
  insns: &[Insn],
  start: usize,
  end: usize,
  value_ids: &[Option<ValueId>],
  _num_values: u32,
) -> LivenessInfo {
  let body = &insns[start..end];
  let n = body.len();
  let mut low = u32::MAX;
  let mut high = 0;

  for (i, insn) in body.iter().enumerate() {
    if let Some(vid) = value_ids[start + i] {
      low = low.min(vid.0);
      high = high.max(vid.0);
    }

    visit_uses(insn, |u| {
      if u.0 != ABSENT {
        low = low.min(u.0);
        high = high.max(u.0);
      }
    });
  }

  // One walk hands out the bits, cuts the blocks and gathers
  // each instruction's events as `(bit, event)`; the events are
  // grouped by bit once the number of bits is known.
  let mut index = ValueIndex::new(low, high, n);
  let mut next_bit = 0;
  let mut pending = Vec::with_capacity(n * 2);
  let mut block_of = Vec::with_capacity(n);
  let mut block_ends = Vec::new();
  let mut labels = HashMap::default();

  for (i, insn) in body.iter().enumerate() {
    let is_label = matches!(insn, Insn::Label { .. });

    if i > 0 && (is_label || ends_block(&body[i - 1])) {
      block_ends.push(i as u32);
    }

    if let Insn::Label { id } = insn {
      labels.insert(*id, i as u32);
    }

    block_of.push(block_ends.len() as u32);

    visit_uses(insn, |u| {
      if u.0 != ABSENT {
        pending.push((index.bit_or_insert(u.0, &mut next_bit), i as u32 * 2));
      }
    });

    if let Some(vid) = value_ids[start + i] {
      pending.push((
        index.bit_or_insert(vid.0, &mut next_bit),
        i as u32 * 2 + EVENT_DEFINITION,
      ));
    }
  }

  if n > 0 {
    block_ends.push(n as u32);
  }

  let bits = next_bit as usize;
  let blocks = block_ends.len();
  let words = bits.div_ceil(WORD_BITS);

  // Counting sort by bit. `pending` is in instruction order, so
  // each group comes out ascending. Counts sit one slot late:
  // after the prefix sum `event_starts[bit + 1]` is where group
  // `bit` starts, the fill below walks it to where the group
  // ends, and that is where group `bit + 1` starts.
  let mut event_starts = vec![0u32; bits + 2];

  for &(bit, _) in &pending {
    event_starts[bit as usize + 2] += 1;
  }

  for bit in 0..bits {
    event_starts[bit + 2] += event_starts[bit + 1];
  }

  let mut events = vec![0u32; pending.len()];

  // A block reads `exposed` values before it writes them and
  // writes `defined` ones: the two sets its live-in is made of.
  let mut exposed = vec![0u64; blocks * words];
  let mut defined = vec![0u64; blocks * words];

  for &(bit, event) in &pending {
    let cursor = &mut event_starts[bit as usize + 1];

    events[*cursor as usize] = event;
    *cursor += 1;

    let at = block_of[(event / 2) as usize] as usize * words
      + bit as usize / WORD_BITS;
    let mask = 1u64 << (bit as usize % WORD_BITS);

    if event & EVENT_DEFINITION != 0 {
      defined[at] |= mask;
    } else if defined[at] & mask == 0 {
      exposed[at] |= mask;
    }
  }

  let block_succs = block_ends
    .iter()
    .map(|&block_end| {
      successors(body, block_end as usize - 1, &labels).map(|succ| {
        if succ == ABSENT {
          ABSENT
        } else {
          block_of[succ as usize]
        }
      })
    })
    .collect::<Vec<_>>();

  let mut live_in = vec![0u64; blocks * words];
  let mut live_out = vec![0u64; blocks * words];
  let mut changed = true;

  while changed {
    changed = false;

    for block in (0..blocks).rev() {
      for word in 0..words {
        let mut out = 0;

        for &succ in &block_succs[block] {
          if succ != ABSENT {
            out |= live_in[succ as usize * words + word];
          }
        }

        let at = block * words + word;
        let live = exposed[at] | (out & !defined[at]);

        if out != live_out[at] || live != live_in[at] {
          live_out[at] = out;
          live_in[at] = live;
          changed = true;
        }
      }
    }
  }

  LivenessInfo {
    index,
    events,
    event_starts,
    block_of,
    block_ends,
    live_out,
    words,
  }
}

/// Which named variables are live after each instruction of a
/// function body.
pub struct VariableLiveness {
  /// Per-instruction (local index) live-out sets. Bit index =
  /// `var_map[symbol]`.
  var_live_out: Vec<BitVec>,
  /// Maps Symbol → bit index in the sets.
  var_map: HashMap<Symbol, usize>,
}

impl VariableLiveness {
  /// Returns true if the named variable is live-out at
  /// local instruction index `i`.
  pub fn is_var_live_out(&self, i: usize, name: Symbol) -> bool {
    self
      .var_map
      .get(&name)
      .is_some_and(|&bit| self.var_live_out[i].test(bit))
  }
}

/// Backward bitvector liveness of the named variables in the
/// function body `insns[start..end]`: a `Store` defines its
/// variable, a local `Load` or a `Drop` uses it.
pub fn analyze_variables(
  insns: &[Insn],
  start: usize,
  end: usize,
) -> VariableLiveness {
  let n = end - start;
  let mut var_map = HashMap::default();

  for insn in &insns[start..end] {
    for sym in [insn_var_def(insn), insn_var_use(insn)]
      .into_iter()
      .flatten()
    {
      let next = var_map.len();

      var_map.entry(sym).or_insert(next);
    }
  }

  let nvars = var_map.len();
  let mut var_defs = vec![BitVec::new(nvars); n];
  let mut var_uses = vec![BitVec::new(nvars); n];

  for (i, insn) in insns[start..end].iter().enumerate() {
    if let Some(sym) = insn_var_def(insn) {
      var_defs[i].set(var_map[&sym]);
    }

    if let Some(sym) = insn_var_use(insn) {
      var_uses[i].set(var_map[&sym]);
    }
  }

  let body = &insns[start..end];
  let labels = label_positions(body);
  let succs = (0..n)
    .map(|i| successors(body, i, &labels))
    .collect::<Vec<_>>();
  let mut var_live_in = vec![BitVec::new(nvars); n];
  let mut var_live_out = vec![BitVec::new(nvars); n];
  let mut var_new_out = BitVec::new(nvars);
  let mut var_new_in = BitVec::new(nvars);
  let mut var_tmp = BitVec::new(nvars);
  let mut changed = true;

  while changed {
    changed = false;

    for i in (0..n).rev() {
      var_new_out.clear();

      for &succ in &succs[i] {
        if succ != ABSENT {
          var_new_out.union_with(&var_live_in[succ as usize]);
        }
      }

      if var_new_out != var_live_out[i] {
        var_live_out[i].copy_from(&var_new_out);
        changed = true;
      }

      var_new_in.copy_from(&var_uses[i]);
      var_tmp.copy_from(&var_live_out[i]);
      var_tmp.difference_with(&var_defs[i]);
      var_new_in.union_with(&var_tmp);

      if var_new_in != var_live_in[i] {
        var_live_in[i].copy_from(&var_new_in);
        changed = true;
      }
    }
  }

  VariableLiveness {
    var_live_out,
    var_map,
  }
}
