//! Which operands a binding or a construct copies.
//!
//! A struct, a tuple, a fixed array and an enum are values, and
//! each is the address of a block in a frame. Binding one to a name, or putting
//! one in another aggregate, has to give the new owner its own
//! block: storing the address would make two owners share one.
//!
//! One case needs no copy. A value a construct or a call has just
//! produced, and that nothing else reads, has no other owner: the
//! new owner takes its block.
//!
//! The plan is made here, with the frame budget, and the code
//! generator emits from it, so the two agree on every block.

use crate::layout::{
  aggregate_layout, array_elem_ty, block_word_tys, has_nested_blocks,
  is_block_ty,
};
use crate::{FnKey, record_value_ty, resolve_ty};

use zo_sir::Insn;
use zo_ty::{Ty, TyId, TyTable};
use zo_value::ValueId;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

/// Operand position of the value a `Store` binds.
pub const STORE_OPERAND: u32 = 0;

/// Operand position of the value an `ArrayPush` appends.
pub const PUSH_OPERAND: u32 = 0;

/// Operand position of the value a `ChannelSend` sends.
pub const SEND_OPERAND: u32 = 0;

/// One operand that is copied before its owner takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperandCopy {
  /// Type the operand is copied as.
  pub ty_id: TyId,
  /// Whether the copy goes through a second block first.
  ///
  /// A construct in a loop may read the blocks it wrote on the
  /// previous turn: `pair = (pair.1, pair.0)`. Copying the first
  /// operand in place would overwrite the block the second one is
  /// about to read, so every operand is read into a staging block
  /// before any of them is written.
  pub staged: bool,
  /// Whether the operand is copied into a block of the frame.
  ///
  /// `false` for a value with no block under it that its
  /// instruction boxes on the heap: the box copies it from where
  /// it is, and the plan only tells the code generator its type.
  pub in_frame: bool,
}

/// The operands a function copies, keyed by the index of the
/// instruction in the whole program and the position of the
/// operand in it.
pub type OperandCopies = HashMap<(usize, u32), OperandCopy>;

/// One function and the tables its copies are planned from.
pub struct CopyScope<'a> {
  /// Whole-program instructions.
  pub insns: &'a [Insn],
  /// Index of the first instruction of the function.
  pub start: usize,
  /// Index one past its last instruction.
  pub end: usize,
  /// Every type, and the fields of structs, tuples and arrays.
  pub type_view: (&'a [Ty], &'a TyTable),
  /// Functions whose result the caller copies into its own frame.
  pub struct_return_fns: &'a HashMap<FnKey, u32>,
}

/// An operand that holds an aggregate, before the plan knows
/// whether it has another owner.
struct Candidate {
  /// Index of the instruction that takes the operand.
  insn: usize,
  /// Position of the operand in that instruction.
  position: u32,
  /// The operand.
  value: ValueId,
  /// Type to copy it as. `None` for an enum payload, whose
  /// declared type may be a generic parameter: its type is the
  /// one of the instruction that produced the value.
  ty_id: Option<TyId>,
  /// Whether the instruction boxes the operand on the heap.
  ///
  /// A box is one run of bytes, so a value with blocks under it
  /// is laid out in the frame first, whoever owns it. A value
  /// with none is boxed from where it is.
  ///
  /// What a `[]T` holds outlives the frame and the turn of a loop,
  /// so every element is boxed by the instruction that puts it
  /// there. An index store then copies into the element's box.
  boxed: bool,
}

