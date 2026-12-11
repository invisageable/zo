//! How an aggregate value is laid out when it is copied.
//!
//! An aggregate value is the address of a block of 8-byte words,
//! and an aggregate inside it is the address of another block. A
//! copy that leaves a frame has to bring every block along. The
//! frame budget and the code that emits the copy both read the
//! layout from here, so the two cannot disagree about its size.

use crate::resolve_ty;

use zo_ty::{Ty, TyId, TyTable};

/// One step of copying an aggregate into contiguous words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyStep {
  /// Copy one word.
  Leaf {
    /// Word offset to follow at each level, from the address of
    /// the aggregate down to the word.
    path: Vec<u32>,
    /// Word of the destination that receives it.
    dst_word: u32,
  },
  /// Point the field of a nested aggregate at that aggregate's
  /// block inside the destination.
  Nested {
    /// Word of the destination that holds the field.
    field_word: u32,
    /// First word of the nested block in the destination.
    block_word: u32,
  },
}

/// An aggregate laid out as contiguous words: its own words first,
/// then the block of each nested aggregate, depth first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggregateLayout {
  /// The copy, in order. The `Leaf` steps alone describe a copy
  /// between two aggregates that each keep their own blocks.
  pub steps: Vec<CopyStep>,
  /// Size of the destination in words.
  pub words: u32,
}

/// A block of the destination being planned.
#[derive(Default)]
struct Block {
  /// First word of the block in the destination.
  word: u32,
  /// Word offsets that lead from the root aggregate to this block.
  path: Vec<u32>,
}

/// The type of each word of the block a value of type `ty_id`
/// points to. `None` for a type that is one word.
///
/// A fixed array and an enum are one word here: the field holds
/// the address of their block and a copy shares it.
pub fn block_word_tys(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> Option<Vec<TyId>> {
  match resolve_ty(tys, ty_id) {
    Ty::Struct(struct_id) => {
      let struct_ty = ty_table.struct_ty(struct_id)?;

      Some(
        ty_table
          .struct_fields(struct_ty)
          .iter()
          .map(|field| field.ty_id)
          .collect(),
      )
    }
    Ty::Tuple(tuple_id) => {
      let tuple_ty = ty_table.tuple(tuple_id)?;

      Some(ty_table.tuple_elems(tuple_ty).to_vec())
    }
    _ => None,
  }
}

/// The layout of a value of type `ty_id`. A type that is one word
/// is a single leaf.
pub fn aggregate_layout(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> AggregateLayout {
  let top_level =
    block_word_tys(ty_id, tys, ty_table).map_or(1, |words| words.len());

  let mut layout = AggregateLayout {
    steps: Vec::new(),
    words: top_level as u32,
  };

  let types = Types { tys, ty_table };

  types.plan(ty_id, Block::default(), &mut layout);

  layout
}

/// The type tables a layout is planned from.
#[derive(Clone, Copy)]
struct Types<'a> {
  /// Every type, indexed by `TyId`.
  tys: &'a [Ty],
  /// The fields of structs and the elements of tuples.
  ty_table: &'a TyTable,
}

impl Types<'_> {
  /// Add to `layout` the steps that copy a value of type `ty_id`
  /// into `block`.
  fn plan(self, ty_id: TyId, block: Block, layout: &mut AggregateLayout) {
    let Some(words) = block_word_tys(ty_id, self.tys, self.ty_table) else {
      layout.steps.push(CopyStep::Leaf {
        path: [block.path.as_slice(), &[0]].concat(),
        dst_word: block.word,
      });

      return;
    };

    for (index, word_ty) in words.iter().enumerate() {
      let index = index as u32;
      let path = [block.path.as_slice(), &[index]].concat();
      let field_word = block.word + index;

      match block_word_tys(*word_ty, self.tys, self.ty_table) {
        Some(inner_words) => {
          let block_word = layout.words;

          layout.words += inner_words.len() as u32;
          layout.steps.push(CopyStep::Nested {
            field_word,
            block_word,
          });

          self.plan(
            *word_ty,
            Block {
              word: block_word,
              path,
            },
            layout,
          );
        }
        None => layout.steps.push(CopyStep::Leaf {
          path,
          dst_word: field_word,
        }),
      }
    }
  }
}

/// Words a frame reserves to hold a copy of a value of type
/// `ty_id`, nested blocks included. One for a type that is one
/// word. For a struct or a tuple it is the size of
/// [`aggregate_layout`].
///
/// `None` when the type table has no entry for the type; the
/// caller decides the fallback.
pub fn aggregate_words(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> Option<u32> {
  match resolve_ty(tys, ty_id) {
    Ty::Struct(_) | Ty::Tuple(_) => {
      let words = block_word_tys(ty_id, tys, ty_table)?;
      let mut total = words.len() as u32;

      for word_ty in words {
        if block_word_tys(word_ty, tys, ty_table).is_some() {
          total += aggregate_words(word_ty, tys, ty_table)?;
        }
      }

      Some(total)
    }
    Ty::Enum(enum_id) => {
      // An enum returned from a call is `[tag][payload…]`, wide
      // enough for its largest variant. The payload words of a
      // variant may point at aggregates in the callee's frame, so
      // the caller also needs room to copy those. Variants share
      // the payload words and only one is live, so the room is
      // the most any single variant asks for.
      let enum_ty = ty_table.enum_ty(enum_id)?;
      let variants = ty_table.enum_variants(enum_ty);

      let largest_payload = variants
        .iter()
        .map(|variant| variant.field_count)
        .max()
        .unwrap_or(0);

      let mut most_nested = 0;

      for variant in variants {
        let mut nested = 0;

        for &field_ty in ty_table.variant_fields(variant) {
          if matches!(resolve_ty(tys, field_ty), Ty::Struct(_)) {
            nested += aggregate_words(field_ty, tys, ty_table).unwrap_or(1);
          }
        }

        most_nested = most_nested.max(nested);
      }

      Some(1 + largest_payload + most_nested)
    }
    _ => Some(1),
  }
}
