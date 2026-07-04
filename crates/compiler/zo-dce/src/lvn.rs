//! Block-local redundancy elimination: div/rem pairing.
//!
//! A block computing both `a / c` and `a % c` (constant `c`)
//! lowers each through the full magic-number multiply sequence —
//! two dependent `smulh` chains for one quotient. This pass
//! computes the quotient once and rewrites the remainder as
//! `a - q * c`, which is arithmetically identical to the
//! hardware `div`+`msub` lowering for every input (including
//! `INT_MIN / -1` wraparound), so no semantic edge cases exist.
//!
//! Power-of-two and zero divisors are skipped: their lowerings
//! (shift / hardware trap path) are already optimal, and pairing
//! them would trade a mask for a multiply.
//!
//! The pass is one linear scan plus one linear rebuild — no
//! fixpoint, no CFG. Pairing stays within a block (between two
//! `Label`/branch boundaries) and the two dividends must be the
//! same SSA value or two loads of the same un-stored-to local.
//! Runs BEFORE dead-code elimination so the orphaned duplicate
//! load and constant get swept for free.

use zo_sir::{BinOp, Insn, Sir};
use zo_value::ValueId;

use rustc_hash::FxHashMap as HashMap;

/// How a pair's dividend is identified: directly by SSA value,
/// or through equivalent loads of the same local. The generation
/// counter distinguishes loads separated by a `Store` to the
/// same symbol — those are NOT equivalent.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum LhsKey {
  Value(u32),
  Local { symbol: u32, generation: u32 },
}

/// One half of a div/rem pair waiting for its counterpart.
#[derive(Clone, Copy)]
struct PendingHalf {
  position: usize,
  is_div: bool,
}

/// A confirmed pair: `first` precedes `second` in the stream.
struct Pair {
  first: usize,
  second: usize,
}

/// Rewrites every same-block `div`/`rem`-by-constant pair over an
/// equivalent dividend so the quotient is computed once. Returns
/// the number of pairs rewritten (drives the caller's decision to
/// skip the rebuild entirely).
pub fn pair_div_rem(sir: &mut Sir) -> usize {
  let pairs = find_pairs(&sir.instructions);

  if pairs.is_empty() {
    return 0;
  }

  rewrite_pairs(sir, &pairs);
  pairs.len()
}

/// Scans the stream once, collecting div/rem pairs that share a
/// block, an equivalent dividend, and the same non-power-of-two
/// constant divisor.
fn find_pairs(instructions: &[Insn]) -> Vec<Pair> {
  let mut pairs = Vec::new();

  // Per-scan state. `consts` and `load_origin` accumulate for
  // the whole stream (SSA values are single-def within a
  // function; block boundaries don't invalidate them), while
  // `pending` — the pairing table — resets at every block
  // boundary because pairing across a branch needs dominance
  // analysis this pass deliberately avoids.
  let mut consts: HashMap<u32, u64> = HashMap::default();
  let mut load_origin: HashMap<u32, LhsKey> = HashMap::default();
  let mut symbol_generation: HashMap<u32, u32> = HashMap::default();
  let mut pending: HashMap<(LhsKey, u64, u32), PendingHalf> =
    HashMap::default();

  for (position, insn) in instructions.iter().enumerate() {
    match insn {
      Insn::ConstInt { dst, value, .. } => {
        consts.insert(dst.0, *value);
      }
      Insn::Load {
        dst,
        src: zo_sir::LoadSource::Local(symbol),
        ..
      } => {
        let generation = symbol_generation
          .get(&symbol.as_u32())
          .copied()
          .unwrap_or(0);

        load_origin.insert(
          dst.0,
          LhsKey::Local {
            symbol: symbol.as_u32(),
            generation,
          },
        );
      }
      Insn::Store { name, .. } => {
        *symbol_generation.entry(name.as_u32()).or_insert(0) += 1;
      }
      // Merged-module SIR reuses ValueIds across functions, so
      // every accumulated table resets at a function boundary —
      // a stale `consts` entry from the previous function would
      // otherwise alias an unrelated value.
      Insn::FunDef { .. } => {
        consts.clear();
        load_origin.clear();
        symbol_generation.clear();
        pending.clear();
      }
      Insn::Label { .. }
      | Insn::Jump { .. }
      | Insn::BranchIfNot { .. }
      | Insn::Return { .. } => {
        pending.clear();
      }
      Insn::BinOp {
        op: op @ (BinOp::Div | BinOp::Rem),
        lhs,
        rhs,
        ty_id,
        ..
      } => {
        let Some(&divisor) = consts.get(&rhs.0) else {
          continue;
        };

        if !divisor_pairs(divisor) {
          continue;
        }

        let lhs_key = load_origin
          .get(&lhs.0)
          .copied()
          .unwrap_or(LhsKey::Value(lhs.0));
        let key = (lhs_key, divisor, ty_id.0);
        let is_div = matches!(op, BinOp::Div);

        match pending.get(&key) {
          Some(half) if half.is_div != is_div => {
            pairs.push(Pair {
              first: half.position,
              second: position,
            });
            pending.remove(&key);
          }
          Some(_) => {}
          None => {
            pending.insert(key, PendingHalf { position, is_div });
          }
        }
      }
      _ => {}
    }
  }

  pairs
}

