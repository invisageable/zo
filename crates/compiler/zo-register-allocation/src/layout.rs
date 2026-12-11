//! How an aggregate value is laid out when it is copied.
//!
//! An aggregate value is the address of a block of 8-byte words,
//! and an aggregate inside it is the address of another block. A
//! copy that leaves a frame has to bring every block along. The
//! frame budget and the code that emits the copy both read the
//! layout from here, so the two cannot disagree about its size.

use crate::{EnumVariantStructFields, resolve_ty};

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
  /// Copy a whole block of plain words, in a loop.
  Run {
    /// Word offsets to follow, from the address of the aggregate,
    /// to load the address of the block. Empty when the aggregate
    /// is the block.
    path: Vec<u32>,
    /// Word of the destination that receives the first word.
    dst_word: u32,
    /// Number of words in the block.
    words: u32,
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

/// Words of a fixed-array block that come before its elements:
/// the length, then the capacity.
const ARRAY_HEADER_WORDS: u32 = 2;

/// Fewest words a [`CopyStep::Run`] is planned for. A shorter
/// block is copied one [`CopyStep::Leaf`] at a time: a load and a
/// store per word take fewer instructions than setting up a loop
/// and need no register for its counter.
pub const RUN_MIN_WORDS: u32 = 9;

/// A block of the destination being planned.
#[derive(Default)]
struct Block {
  /// First word of the block in the destination.
  word: u32,
  /// Word offsets that lead from the root aggregate to this block.
  path: Vec<u32>,
}

/// One word of a block being planned.
#[derive(Clone, Copy)]
struct BlockWord {
  /// Type of the value the word holds.
  ty_id: TyId,
  /// Position of the word in its block.
  index: u32,
}

/// What the block of an aggregate value is made of.
enum Shape {
  /// One word per type: the fields of a struct or the elements of
  /// a tuple.
  Words(Vec<TyId>),
  /// A fixed array: its header, then `len` words of one type.
  Array {
    /// Type of each element.
    elem_ty: TyId,
    /// Number of elements.
    len: u32,
  },
}

impl Shape {
  /// Words of the block itself, without the blocks its words
  /// point to.
  fn words(&self) -> u32 {
    match self {
      Self::Words(words) => words.len() as u32,
      Self::Array { len, .. } => ARRAY_HEADER_WORDS + len,
    }
  }
}

/// The type of each word of the block a value of type `ty_id`
/// points to. `None` for a type that is one word.
///
/// Only a struct and a tuple are listed word by word. A fixed
/// array is planned by [`aggregate_layout`] from its length, and an
/// enum is one word: the field holds the address of its block and
/// a copy shares it.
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
  let types = Types { tys, ty_table };

  let mut layout = AggregateLayout {
    steps: Vec::new(),
    words: types.shape(ty_id).map_or(1, |shape| shape.words()),
  };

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
  /// What the block of a value of type `ty_id` is made of. `None`
  /// for a type that is one word, a `[]T` included: its buffer is
  /// on the heap and every copy shares it.
  fn shape(self, ty_id: TyId) -> Option<Shape> {
    if let Ty::Array(array_id) = resolve_ty(self.tys, ty_id) {
      let array = self.ty_table.array(array_id)?;

      return Some(Shape::Array {
        elem_ty: array.elem_ty,
        len: array.size?,
      });
    }

    block_word_tys(ty_id, self.tys, self.ty_table).map(Shape::Words)
  }

  /// Add to `layout` the steps that copy a value of type `ty_id`
  /// into `block`.
  fn plan(self, ty_id: TyId, block: Block, layout: &mut AggregateLayout) {
    match self.shape(ty_id) {
      None => layout.steps.push(CopyStep::Leaf {
        path: [block.path.as_slice(), &[0]].concat(),
        dst_word: block.word,
      }),
      Some(Shape::Words(words)) => {
        for (index, &ty_id) in words.iter().enumerate() {
          let index = index as u32;

          self.plan_word(BlockWord { ty_id, index }, &block, layout);
        }
      }
      Some(Shape::Array { elem_ty, len }) => {
        let words = ARRAY_HEADER_WORDS + len;

        // Elements that are aggregates are addresses of other
        // blocks, so each one is planned on its own.
        if self.shape(elem_ty).is_some() {
          for index in 0..ARRAY_HEADER_WORDS {
            layout.steps.push(CopyStep::Leaf {
              path: [block.path.as_slice(), &[index]].concat(),
              dst_word: block.word + index,
            });
          }

          for element in 0..len {
            let word = BlockWord {
              ty_id: elem_ty,
              index: ARRAY_HEADER_WORDS + element,
            };

            self.plan_word(word, &block, layout);
          }
        } else if words >= RUN_MIN_WORDS {
          layout.steps.push(CopyStep::Run {
            path: block.path,
            dst_word: block.word,
            words,
          });
        } else {
          for index in 0..words {
            layout.steps.push(CopyStep::Leaf {
              path: [block.path.as_slice(), &[index]].concat(),
              dst_word: block.word + index,
            });
          }
        }
      }
    }
  }

  /// Add to `layout` the steps that copy one word of `block`: the
  /// word itself, or the block it points to when its type is an
  /// aggregate.
  fn plan_word(
    self,
    word: BlockWord,
    block: &Block,
    layout: &mut AggregateLayout,
  ) {
    let path = [block.path.as_slice(), &[word.index]].concat();
    let field_word = block.word + word.index;

    match self.shape(word.ty_id) {
      Some(shape) => {
        let block_word = layout.words;

        layout.words += shape.words();
        layout.steps.push(CopyStep::Nested {
          field_word,
          block_word,
        });

        self.plan(
          word.ty_id,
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

  /// Words of the blocks a word of type `ty_id` points to. Zero
  /// for a type that is one word.
  fn nested_words(self, ty_id: TyId) -> Option<u32> {
    match self.shape(ty_id) {
      Some(_) => aggregate_words(ty_id, self.tys, self.ty_table),
      None => Some(0),
    }
  }

  /// Words of a block of `shape` and of every block under it.
  fn deep_words(self, shape: &Shape) -> Option<u32> {
    let mut total = shape.words();

    match shape {
      Shape::Words(words) => {
        for &word_ty in words {
          total += self.nested_words(word_ty)?;
        }
      }
      Shape::Array { elem_ty, len } => {
        total += len * self.nested_words(*elem_ty)?;
      }
    }

    Some(total)
  }
}

/// Words a frame reserves to hold a copy of a value of type
/// `ty_id`, nested blocks included. One for a type that is one
/// word. For a struct, a tuple or a fixed array it is the size of
/// [`aggregate_layout`].
///
/// `None` when the type table has no entry for the type; the
/// caller decides the fallback.
pub fn aggregate_words(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> Option<u32> {
  let types = Types { tys, ty_table };

  match resolve_ty(tys, ty_id) {
    Ty::Struct(_) | Ty::Tuple(_) => types.deep_words(&types.shape(ty_id)?),
    Ty::Array(_) => match types.shape(ty_id) {
      Some(shape) => types.deep_words(&shape),
      None => Some(1),
    },
    Ty::Enum(_) => EnumReturnLayout::new(ty_id, None, (tys, ty_table))
      .map(|layout| layout.words(tys, ty_table)),
    _ => Some(1),
  }
}

/// Words of the block of an enum value: one for the tag and one
/// for each payload word of the variant that has the most.
///
/// Every variant gets this width, so a copy reads the same
/// number of words without looking at the tag.
///
/// `None` when `ty_id` is not an enum the type table knows.
pub fn enum_block_words(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> Option<u32> {
  let Ty::Enum(enum_id) = resolve_ty(tys, ty_id) else {
    return None;
  };

  let enum_ty = ty_table.enum_ty(enum_id)?;

  let largest_payload = ty_table
    .enum_variants(enum_ty)
    .iter()
    .map(|variant| variant.field_count)
    .max()
    .unwrap_or(0);

  Some(1 + largest_payload)
}

/// Words the frame gives to the block an enum construct builds,
/// for a variant of `payload_words` payload words.
///
/// The width of the enum when the type tables know it, so that
/// the frame budget and the code generator agree on one number.
/// The width of the variant itself otherwise.
pub fn enum_construct_words(
  ty_id: TyId,
  payload_words: u32,
  type_view: Option<(&[Ty], &TyTable)>,
) -> u32 {
  let own_words = 1 + payload_words;

  type_view
    .and_then(|(tys, ty_table)| enum_block_words(ty_id, tys, ty_table))
    .map_or(own_words, |enum_words| enum_words.max(own_words))
}

/// One variant of an enum a call returns: its tag and the type of
/// each payload word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnedVariant {
  /// Tag the callee stores for this variant.
  pub discriminant: u32,
  /// Type of each payload word, in payload order.
  pub field_tys: Vec<TyId>,
}

/// An enum a call returns, as the caller copies it: the block of
/// the enum first, then room for the struct payloads of the one
/// live variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumReturnLayout {
  /// Every variant of the enum.
  pub variants: Vec<ReturnedVariant>,
}

impl EnumReturnLayout {
  /// Lays out the enum `ty_id` as a call returns it.
  ///
  /// A generic enum declares `$T` for a payload, and the callee
  /// is the one that knows it builds a struct there.
  /// `struct_fields` carries those struct types, indexed by tag,
  /// and each replaces the declared type of its payload word.
  ///
  /// `None` when `ty_id` is not an enum the type table knows.
  pub fn new(
    ty_id: TyId,
    struct_fields: Option<&[EnumVariantStructFields]>,
    type_view: (&[Ty], &TyTable),
  ) -> Option<Self> {
    let (tys, ty_table) = type_view;

    let Ty::Enum(enum_id) = resolve_ty(tys, ty_id) else {
      return None;
    };

    let enum_ty = ty_table.enum_ty(enum_id)?;

    let variants = ty_table
      .enum_variants(enum_ty)
      .iter()
      .map(|variant| {
        let mut field_tys = ty_table.variant_fields(variant).to_vec();

        let known = struct_fields
          .and_then(|fields| fields.get(variant.discriminant as usize));

        for &(field, struct_ty) in known.into_iter().flatten() {
          if let Some(field_ty) = field_tys.get_mut(field as usize) {
            *field_ty = struct_ty;
          }
        }

        ReturnedVariant {
          discriminant: variant.discriminant,
          field_tys,
        }
      })
      .collect();

    Some(Self { variants })
  }

  /// Words of the enum's own block: the tag and the payload of
  /// the variant that has the most words.
  pub fn block_words(&self) -> u32 {
    let largest_payload = self
      .variants
      .iter()
      .map(|variant| variant.field_tys.len() as u32)
      .max()
      .unwrap_or(0);

    1 + largest_payload
  }

  /// Words the struct payloads of `variant` take after the
  /// enum's block.
  pub fn nested_words(
    variant: &ReturnedVariant,
    tys: &[Ty],
    ty_table: &TyTable,
  ) -> u32 {
    variant
      .field_tys
      .iter()
      .filter(|&&field_ty| matches!(resolve_ty(tys, field_ty), Ty::Struct(_)))
      .map(|&field_ty| aggregate_words(field_ty, tys, ty_table).unwrap_or(1))
      .sum()
  }

  /// Words the caller's frame reserves for the copy. One variant
  /// is live at a time, so the variants share the room after the
  /// block and the widest one sizes it.
  pub fn words(&self, tys: &[Ty], ty_table: &TyTable) -> u32 {
    let most_nested = self
      .variants
      .iter()
      .map(|variant| Self::nested_words(variant, tys, ty_table))
      .max()
      .unwrap_or(0);

    self.block_words() + most_nested
  }
}

/// Number of elements of the fixed array type `ty_id`. `None` for
/// a `[]T`, whose buffer is on the heap, and for any other type.
pub fn fixed_array_len(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> Option<u32> {
  let Ty::Array(array_id) = resolve_ty(tys, ty_id) else {
    return None;
  };

  ty_table.array(array_id)?.size
}

/// Whether a value of type `ty_id` is the address of a block that
/// a copy has to bring along: a struct, a tuple or a fixed array.
pub fn is_block_ty(ty_id: TyId, tys: &[Ty], ty_table: &TyTable) -> bool {
  Types { tys, ty_table }.shape(ty_id).is_some()
}

/// Type of the elements of the array type `ty_id`, and its length
/// when the array is fixed. `None` for any other type.
pub fn array_elem_ty(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> Option<(TyId, Option<u32>)> {
  let Ty::Array(array_id) = resolve_ty(tys, ty_id) else {
    return None;
  };

  let array = ty_table.array(array_id)?;

  Some((array.elem_ty, array.size))
}

/// Whether a value of type `ty_id` is a block with other blocks
/// under it: a struct that holds a struct, a tuple or a fixed
/// array, for one. Its words are not contiguous until a copy lays
/// them out.
pub fn has_nested_blocks(ty_id: TyId, tys: &[Ty], ty_table: &TyTable) -> bool {
  let types = Types { tys, ty_table };

  types.shape(ty_id).is_some_and(|shape| {
    types
      .deep_words(&shape)
      .is_some_and(|deep| deep > shape.words())
  })
}
