//! Copies of aggregate values.
//!
//! A struct, a tuple, a fixed array and an enum are each the
//! address of a block of 8-byte words in a stack slot. A function
//! returns such an address, and the slot is in the frame it just
//! left: the caller copies the value into a slot of its own before
//! anything else runs.
//!
//! The copy is emitted inline, with loads and stores only. A call
//! (to `memcpy`, for one) would push its own frame over the very
//! words being read.

use crate::context::{AGG_ALIGN_SHIFT, AGG_SLOT_SIZE, TCtx};

use zo_ty::{Ty, TyId, TyTable};

use cranelift::codegen::ir::condcodes::IntCC;
use cranelift::codegen::ir::{self, InstBuilder, MemFlagsData};
use cranelift::frontend::FunctionBuilder;
use cranelift::prelude::{StackSlotData, StackSlotKind};

/// Words of an array block that come before its elements: the
/// length.
const ARRAY_HEADER_WORDS: u32 = 1;

/// Words of an enum block that come before its payload: the tag.
const ENUM_TAG_WORDS: u32 = 1;

/// Most words a copy moves with one load and one store each. A
/// larger block is copied by a loop.
const UNROLLED_WORDS: u32 = 16;

/// The type tables an aggregate is read from.
#[derive(Clone, Copy)]
pub(crate) struct Types<'a> {
  /// Every type, indexed by `TyId`.
  pub(crate) tys: &'a [Ty],
  /// The fields of structs, the elements of tuples and arrays,
  /// the variants of enums.
  pub(crate) table: &'a TyTable,
}

/// One variant of an enum: its tag and the type of each payload
/// word.
struct Variant {
  /// Tag stored for this variant.
  discriminant: u32,
  /// Type of each payload word, in payload order.
  payload: Vec<TyId>,
}

/// What the block of an aggregate value is made of.
enum Shape {
  /// One word per type: the fields of a struct or the elements of
  /// a tuple.
  Words(Vec<TyId>),
  /// A fixed array: its length, then `len` words of one type.
  Array {
    /// Type of each element.
    elem_ty: TyId,
    /// Number of elements.
    len: u32,
  },
  /// An enum: its tag, then the payload words of one variant.
  Enum(Vec<Variant>),
}

impl Shape {
  /// Words of the block itself, without the blocks its words
  /// point to.
  fn words(&self) -> u32 {
    match self {
      Self::Words(words) => words.len() as u32,
      Self::Array { len, .. } => ARRAY_HEADER_WORDS + len,
      Self::Enum(variants) => {
        let widest = variants
          .iter()
          .map(|variant| variant.payload.len() as u32)
          .max()
          .unwrap_or(0);

        ENUM_TAG_WORDS + widest
      }
    }
  }
}

impl Types<'_> {
  /// What the block of a value of type `ty_id` is made of. `None`
  /// for a type that is one word, a `[]T` included: its buffer is
  /// on the heap and every copy shares it.
  fn shape(self, ty_id: TyId) -> Option<Shape> {
    match self.tys.get(ty_id.0 as usize).copied()? {
      Ty::Struct(struct_id) => {
        let struct_ty = self.table.struct_ty(struct_id)?;

        Some(Shape::Words(
          self
            .table
            .struct_fields(struct_ty)
            .iter()
            .map(|field| field.ty_id)
            .collect(),
        ))
      }
      Ty::Tuple(tuple_id) => {
        let tuple_ty = self.table.tuple(tuple_id)?;

        Some(Shape::Words(self.table.tuple_elems(tuple_ty).to_vec()))
      }
      Ty::Array(array_id) => {
        let array = self.table.array(array_id)?;

        Some(Shape::Array {
          elem_ty: array.elem_ty,
          len: array.size?,
        })
      }
      Ty::Enum(enum_id) => {
        let enum_ty = self.table.enum_ty(enum_id)?;

        Some(Shape::Enum(
          self
            .table
            .enum_variants(enum_ty)
            .iter()
            .map(|variant| Variant {
              discriminant: variant.discriminant,
              payload: self.table.variant_fields(variant).to_vec(),
            })
            .collect(),
        ))
      }
      _ => None,
    }
  }

  /// Whether a value of type `ty_id` is the address of a block.
  pub(crate) fn is_aggregate(self, ty_id: TyId) -> bool {
    self.shape(ty_id).is_some()
  }

  /// Words of the block of an enum of type `ty_id`: the tag and
  /// the payload of its widest variant. `None` when the type is
  /// not an enum the tables know.
  pub(crate) fn enum_words(self, ty_id: TyId) -> Option<u32> {
    match self.shape(ty_id)? {
      shape @ Shape::Enum(_) => Some(shape.words()),
      Shape::Words(_) | Shape::Array { .. } => None,
    }
  }
}