/// Adds to `copies` the operands the function of `scope` copies.
/// Returns the words its frame reserves for them.
pub fn plan_operand_copies(
  scope: &CopyScope<'_>,
  copies: &mut OperandCopies,
) -> u32 {
  let candidates = scope.candidates();

  // Most functions bind and build no aggregate. They stop here,
  // before the passes below walk the function again.
  if candidates.is_empty() {
    return 0;
  }

  let (tys, ty_table) = scope.type_view;
  let values = scope.values();
  let mut planned: Vec<Planned> = Vec::new();

  for candidate in candidates {
    if !candidate.boxed && values.is_sole_owner(candidate.value) {
      continue;
    }

    let Some(ty_id) = candidate
      .ty_id
      .or_else(|| values.types.get(&candidate.value.0).copied())
    else {
      continue;
    };

    if !is_block_ty(ty_id, tys, ty_table) {
      continue;
    }

    planned.push(Planned {
      insn: candidate.insn,
      position: candidate.position,
      ty_id,
      boxed: candidate.boxed,
    });
  }

  let loops = scope.loops();
  let mut words = 0;

  for operand in &planned {
    let Planned {
      insn,
      position,
      ty_id,
      boxed,
    } = *operand;

    // A box is a fresh block on each turn, so nothing reads the
    // frame copy it was made from: only a construct that keeps
    // its frame blocks is staged.
    let kept = planned
      .iter()
      .filter(|other| other.insn == insn && !other.boxed)
      .count();

    let staged = !boxed
      && kept > 1
      && loops.iter().any(|&(from, to)| from <= insn && insn <= to);

    let in_frame = !boxed || has_nested_blocks(ty_id, tys, ty_table);

    if in_frame {
      let block = aggregate_layout(ty_id, tys, ty_table).words;

      // One word beside the blocks parks the address of an
      // operand that has no register while it is copied.
      words += 1 + if staged { 2 * block } else { block };
    }

    let copy = OperandCopy {
      ty_id,
      staged,
      in_frame,
    };

    copies.insert((insn, position), copy);
  }

  words
}

/// An operand the plan has decided to copy.
#[derive(Clone, Copy)]
struct Planned {
  /// Index of the instruction that takes the operand.
  insn: usize,
  /// Position of the operand in that instruction.
  position: u32,
  /// Type the operand is copied as.
  ty_id: TyId,
  /// Whether the instruction boxes the operand on the heap.
  boxed: bool,
}

/// What the plan knows about the values of a function.
struct Values {
  /// Number of instructions that read each value.
  uses: HashMap<u32, u32>,
  /// Values a construct or a copying call produced.
  produced: HashSet<u32>,
  /// Type of each value, from the instruction that produced it.
  types: HashMap<u32, TyId>,
}

impl Values {
  /// Whether the block of `value` has no owner but the operand
  /// that reads it: the value was built for it and nothing else
  /// reads it.
  fn is_sole_owner(&self, value: ValueId) -> bool {
    self.produced.contains(&value.0)
      && self.uses.get(&value.0).copied() == Some(1)
  }
}

