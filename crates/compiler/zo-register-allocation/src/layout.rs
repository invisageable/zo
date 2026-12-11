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
  /// Copy the blocks the live variant of an enum points to. The
  /// steps before this one copy the enum's own block.
  ///
  /// Which words of an enum are addresses depends on its tag, so
  /// the copy reads the tag and runs the steps of that variant.
  Variants {
    /// Word offsets to follow, from the address of the aggregate,
    /// to load the tag.
    tag_path: Vec<u32>,
    /// Word of the destination that holds the tag: the first word
    /// of the enum's block there.
    tag_word: u32,
    /// The variants that point to a block.
    cases: Vec<VariantSteps>,
  },
}

/// The steps that copy the blocks of one variant of an enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantSteps {
  /// Tag of the variant.
  pub discriminant: u32,
  /// The copy of its blocks, in order. Each lands after the
  /// enum's block, in room every variant shares.
  pub steps: Vec<CopyStep>,
}

/// An aggregate laid out as contiguous words: its own words first,
/// then the block of each nested aggregate, depth first.
///
/// The blocks under a block follow it without a gap. An enum is
/// followed by room for the blocks of its widest variant, so a
/// copy over an enum in place finds that room at a known offset.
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
  /// An enum: its tag, then the payload words of one variant.
  Enum(Vec<Variant>),
}

/// One variant of an enum: its tag and the type of each payload
/// word.
struct Variant {
  /// Tag stored for this variant.
  discriminant: u32,
  /// Type of each payload word, in payload order.
  payload: Vec<TyId>,
}

/// Words of an enum block that come before its payload: the tag.
const ENUM_TAG_WORDS: u32 = 1;

impl Shape {
  /// Words of the block itself, without the blocks its words
  /// point to.
  fn words(&self) -> u32 {
    match self {
      Self::Words(words) => words.len() as u32,
      Self::Array { len, .. } => ARRAY_HEADER_WORDS + len,
      Self::Enum(variants) => enum_words(variants),
    }
  }
}

/// Words of the block of an enum of `variants`: the tag and the
/// payload of the widest variant. Every variant gets that width,
/// so a copy reads the same words whatever the tag.
fn enum_words(variants: &[Variant]) -> u32 {
  let widest = variants
    .iter()
    .map(|variant| variant.payload.len() as u32)
    .max()
    .unwrap_or(0);

  ENUM_TAG_WORDS + widest
}

/// The type of each word of the block a value of type `ty_id`
/// points to. `None` for a type that is one word.
///
/// Only a struct and a tuple are listed word by word. A fixed
/// array is planned by [`aggregate_layout`] from its length and an
/// enum from its variants.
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

  types.layout(types.shape(ty_id))
}