/// Copy the aggregate of type `ty_id` at the address `source` into
/// a stack slot of the current function, with every block under
/// it, and return the address of the copy. A type that is one
/// word is returned as it is.
pub(crate) fn emit_owned_copy(
  tctx: &TCtx<'_>,
  builder: &mut FunctionBuilder,
  value: OwnedValue,
) -> ir::Value {
  let OwnedValue {
    types,
    source,
    ty_id,
  } = value;

  let Some(shape) = types.shape(ty_id) else {
    return source;
  };

  let words = shape.words().max(1);

  let slot = builder.create_sized_stack_slot(StackSlotData::new(
    StackSlotKind::ExplicitSlot,
    words * AGG_SLOT_SIZE,
    AGG_ALIGN_SHIFT,
  ));

  let copy = builder.ins().stack_addr(tctx.ptr_ty, slot, 0);

  emit_word_copy(
    tctx,
    builder,
    WordCopy {
      source,
      destination: copy,
      words,
    },
  );

  // The words that hold an address still point into the frame
  // the value came from: each is replaced by a copy of its block.
  match shape {
    Shape::Words(word_tys) => {
      for (index, word_ty) in word_tys.into_iter().enumerate() {
        let word = BlockWord {
          source,
          copy,
          index: index as u32,
          ty_id: word_ty,
        };

        emit_owned_word(tctx, builder, types, word);
      }
    }
    Shape::Array { elem_ty, len } => {
      if types.is_aggregate(elem_ty) {
        for element in 0..len {
          let word = BlockWord {
            source,
            copy,
            index: ARRAY_HEADER_WORDS + element,
            ty_id: elem_ty,
          };

          emit_owned_word(tctx, builder, types, word);
        }
      }
    }
    Shape::Enum(variants) => {
      emit_owned_variant(
        tctx,
        builder,
        EnumCopy {
          types,
          source,
          copy,
          variants: &variants,
        },
      );
    }
  }

  copy
}

/// An aggregate about to be copied.
#[derive(Clone, Copy)]
pub(crate) struct OwnedValue<'a> {
  /// The type tables.
  pub(crate) types: Types<'a>,
  /// Address of the value.
  pub(crate) source: ir::Value,
  /// Type of the value.
  pub(crate) ty_id: TyId,
}

/// One word of a block being copied.
#[derive(Clone, Copy)]
struct BlockWord {
  /// Address of the block read.
  source: ir::Value,
  /// Address of its copy.
  copy: ir::Value,
  /// Position of the word in the block.
  index: u32,
  /// Type of the value the word holds.
  ty_id: TyId,
}

/// Replace the word `word` of a copied block by a copy of the
/// block it points to. A word that is no address is left alone.
fn emit_owned_word(
  tctx: &TCtx<'_>,
  builder: &mut FunctionBuilder,
  types: Types<'_>,
  word: BlockWord,
) {
  if !types.is_aggregate(word.ty_id) {
    return;
  }

  let offset = (word.index * AGG_SLOT_SIZE) as i32;
  let flags = MemFlagsData::new();

  let inner = builder.ins().load(tctx.ptr_ty, flags, word.source, offset);

  let owned = emit_owned_copy(
    tctx,
    builder,
    OwnedValue {
      types,
      source: inner,
      ty_id: word.ty_id,
    },
  );

  builder.ins().store(flags, owned, word.copy, offset);
}

