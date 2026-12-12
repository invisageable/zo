//! Which 32-bit integers may keep stale bits above bit 31.
//!
//! A 32-bit integer lives in a 64-bit register, extended by its
//! signedness. Arithmetic runs on the whole register, so the
//! code generator extends the result again after an add, a
//! subtract, a multiply, a left shift or a negation: one more
//! instruction for each.
//!
//! Some readers use the low 32 bits alone: those five operations
//! and a 32-bit compare. A result that only such readers see
//! needs no extension. This module finds those results.
//!
//! A local sits between a result and its readers. A *lazy* local
//! may hold stale upper bits: a store to it reads the low bits
//! alone, and a load whose value reaches a reader of the whole
//! register extends what it read. A local is lazy when that
//! costs fewer extensions than extending each result stored to
//! it, an instruction in a loop counting for more.
//!
//! A reader this module does not name reads the whole register,
//! so an instruction kind added later is correct with no change
//! here.

use crate::codegen::NarrowInt;
use crate::promotion::access_weight;

use zo_interner::Symbol;
use zo_sir::{BinOp, Insn, LoadSource, UnOp};
use zo_ty::TyId;
use zo_value::ValueId;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use std::ops::Range;

/// One function body and the loop depth of each of its
/// instructions.
pub(crate) struct Body<'a> {
  /// The instructions, from the `FunDef`.
  pub(crate) insns: &'a [Insn],
  /// Loop-nesting depth at each instruction. A missing entry
  /// counts as depth 0.
  pub(crate) loop_depth: &'a [u32],
}

/// The 32-bit integer type the accesses of a local agree on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Width {
  /// No store or load seen yet.
  Unseen,
  /// Every access so far has this 32-bit integer type.
  Word(u32),
  /// Two accesses disagree, one is not a 32-bit integer, or the
  /// local is a parameter.
  Mixed,
}

/// One store to a local or one load from it.
#[derive(Clone, Copy)]
struct Access {
  /// Position of the local in `Scratch::locals`.
  local: u32,
  /// The value stored, or the value the load defines.
  value: u32,
  /// Loop-weighted count of how often the access runs.
  weight: u32,
}

/// What the plan knows about one local of a function body.
struct Local {
  /// The name, to tell a reactive cell.
  name: Symbol,
  /// The type its accesses agree on.
  width: Width,
  /// Its stores, as a range of `Scratch::stores` once sorted.
  stores: Range<usize>,
  /// Whether it may hold stale upper bits.
  is_lazy: bool,
  /// Weight of the loads that extend if it is lazy.
  load_cost: u32,
  /// Weight of the stored results that extend if it is not.
  extension_cost: u32,
}

impl Local {
  fn new(name: Symbol) -> Self {
    Self {
      name,
      width: Width::Unseen,
      stores: 0..0,
      is_lazy: false,
      load_cost: 0,
      extension_cost: 0,
    }
  }

  /// Records the type of one access.
  fn see(&mut self, ty_id: TyId) {
    self.width = match self.width {
      _ if !NarrowInt::is_word(ty_id.0) => Width::Mixed,
      Width::Unseen => Width::Word(ty_id.0),
      Width::Word(seen) if seen == ty_id.0 => self.width,
      _ => Width::Mixed,
    };
  }
}

/// Working tables of one plan. They live across functions so a
/// program of many small functions allocates them once.
#[derive(Default)]
struct Scratch {
  /// Name of a local to its position in `locals`.
  index: HashMap<Symbol, u32>,
  /// Every local a store or a load names.
  locals: Vec<Local>,
  /// Every store, grouped by local once sorted.
  stores: Vec<Access>,
  /// Every load.
  loads: Vec<Access>,
  /// Values some instruction reads over the whole register.
  whole: HashSet<u32>,
  /// For the value a load of a lazy local defines, the position
  /// of that load in `loads`.
  load_of: HashMap<u32, u32>,
  /// Lazy locals whose costs changed.
  pending: Vec<u32>,
}