impl CopyScope<'_> {
  /// The instructions of the function, with their index in the
  /// whole program.
  fn body(&self) -> impl Iterator<Item = (usize, &Insn)> {
    (self.start..self.end).map(|index| (index, &self.insns[index]))
  }

  /// Every operand of the function that may hold an aggregate.
  fn candidates(&self) -> Vec<Candidate> {
    let (tys, ty_table) = self.type_view;
    let mut candidates = Vec::new();

    for (insn, instruction) in self.body() {
      match instruction {
        // A `[N]T` variable already owns a block in the frame,
        // and its store copies into it.
        Insn::Store { value, ty_id, .. }
          if !matches!(resolve_ty(tys, *ty_id), Ty::Array(_))
            && is_block_ty(*ty_id, tys, ty_table) =>
        {
          candidates.push(Candidate {
            insn,
            position: STORE_OPERAND,
            value: *value,
            ty_id: Some(*ty_id),
            boxed: false,
          });
        }
        Insn::StructConstruct { fields, ty_id, .. }
        | Insn::TupleLiteral {
          elements: fields,
          ty_id,
          ..
        } => {
          let Some(word_tys) = block_word_tys(*ty_id, tys, ty_table) else {
            continue;
          };

          for (position, (value, word_ty)) in
            fields.iter().zip(word_tys).enumerate()
          {
            if is_block_ty(word_ty, tys, ty_table) {
              candidates.push(Candidate {
                insn,
                position: position as u32,
                value: *value,
                ty_id: Some(word_ty),
                boxed: false,
              });
            }
          }
        }
        Insn::ArrayLiteral {
          elements, ty_id, ..
        } => {
          let Some((elem_ty, len)) = array_elem_ty(*ty_id, tys, ty_table)
          else {
            continue;
          };

          // In a generic function the declared element type is
          // still the type parameter. The type is then the one of
          // the instruction that produced each element.
          let declared = is_block_ty(elem_ty, tys, ty_table).then_some(elem_ty);

          for (position, value) in elements.iter().enumerate() {
            candidates.push(Candidate {
              insn,
              position: position as u32,
              value: *value,
              ty_id: declared,
              boxed: len.is_none(),
            });
          }
        }
        Insn::EnumConstruct { fields, .. } => {
          for (position, value) in fields.iter().enumerate() {
            candidates.push(Candidate {
              insn,
              position: position as u32,
              value: *value,
              ty_id: None,
              boxed: false,
            });
          }
        }
        // A task outlives the turn of the loop that spawns it, so
        // an aggregate argument is boxed for it.
        Insn::TaskSpawn { args, .. } => {
          for (position, value) in args.iter().enumerate() {
            candidates.push(Candidate {
              insn,
              position: position as u32,
              value: *value,
              ty_id: None,
              boxed: true,
            });
          }
        }
        Insn::ArrayPush { value, .. } => {
          candidates.push(Candidate {
            insn,
            position: PUSH_OPERAND,
            value: *value,
            ty_id: None,
            boxed: true,
          });
        }
        // A closure is called after the frame that made it is
        // gone, and it reads what it captured as it was then.
        Insn::MakeClosure { captures, .. } => {
          for (position, value) in captures.iter().enumerate() {
            candidates.push(Candidate {
              insn,
              position: position as u32,
              value: *value,
              ty_id: None,
              boxed: true,
            });
          }
        }
        // The receiver reads the value in another task, after the
        // sender's frame has moved on.
        Insn::ChannelSend { value, .. } => {
          candidates.push(Candidate {
            insn,
            position: SEND_OPERAND,
            value: *value,
            ty_id: None,
            boxed: true,
          });
        }
        _ => {}
      }
    }

    candidates
  }

  /// Reads, producers and types of the values of the function.
  fn values(&self) -> Values {
    let mut values = Values {
      uses: HashMap::default(),
      produced: HashSet::default(),
      types: HashMap::default(),
    };

    for (_, instruction) in self.body() {
      record_value_ty(instruction, &mut values.types);

      match instruction {
        // A definition names the value its `Store` binds. It
        // emits no code and owns nothing.
        Insn::VarDef { .. } => continue,
        Insn::StructConstruct { dst, .. }
        | Insn::TupleLiteral { dst, .. }
        | Insn::ArrayLiteral { dst, .. }
        | Insn::EnumConstruct { dst, .. } => {
          values.produced.insert(dst.0);
        }
        Insn::Call {
          dst,
          name,
          callee_pack,
          ..
        } if self.struct_return_fns.contains_key(&(*name, *callee_pack)) => {
          values.produced.insert(dst.0);
        }
        _ => {}
      }

      zo_liveness::visit_uses(instruction, |value| {
        *values.uses.entry(value.0).or_default() += 1;
      });
    }

    values
  }

  /// The loops of the function: for each branch that goes back,
  /// the index of its label and its own index.
  fn loops(&self) -> Vec<(usize, usize)> {
    let mut labels: HashMap<u32, usize> = HashMap::default();
    let mut loops = Vec::new();

    for (insn, instruction) in self.body() {
      match instruction {
        Insn::Label { id } => {
          labels.insert(*id, insn);
        }
        Insn::Jump { target } | Insn::BranchIfNot { target, .. } => {
          // A label not seen yet is ahead: a forward branch.
          if let Some(&label) = labels.get(target) {
            loops.push((label, insn));
          }
        }
        _ => {}
      }
    }

    loops
  }
}