/// An enum whose own block has been copied.
struct EnumCopy<'a> {
  /// The type tables.
  types: Types<'a>,
  /// Address of the enum read.
  source: ir::Value,
  /// Address of its copy.
  copy: ir::Value,
  /// Every variant of the enum.
  variants: &'a [Variant],
}

/// Copy the blocks the live variant of an enum points to. Which
/// words of an enum are addresses depends on its tag, so each
/// variant that holds a block is copied behind a test of the tag.
fn emit_owned_variant(
  tctx: &TCtx<'_>,
  builder: &mut FunctionBuilder,
  copy: EnumCopy<'_>,
) {
  let EnumCopy {
    types,
    source,
    copy,
    variants,
  } = copy;

  let holds_blocks = |variant: &&Variant| {
    variant
      .payload
      .iter()
      .any(|&payload_ty| types.is_aggregate(payload_ty))
  };

  if !variants.iter().any(|variant| holds_blocks(&variant)) {
    return;
  }

  let flags = MemFlagsData::new();
  let tag = builder.ins().load(tctx.ptr_ty, flags, source, 0);
  let done = builder.create_block();

  for variant in variants.iter().filter(holds_blocks) {
    let matches = builder.ins().icmp_imm_u(
      IntCC::Equal,
      tag,
      i64::from(variant.discriminant),
    );

    let live = builder.create_block();
    let next = builder.create_block();

    builder.ins().brif(matches, live, &[], next, &[]);
    builder.switch_to_block(live);

    for (index, &payload_ty) in variant.payload.iter().enumerate() {
      let word = BlockWord {
        source,
        copy,
        index: ENUM_TAG_WORDS + index as u32,
        ty_id: payload_ty,
      };

      emit_owned_word(tctx, builder, types, word);
    }

    builder.ins().jump(done, &[]);
    builder.switch_to_block(next);
  }

  builder.ins().jump(done, &[]);
  builder.switch_to_block(done);
}

/// A run of words to copy from one block to another.
#[derive(Clone, Copy)]
struct WordCopy {
  /// Address of the first word read.
  source: ir::Value,
  /// Address of the first word written.
  destination: ir::Value,
  /// Number of words, at least one.
  words: u32,
}

/// Copy `copy.words` words, inline: a load and a store per word
/// for a short run, a loop for a long one.
fn emit_word_copy(
  tctx: &TCtx<'_>,
  builder: &mut FunctionBuilder,
  copy: WordCopy,
) {
  let WordCopy {
    source,
    destination,
    words,
  } = copy;

  let flags = MemFlagsData::new();

  if words <= UNROLLED_WORDS {
    for index in 0..words {
      let offset = (index * AGG_SLOT_SIZE) as i32;
      let word = builder.ins().load(tctx.ptr_ty, flags, source, offset);

      builder.ins().store(flags, word, destination, offset);
    }

    return;
  }

  // The loop counts bytes down from the end of the run to zero,
  // so its counter is the offset of the word and its exit test
  // at once.
  let body = builder.create_block();
  let done = builder.create_block();

  builder.append_block_param(body, tctx.ptr_ty);

  let bytes = builder
    .ins()
    .iconst(tctx.ptr_ty, i64::from(words * AGG_SLOT_SIZE));

  builder.ins().jump(body, &[bytes.into()]);
  builder.switch_to_block(body);

  let remaining = builder.block_params(body)[0];
  let offset = builder
    .ins()
    .iadd_imm_s(remaining, -i64::from(AGG_SLOT_SIZE));
  let from = builder.ins().iadd(source, offset);
  let into = builder.ins().iadd(destination, offset);
  let word = builder.ins().load(tctx.ptr_ty, flags, from, 0);

  builder.ins().store(flags, word, into, 0);
  builder
    .ins()
    .brif(offset, body, &[offset.into()], done, &[]);
  builder.switch_to_block(done);
}