impl Scratch {
  fn clear(&mut self) {
    self.index.clear();
    self.locals.clear();
    self.stores.clear();
    self.loads.clear();
    self.whole.clear();
    self.load_of.clear();
    self.pending.clear();
  }

  /// The position of the local `name`, added on first sight.
  fn local(&mut self, name: Symbol) -> u32 {
    *self.index.entry(name).or_insert_with(|| {
      self.locals.push(Local::new(name));
      self.locals.len() as u32 - 1
    })
  }
}

/// The plan for one function body.
#[derive(Default)]
pub(crate) struct LowWords {
  /// Results the code generator leaves unextended.
  unextended: HashSet<u32>,
  /// Loads of a lazy local that extend the value they read.
  extended_loads: HashSet<u32>,
  /// Working tables, kept for the next function.
  scratch: Scratch,
}

impl LowWords {
  /// Whether the instruction that defines `value` skips the
  /// extension of its result.
  #[inline]
  pub(crate) fn skips_extension(&self, value: ValueId) -> bool {
    self.unextended.contains(&value.0)
  }

  /// Whether the load that defines `value` extends what it read.
  #[inline]
  pub(crate) fn extends_load(&self, value: ValueId) -> bool {
    self.extended_loads.contains(&value.0)
  }

  /// Replaces the plan with the one for `body`.
  ///
  /// `extends` tells whether the code generator extends the
  /// result of an instruction after it runs. `is_reactive` tells
  /// whether a local is a cell the runtime reads.
  pub(crate) fn plan(
    &mut self,
    body: Body<'_>,
    extends: impl Fn(&Insn) -> bool,
    is_reactive: impl Fn(Symbol) -> bool,
  ) {
    self.unextended.clear();
    self.extended_loads.clear();

    // Most functions have none of the five operations: they pay
    // this one scan, which stops at the first one otherwise.
    if !body.insns.iter().any(|insn| word_result(insn).is_some()) {
      return;
    }

    self.scratch.clear();
    self.collect(&body, extends);

    if self.unextended.is_empty() {
      return;
    }

    self.settle(is_reactive);

    let Scratch {
      locals,
      loads,
      whole,
      ..
    } = &self.scratch;

    self.unextended.retain(|value| !whole.contains(value));
    self.extended_loads.extend(
      loads
        .iter()
        .filter(|load| {
          locals[load.local as usize].is_lazy && whole.contains(&load.value)
        })
        .map(|load| load.value),
    );
  }

  /// Fills `unextended` with each result that would extend, the
  /// stores and loads of every local, and `whole` with each value
  /// an instruction reads over the whole register.
  fn collect(&mut self, body: &Body<'_>, extends: impl Fn(&Insn) -> bool) {
    let scratch = &mut self.scratch;

    for (position, insn) in body.insns.iter().enumerate() {
      let depth = body.loop_depth.get(position).copied().unwrap_or(0);
      let weight = access_weight(depth);

      match insn {
        Insn::Store { name, value, ty_id } => {
          let local = scratch.local(*name);

          scratch.locals[local as usize].see(*ty_id);
          scratch.stores.push(Access {
            local,
            value: value.0,
            weight,
          });
        }
        // A definition emits no code: the store that follows it
        // is the reader of its value.
        Insn::VarDef { .. } => {}
        Insn::Load {
          dst,
          src: LoadSource::Local(name),
          ty_id,
        } => {
          let local = scratch.local(*name);

          scratch.locals[local as usize].see(*ty_id);
          scratch.loads.push(Access {
            local,
            value: dst.0,
            weight,
          });
        }
        _ => {
          if let Some(result) = word_result(insn)
            && extends(insn)
          {
            self.unextended.insert(result);
          }

          if !reads_low_words(insn) {
            zo_liveness::visit_uses(insn, |value| {
              scratch.whole.insert(value.0);
            });
          }
        }
      }
    }

    // A parameter is also read through `LoadSource::Param`, which
    // names no local, and its first value comes from the caller.
    if let Some(Insn::FunDef { params, .. }) = body.insns.first() {
      for (name, _) in params {
        if let Some(&local) = scratch.index.get(name) {
          scratch.locals[local as usize].width = Width::Mixed;
        }
      }
    }
  }