/// Whether pairing a divisor wins: non-zero and neither the
/// unsigned value nor the signed magnitude is a power of two —
/// those lower to a shift/mask already.
fn divisor_pairs(divisor: u64) -> bool {
  divisor != 0
    && !divisor.is_power_of_two()
    && !(divisor as i64).unsigned_abs().is_power_of_two()
}

/// Applies the pairs in one linear rebuild.
///
/// At the pair's FIRST position the quotient is computed and the
/// remainder derived from it (`rem = lhs - q * c`); the SECOND
/// position drops — its `dst` was either emitted with the trio
/// (hoisted `div`) or is the `sub`'s destination. Downstream uses
/// need no remapping because every original `dst` keeps its
/// ValueId; only WHERE it's defined moves, and it moves earlier,
/// which preserves def-before-use.
fn rewrite_pairs(sir: &mut Sir, pairs: &[Pair]) {
  // position -> pair index, split by role.
  let mut first_at: HashMap<usize, usize> = HashMap::default();
  let mut second_at: HashMap<usize, usize> = HashMap::default();

  for (index, pair) in pairs.iter().enumerate() {
    first_at.insert(pair.first, index);
    second_at.insert(pair.second, index);
  }

  // Snapshot each second half's dst before the stream is taken —
  // the rebuild moves instructions instead of cloning them (a
  // clone-per-insn rebuild would deep-copy every Template /
  // StructDef payload in the stream).
  let second_dsts: Vec<ValueId> = pairs
    .iter()
    .map(|pair| match &sir.instructions[pair.second] {
      Insn::BinOp { dst, .. } => *dst,
      _ => unreachable!("paired positions hold BinOp div/rem"),
    })
    .collect();

  let old_instructions = std::mem::take(&mut sir.instructions);
  let old_spans = std::mem::take(&mut sir.spans);
  let mut instructions =
    Vec::with_capacity(old_instructions.len() + pairs.len() * 2);
  let mut spans = Vec::with_capacity(old_spans.len() + pairs.len() * 2);

  for (position, insn) in old_instructions.into_iter().enumerate() {
    let span = old_spans[position];

    if second_at.contains_key(&position) {
      // The counterpart already produced this insn's dst.
      continue;
    }

    let Some(&pair_index) = first_at.get(&position) else {
      instructions.push(insn);
      spans.push(span);
      continue;
    };

    // Destructure the first half; `find_pairs` guarantees the
    // shape. The quotient always writes the div's dst so its
    // downstream uses stay valid; the remainder always writes
    // the rem's dst for the same reason.
    let Insn::BinOp {
      dst: first_dst,
      op: first_op,
      lhs,
      rhs,
      ty_id,
    } = insn
    else {
      unreachable!("paired positions hold BinOp div/rem");
    };

    let second_dst = second_dsts[pair_index];

    let (div_dst, rem_dst) = if matches!(first_op, BinOp::Div) {
      (first_dst, second_dst)
    } else {
      (second_dst, first_dst)
    };

    let product = ValueId(sir.next_value_id);

    sir.next_value_id += 1;

    instructions.push(Insn::BinOp {
      dst: div_dst,
      op: BinOp::Div,
      lhs,
      rhs,
      ty_id,
    });
    instructions.push(Insn::BinOp {
      dst: product,
      op: BinOp::Mul,
      lhs: div_dst,
      rhs,
      ty_id,
    });
    instructions.push(Insn::BinOp {
      dst: rem_dst,
      op: BinOp::Sub,
      lhs,
      rhs: product,
      ty_id,
    });

    for _ in 0..3 {
      spans.push(span);
    }
  }

  sir.instructions = instructions;
  sir.spans = spans;
}