/// The layout of the value a call returns with type `ty_id`.
///
/// A generic enum declares `$T` for a payload, one word as far as
/// the type tables know, and the callee is the one that knows it
/// builds a block there. `payloads` carries the types the callee
/// builds, indexed by tag, and each replaces the declared type of
/// its payload word. Any other type is laid out as declared.
pub fn return_layout(
  ty_id: TyId,
  payloads: Option<&[EnumVariantStructFields]>,
  tys: &[Ty],
  ty_table: &TyTable,
) -> AggregateLayout {
  let types = Types { tys, ty_table };
  let mut shape = types.shape(ty_id);

  if let Some(Shape::Enum(variants)) = &mut shape {
    for variant in variants {
      let built =
        payloads.and_then(|all| all.get(variant.discriminant as usize));

      for &(word, built_ty) in built.into_iter().flatten() {
        if let Some(payload_ty) = variant.payload.get_mut(word as usize) {
          *payload_ty = built_ty;
        }
      }
    }
  }

  types.layout(shape)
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
    match resolve_ty(self.tys, ty_id) {
      Ty::Array(array_id) => {
        let array = self.ty_table.array(array_id)?;

        Some(Shape::Array {
          elem_ty: array.elem_ty,
          len: array.size?,
        })
      }
      Ty::Enum(enum_id) => {
        let enum_ty = self.ty_table.enum_ty(enum_id)?;

        let variants = self
          .ty_table
          .enum_variants(enum_ty)
          .iter()
          .map(|variant| Variant {
            discriminant: variant.discriminant,
            payload: self.ty_table.variant_fields(variant).to_vec(),
          })
          .collect();

        Some(Shape::Enum(variants))
      }
      _ => block_word_tys(ty_id, self.tys, self.ty_table).map(Shape::Words),
    }
  }

  /// The layout of a value whose block is `shape`. A value that is
  /// one word is a single leaf.
  fn layout(self, shape: Option<Shape>) -> AggregateLayout {
    let mut layout = AggregateLayout {
      steps: Vec::new(),
      words: shape.as_ref().map_or(1, Shape::words),
    };

    self.plan(shape, Block::default(), &mut layout);

    layout
  }

  /// Add to `layout` the steps that copy a value into `block`.
  /// `shape` is what the value's block is made of, `None` for a
  /// value that is one word.
  fn plan(
    self,
    shape: Option<Shape>,
    block: Block,
    layout: &mut AggregateLayout,
  ) {
    match shape {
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
        } else {
          Self::plan_plain_words(&block, words, layout);
        }
      }
      Some(Shape::Enum(variants)) => {
        // The payload words are copied as they are first. The
        // ones of the live variant that hold an address are then
        // pointed at a copy of their block.
        Self::plan_plain_words(&block, enum_words(&variants), layout);

        // Only one variant is live, so every variant lays its
        // blocks out from the same word.
        let room = layout.words;
        let mut cases = Vec::new();

        for variant in variants {
          let mut case = AggregateLayout {
            steps: Vec::new(),
            words: room,
          };

          for (index, &ty_id) in variant.payload.iter().enumerate() {
            let word = BlockWord {
              ty_id,
              index: ENUM_TAG_WORDS + index as u32,
            };

            if let Some(shape) = self.shape(ty_id) {
              self.plan_nested(word, shape, &block, &mut case);
            }
          }

          layout.words = layout.words.max(case.words);

          if !case.steps.is_empty() {
            cases.push(VariantSteps {
              discriminant: variant.discriminant,
              steps: case.steps,
            });
          }
        }

        if !cases.is_empty() {
          layout.steps.push(CopyStep::Variants {
            tag_path: [block.path.as_slice(), &[0]].concat(),
            tag_word: block.word,
            cases,
          });
        }
      }
    }
  }

  /// Add to `layout` the steps that copy the `words` words of
  /// `block`, none of which is an address the copy follows.
  fn plan_plain_words(block: &Block, words: u32, layout: &mut AggregateLayout) {
    if words >= RUN_MIN_WORDS {
      layout.steps.push(CopyStep::Run {
        path: block.path.clone(),
        dst_word: block.word,
        words,
      });

      return;
    }

    for index in 0..words {
      layout.steps.push(CopyStep::Leaf {
        path: [block.path.as_slice(), &[index]].concat(),
        dst_word: block.word + index,
      });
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
    match self.shape(word.ty_id) {
      Some(shape) => self.plan_nested(word, shape, block, layout),
      None => layout.steps.push(CopyStep::Leaf {
        path: [block.path.as_slice(), &[word.index]].concat(),
        dst_word: block.word + word.index,
      }),
    }
  }

  /// Add to `layout` the steps that copy the block of `shape` the
  /// word `word` of `block` points to: the block goes after the
  /// words planned so far, and the word is pointed at it.
  fn plan_nested(
    self,
    word: BlockWord,
    shape: Shape,
    block: &Block,
    layout: &mut AggregateLayout,
  ) {
    let block_word = layout.words;

    layout.words += shape.words();
    layout.steps.push(CopyStep::Nested {
      field_word: block.word + word.index,
      block_word,
    });

    let nested = Block {
      word: block_word,
      path: [block.path.as_slice(), &[word.index]].concat(),
    };

    self.plan(Some(shape), nested, layout);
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
      Shape::Enum(variants) => {
        let mut widest = 0;

        for variant in variants {
          let mut nested = 0;

          for &payload_ty in &variant.payload {
            nested += self.nested_words(payload_ty)?;
          }

          widest = widest.max(nested);
        }

        total += widest;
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
    Ty::Struct(_) | Ty::Tuple(_) | Ty::Enum(_) => {
      types.deep_words(&types.shape(ty_id)?)
    }
    Ty::Array(_) => match types.shape(ty_id) {
      Some(shape) => types.deep_words(&shape),
      None => Some(1),
    },
    _ => Some(1),
  }
}

/// Words of the block of an enum value: one for the tag and one
/// for each payload word of the variant that has the most.
///
/// `None` when `ty_id` is not an enum the type table knows.
pub fn enum_block_words(
  ty_id: TyId,
  tys: &[Ty],
  ty_table: &TyTable,
) -> Option<u32> {
  match (Types { tys, ty_table }).shape(ty_id)? {
    Shape::Enum(variants) => Some(enum_words(&variants)),
    Shape::Words(_) | Shape::Array { .. } => None,
  }
}

/// Words the frame gives to the block an enum construct builds,
/// for a variant of `payload_words` payload words.
///
/// With type tables it is the enum's block and, after it, room
/// for the blocks of its widest variant. A store that copies
/// another value of the enum over this one in place lays the
/// blocks of that value out in the room. The frame budget and the
/// code generator both ask here, so they agree on one number.
///
/// Without type tables it is the width of the variant itself.
pub fn enum_construct_words(
  ty_id: TyId,
  payload_words: u32,
  type_view: Option<(&[Ty], &TyTable)>,
) -> u32 {
  let own_words = ENUM_TAG_WORDS + payload_words;

  type_view
    .and_then(|(tys, ty_table)| aggregate_words(ty_id, tys, ty_table))
    .map_or(own_words, |enum_words| enum_words.max(own_words))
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
/// a copy has to bring along: a struct, a tuple, a fixed array or
/// an enum.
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