  /// Decides which locals are lazy, and completes `whole` with
  /// the values stored to the others.
  fn settle(&mut self, is_reactive: impl Fn(Symbol) -> bool) {
    let Scratch {
      locals,
      stores,
      loads,
      whole,
      load_of,
      pending,
      ..
    } = &mut self.scratch;

    for local in locals.iter_mut() {
      local.is_lazy =
        matches!(local.width, Width::Word(_)) && !is_reactive(local.name);
    }

    stores.sort_unstable_by_key(|store| store.local);

    for (position, store) in stores.iter().enumerate() {
      let local = &mut locals[store.local as usize];

      if local.stores.is_empty() {
        local.stores = position..position;
      }

      local.stores.end = position + 1;

      if !local.is_lazy {
        whole.insert(store.value);
      }
    }

    for (position, load) in loads.iter().enumerate() {
      let local = &mut locals[load.local as usize];

      if !local.is_lazy {
        continue;
      }

      load_of.insert(load.value, position as u32);

      if whole.contains(&load.value) {
        local.load_cost += load.weight;
      }
    }

    for store in stores.iter() {
      let local = &mut locals[store.local as usize];

      if local.is_lazy
        && self.unextended.contains(&store.value)
        && !whole.contains(&store.value)
      {
        local.extension_cost += store.weight;
      }
    }

    pending.extend(
      (0..locals.len() as u32).filter(|&local| locals[local as usize].is_lazy),
    );

    // A local that stops being lazy reads its stored values
    // whole. A stored value that is a load of another lazy local
    // then costs that local one more extension, which can tip it
    // too. Each value joins `whole` once, so this ends.
    while let Some(position) = pending.pop() {
      let local = &mut locals[position as usize];

      if !local.is_lazy || local.load_cost < local.extension_cost {
        continue;
      }

      local.is_lazy = false;

      for store in &stores[local.stores.clone()] {
        if whole.insert(store.value)
          && let Some(&load) = load_of.get(&store.value)
        {
          let Access { local, weight, .. } = loads[load as usize];

          locals[local as usize].load_cost += weight;
          pending.push(local);
        }
      }
    }
  }
}

/// The result of `insn` when it is one of the five operations on
/// a 32-bit integer whose result can leave the type.
fn word_result(insn: &Insn) -> Option<u32> {
  match insn {
    Insn::BinOp {
      dst,
      op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Shl,
      ty_id,
      ..
    }
    | Insn::UnOp {
      dst,
      op: UnOp::Neg,
      ty_id,
      ..
    } if NarrowInt::is_word(ty_id.0) => Some(dst.0),
    _ => None,
  }
}

/// Whether `insn` reads the low 32 bits of its operands alone:
/// one of the five operations, whose low result bits depend on
/// the low operand bits only, or a compare, which the code
/// generator emits at 32 bits.
fn reads_low_words(insn: &Insn) -> bool {
  match insn {
    Insn::BinOp { op, ty_id, .. } => {
      NarrowInt::is_word(ty_id.0)
        && matches!(
          op,
          BinOp::Add
            | BinOp::Sub
            | BinOp::Mul
            | BinOp::Shl
            | BinOp::Lt
            | BinOp::Lte
            | BinOp::Gt
            | BinOp::Gte
            | BinOp::Eq
            | BinOp::Neq
        )
    }
    Insn::UnOp {
      op: UnOp::Neg,
      ty_id,
      ..
    } => NarrowInt::is_word(ty_id.0),
    _ => false,
  }
}
