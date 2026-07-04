use zo_interner::Symbol;

use rustc_hash::FxHashMap as HashMap;

/// Represents [`Mutability`] flag for variables/refs.
#[derive(
  Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Mutability {
  No,
  Yes,
}

/// Receiver mode of a method's `self` parameter.
///
/// @note — zo is borrow-by-default: bare `self` and `imu self`
/// both read-borrow (caller keeps ownership). Only `own self`
/// moves the receiver into the callee. Non-methods are `None`.
#[derive(
  Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum SelfKind {
  /// Not a method, or no `self` receiver.
  None,
  /// `self` / `imu self` — immutable borrow, caller keeps it.
  Read,
  /// `mut self` — mutable borrow, caller keeps it.
  Write,
  /// `own self` — move, callee takes ownership.
  Consume,
}

/// A type identifier - an index into the type table.
/// This is a newtype wrapper around u32 for type safety.
/// Can represent both concrete types (int, bool) and type variables (α, β).
#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct TyId(pub u32);

// Now Ty can derive Hash because it only contains simple types and IDs
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Ty {
  Error,
  Unit,
  Int {
    signed: bool,
    width: IntWidth,
  },
  Float(FloatWidth),
  Bool,
  Bytes,
  Char,
  Str,

  /// A struct type, identified by its interned ID.
  Struct(StructTyId),

  /// An enum type, identified by its interned ID.
  Enum(EnumTyId),

  /// A function type - points to interned storage
  Fun(FunTyId),

  /// A reference type - points to interned storage
  Ref(RefTyId),

  /// The sender half of a channel (`Tx<T>`). Inner
  /// `TyId` is the element type `T` carried across
  /// `tx.send(v)`. Produced as element 0 of the tuple
  /// returned by the `channel()` built-in. Cloneable
  /// (multi-producer) — `.clone()` lowers to a fresh
  /// handle aliasing the same runtime `ZoChan`.
  ///
  /// Distinct from `ChannelRx`: the Tx/Rx asymmetry is
  /// enforced at the type level, not via method
  /// dispatch on a unified `Channel(T)` variant, so
  /// `rx.send(..)` / `tx.recv(..)` are compile-time
  /// errors.
  ChannelTx(TyId),

  /// The receiver half of a channel (`Rx<T>`). Inner
  /// `TyId` is the element type `T` produced by
  /// `rx.recv()`. Produced as element 1 of the tuple
  /// returned by the `channel()` built-in. Move-only —
  /// no `.clone()` on the surface API; exactly one
  /// consumer per channel.
  ChannelRx(TyId),

  /// A task handle produced by `spawn fn(args)`. Inner
  /// `TyId` is the callee's return type (may be `unit`).
  /// Consumed by `await task`, which yields the inner
  /// type. Nursery-scoped: task lifetime is bounded by
  /// the enclosing `nursery { }` block.
  Task(TyId),

  /// An array type - points to interned storage
  Array(ArrayTyId),

  /// A tuple type - points to interned storage
  Tuple(TupleTyId),

  /// Template Fragment type with unique ID for each template literal
  Fragment(FragmentTyId),

  /// The template type marker </> used in type annotations
  Template,

  /// An inference variable representing a type that is not yet known.
  /// In pure W algorithm, all type variables are uniform.
  Infer(InferVarId),

  /// A named type parameter: `$T`, `$A`, `$K`, etc.
  /// Used in generic function/struct/enum definitions.
  Param(Symbol),

  /// Reference to an `abstract` declaration named `Symbol`.
  /// Surfaces only at the type-annotation position
  /// (`fun process(item: Eq)`) and is erased by the
  /// implicit-mono lowering before SIR — the analyzer
  /// synthesizes a `$__T` parameter with the abstract as
  /// its bound and replaces the annotation's `TyId` with
  /// the fresh inference var. Reaching codegen with
  /// `Ty::Abstract(_)` still in a SIR is a compiler bug
  /// (the lowering should always run); codegen treats
  /// it as `unreachable!` so the violation surfaces in
  /// debug builds.
  Abstract(Symbol),

  /// `any <Abstract>` — dynamic dispatch type. Surfaces at
  /// annotation positions (`fun render(item: any Show)`,
  /// `mut items: []any Drawable`) and persists through SIR
  /// to codegen. Lowered to a 16-byte fat pointer
  /// `(data_ptr, vtable_ptr)` where `vtable_ptr` resolves
  /// to `__zo_vtable_<Abstract>__<ConcreteType>`. Distinct
  /// from `Abstract(_)`, which is erased before SIR by the
  /// implicit-mono pass.
  Dyn(Symbol),

  /// The type of types (for type expressions like `s32`)
  Type,

  Unknown,
}

#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum IntWidth {
  S8,
  S16,
  S32,
  S64,
  U8,
  U16,
  U32,
  U64,
  Arch,
}

#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum FloatWidth {
  F32,
  F64,
  Arch,
}

// Lightweight IDs for interned composite types
#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FunTyId(pub u32);

// The actual structural data for complex types
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FunTy {
  // Start index in the global param_tys array
  pub param_start: u32,
  // Number of parameters
  pub param_count: u32,
  // Type ID for return type
  pub return_ty: TyId,
}

#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct RefTyId(pub u32);

#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct RefTy {
  pub mutability: Mutability,
  pub inner_ty: TyId,
}

#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ArrayTyId(pub u32);

#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ArrayTy {
  /// Element type ID
  pub elem_ty: TyId,
  /// Size of the array - None for dynamic, Some(n) for fixed size.
  pub size: Option<u32>,
}

#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct TupleTyId(pub u32);

#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct TupleTy {
  /// Start index in the global tuple_elem_tys array.
  pub elem_start: u32,
  /// Number of elements.
  pub elem_count: u32,
}

#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct StructTyId(pub u32);

/// Struct type: name + field range.
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct StructTy {
  /// Name of the struct.
  pub name: Symbol,
  /// Start index in the global struct_fields array.
  pub field_start: u32,
  /// Number of fields.
  pub field_count: u32,
}

/// A single struct field.
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct StructField {
  /// Field name.
  pub name: Symbol,
  /// Field type.
  pub ty_id: TyId,
  /// Whether this field has a default value.
  pub has_default: bool,
}

#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct EnumTyId(pub u32);

/// Enum type: name + variant range.
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct EnumTy {
  /// Name of the enum.
  pub name: Symbol,
  /// Start index in the global enum_variants array.
  pub variant_start: u32,
  /// Number of variants.
  pub variant_count: u32,
}

/// A single enum variant.
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct EnumVariant {
  /// Variant name.
  pub name: Symbol,
  /// Discriminant value (auto-incremented or explicit).
  pub discriminant: u32,
  /// Start index in the global variant_fields array.
  pub field_start: u32,
  /// Number of payload fields (0 for unit variants).
  pub field_count: u32,
}

/// An identifier for inference variables - distinct from TyId.
/// This makes the type system's invariants explicit.
/// In pure W algorithm, all type variables are uniform.
#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct InferVarId(pub u32);

#[repr(transparent)]
#[derive(
  Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FragmentTyId(pub u32);

/// Type table using structure of arrays for cache-friendly access.
/// This stores all compound types encountered during execution.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct TyTable {
  /// Array types stored contiguously.
  pub array_types: Vec<ArrayTy>,
  /// Array type interning map for O(1) deduplication.
  array_intern: HashMap<ArrayTy, ArrayTyId>,
  /// Fun types stored contiguously.  
  pub function_types: Vec<FunTy>,
  /// Fun type interning map for O(1) deduplication.
  fun_intern: HashMap<(Vec<TyId>, TyId), FunTyId>,
  /// Reference types stored contiguously.
  pub ref_types: Vec<RefTy>,
  /// Reference type interning map for O(1) deduplication.
  ref_intern: HashMap<RefTy, RefTyId>,
  /// Tuple types stored contiguously.
  pub tuple_types: Vec<TupleTy>,
  /// Tuple type interning map for O(1) deduplication.
  tuple_intern: HashMap<Vec<TyId>, TupleTyId>,
  /// Global array for all function parameter types.
  pub param_tys: Vec<TyId>,
  /// Global array for all tuple element types.
  pub tuple_elem_tys: Vec<TyId>,
  /// Enum types stored contiguously.
  pub enum_types: Vec<EnumTy>,
  /// Enum type interning map for O(1) deduplication.
  enum_intern: HashMap<Symbol, EnumTyId>,
  /// All enum variants across all enums.
  pub enum_variants: Vec<EnumVariant>,
  /// Global array for variant payload field types.
  pub variant_field_tys: Vec<TyId>,
  /// Struct types stored contiguously.
  pub struct_types: Vec<StructTy>,
  /// Struct type interning map for O(1) deduplication.
  struct_intern: HashMap<Symbol, StructTyId>,
  /// All struct fields across all structs.
  pub struct_fields: Vec<StructField>,
}

impl TyTable {
  pub fn new() -> Self {
    Self::default()
  }

  /// Intern an array type, returning its ID.
  /// Uses HashMap for O(1) deduplication.
  pub fn intern_array(
    &mut self,
    elem_ty: TyId,
    size: Option<u32>,
  ) -> ArrayTyId {
    let array_ty = ArrayTy { elem_ty, size };

    // Check if already interned in O(1)
    if let Some(&id) = self.array_intern.get(&array_ty) {
      return id;
    }

    let id = ArrayTyId(self.array_types.len() as u32);
    self.array_types.push(array_ty);
    self.array_intern.insert(array_ty, id);
    id
  }

  /// Get an array type by ID.
  pub fn array(&self, id: ArrayTyId) -> Option<&ArrayTy> {
    self.array_types.get(id.0 as usize)
  }

  /// Intern a function type, returning its ID.
  /// Uses HashMap for O(1) deduplication.
  pub fn intern_fun(
    &mut self,
    param_tys: Vec<TyId>,
    return_ty: TyId,
  ) -> FunTyId {
    // Check if already interned using params + return as key
    let key = (param_tys.clone(), return_ty);

    if let Some(&id) = self.fun_intern.get(&key) {
      return id;
    }

    let param_start = self.param_tys.len() as u32;
    let param_count = param_tys.len() as u32;

    // Add parameters to global array
    self.param_tys.extend(&param_tys);

    let fun_ty = FunTy {
      param_start,
      param_count,
      return_ty,
    };

    let id = FunTyId(self.function_types.len() as u32);

    self.function_types.push(fun_ty);
    self.fun_intern.insert(key, id);
    id
  }

  /// Get a function type by ID.
  pub fn fun(&self, id: &FunTyId) -> Option<&FunTy> {
    self.function_types.get(id.0 as usize)
  }

  /// Get the parameter types for a function.
  pub fn fun_params(&self, fun: &FunTy) -> &[TyId] {
    let start = fun.param_start as usize;
    let end = (fun.param_start + fun.param_count) as usize;

    &self.param_tys[start..end]
  }

  /// Intern a reference type, returning its ID.
  /// Uses HashMap for O(1) deduplication.
  pub fn intern_ref(
    &mut self,
    mutability: Mutability,
    inner_ty: TyId,
  ) -> RefTyId {
    let ref_ty = RefTy {
      mutability,
      inner_ty,
    };

    // Check if already interned in O(1)
    if let Some(&id) = self.ref_intern.get(&ref_ty) {
      return id;
    }

    let id = RefTyId(self.ref_types.len() as u32);

    self.ref_types.push(ref_ty);
    self.ref_intern.insert(ref_ty, id);
    id
  }

  /// Get a reference type by ID.
  pub fn reference(&self, id: RefTyId) -> Option<&RefTy> {
    self.ref_types.get(id.0 as usize)
  }

  /// Intern a tuple type, returning its ID.
  /// Uses HashMap for O(1) deduplication.
  pub fn intern_tuple(&mut self, elem_tys: Vec<TyId>) -> TupleTyId {
    if let Some(&id) = self.tuple_intern.get(&elem_tys) {
      return id;
    }

    let elem_start = self.tuple_elem_tys.len() as u32;
    let elem_count = elem_tys.len() as u32;

    self.tuple_elem_tys.extend(&elem_tys);

    let tuple_ty = TupleTy {
      elem_start,
      elem_count,
    };

    let id = TupleTyId(self.tuple_types.len() as u32);

    self.tuple_types.push(tuple_ty);
    self.tuple_intern.insert(elem_tys, id);

    id
  }

  /// Get a tuple type by ID.
  pub fn tuple(&self, id: TupleTyId) -> Option<&TupleTy> {
    self.tuple_types.get(id.0 as usize)
  }

  /// Get the element types of a tuple.
  pub fn tuple_elems(&self, tup: &TupleTy) -> &[TyId] {
    let start = tup.elem_start as usize;
    let end = (tup.elem_start + tup.elem_count) as usize;

    &self.tuple_elem_tys[start..end]
  }

  /// Intern an enum type, returning its ID.
  pub fn intern_enum(
    &mut self,
    name: Symbol,
    variants: &[(Symbol, u32, Vec<TyId>)],
  ) -> EnumTyId {
    if let Some(&id) = self.enum_intern.get(&name) {
      if let Some(existing) = self.enum_types.get(id.0 as usize)
        && existing.variant_count == 0
        && !variants.is_empty()
      {
        let variant_start = self.enum_variants.len() as u32;

        for (vname, disc, fields) in variants {
          let field_start = self.variant_field_tys.len() as u32;
          let field_count = fields.len() as u32;

          self.variant_field_tys.extend(fields);

          self.enum_variants.push(EnumVariant {
            name: *vname,
            discriminant: *disc,
            field_start,
            field_count,
          });
        }

        self.enum_types[id.0 as usize] = EnumTy {
          name,
          variant_start,
          variant_count: variants.len() as u32,
        };
      }

      return id;
    }

    let variant_start = self.enum_variants.len() as u32;

    for (vname, disc, fields) in variants {
      let field_start = self.variant_field_tys.len() as u32;

      let field_count = fields.len() as u32;

      self.variant_field_tys.extend(fields);

      self.enum_variants.push(EnumVariant {
        name: *vname,
        discriminant: *disc,
        field_start,
        field_count,
      });
    }

    let enum_ty = EnumTy {
      name,
      variant_start,
      variant_count: variants.len() as u32,
    };

    let id = EnumTyId(self.enum_types.len() as u32);

    self.enum_types.push(enum_ty);
    self.enum_intern.insert(name, id);

    id
  }

  /// Get an enum type by ID.
  pub fn enum_ty(&self, id: EnumTyId) -> Option<&EnumTy> {
    self.enum_types.get(id.0 as usize)
  }

  /// Get the variants of an enum.
  pub fn enum_variants(&self, e: &EnumTy) -> &[EnumVariant] {
    let start = e.variant_start as usize;
    let end = start + e.variant_count as usize;

    &self.enum_variants[start..end]
  }

  /// Get the field types of a variant.
  pub fn variant_fields(&self, v: &EnumVariant) -> &[TyId] {
    let start = v.field_start as usize;
    let end = start + v.field_count as usize;

    &self.variant_field_tys[start..end]
  }

  /// Intern a struct type, returning its ID.
  pub fn intern_struct(
    &mut self,
    name: Symbol,
    fields: &[(Symbol, TyId, bool)],
  ) -> StructTyId {
    if let Some(&id) = self.struct_intern.get(&name) {
      // Update a forward-declared placeholder with real
      // fields. Without this, the placeholder's
      // field_count stays 0 and field access crashes.
      if let Some(existing) = self.struct_types.get(id.0 as usize)
        && existing.field_count == 0
        && !fields.is_empty()
      {
        let field_start = self.struct_fields.len() as u32;

        for &(fname, fty, has_default) in fields {
          self.struct_fields.push(StructField {
            name: fname,
            ty_id: fty,
            has_default,
          });
        }

        self.struct_types[id.0 as usize] = StructTy {
          name,
          field_start,
          field_count: fields.len() as u32,
        };
      }

      return id;
    }

    let field_start = self.struct_fields.len() as u32;

    for &(fname, fty, has_default) in fields {
      self.struct_fields.push(StructField {
        name: fname,
        ty_id: fty,
        has_default,
      });
    }

    let struct_ty = StructTy {
      name,
      field_start,
      field_count: fields.len() as u32,
    };

    let id = StructTyId(self.struct_types.len() as u32);

    self.struct_types.push(struct_ty);
    self.struct_intern.insert(name, id);

    id
  }

  /// Register a struct name for forward references.
  /// Creates a placeholder entry so function signatures
  /// can reference the struct before its fields are known.
  /// The full `intern_struct` call later deduplicates via
  /// `struct_intern` and returns the same ID.
  pub fn register_forward_struct(&mut self, name: Symbol) {
    if self.struct_intern.contains_key(&name) {
      return;
    }

    let id = StructTyId(self.struct_types.len() as u32);

    self.struct_types.push(StructTy {
      name,
      field_start: 0,
      field_count: 0,
    });
    self.struct_intern.insert(name, id);
  }

  /// Get a struct type by ID.
  pub fn struct_ty(&self, id: StructTyId) -> Option<&StructTy> {
    self.struct_types.get(id.0 as usize)
  }

  /// Look up a struct by name.
  pub fn struct_intern_lookup(&self, name: Symbol) -> Option<&StructTyId> {
    self.struct_intern.get(&name)
  }

  /// Look up an enum by name.
  pub fn enum_intern_lookup(&self, name: Symbol) -> Option<&EnumTyId> {
    self.enum_intern.get(&name)
  }

  /// Get the fields of a struct.
  pub fn struct_fields(&self, s: &StructTy) -> &[StructField] {
    let start = s.field_start as usize;
    let end = start + s.field_count as usize;

    &self.struct_fields[start..end]
  }
}

/// Word count of `ty_id` serialized flat into a `Vec` slot:
/// each scalar / `str` leaf is one word, a struct sums its
/// fields recursively. Distinct from `flat_struct_slots_of`
/// (live slots) — the serialized form inlines leaves so the
/// stored bytes hold no stack pointers. The one source the
/// executor's slot size and codegen's offset walks share.
pub fn struct_leaf_words(ty_id: TyId, tys: &[Ty], ty_table: &TyTable) -> u32 {
  match tys.get(ty_id.0 as usize).copied().unwrap_or(Ty::Error) {
    Ty::Struct(sid) => match ty_table.struct_ty(sid) {
      Some(st) => ty_table
        .struct_fields(st)
        .iter()
        .map(|f| struct_leaf_words(f.ty_id, tys, ty_table))
        .sum(),
      None => 1,
    },
    _ => 1,
  }
}

/// Word offset of the field at `field_index` within `ty_id`'s flat
/// serialized form — the running sum of `struct_leaf_words` over the
/// fields before it. Pairs with `struct_leaf_words` (the whole), so a
/// serialized-row reader addresses any field by index. `0` for a
/// non-struct `ty_id`; an index past the last field returns the
/// struct's total word count (the one-past-the-end offset).
pub fn struct_field_word_offset(
  ty_id: TyId,
  field_index: usize,
  tys: &[Ty],
  ty_table: &TyTable,
) -> u32 {
  match tys.get(ty_id.0 as usize).copied().unwrap_or(Ty::Error) {
    Ty::Struct(sid) => match ty_table.struct_ty(sid) {
      Some(st) => ty_table
        .struct_fields(st)
        .iter()
        .take(field_index)
        .map(|f| struct_leaf_words(f.ty_id, tys, ty_table))
        .sum(),
      None => 0,
    },
    _ => 0,
  }
}

/// The name of `ty_id` resolved from `tys` — `i32`, `u64`,
/// `f64`, `bool`, `str`, … — rather than hardcoded at the use
/// site. The width is load-bearing: an `f64` value must read
/// `f64`, never a guessed `f32`. Composite and unresolved types
/// fall back to their `Debug` form (a `Const*` literal only
/// ever carries a primitive, so the fallback is for callers
/// that name arbitrary `TyId`s).
pub fn type_name(tys: &[Ty], ty_id: TyId) -> String {
  match tys.get(ty_id.0 as usize).copied().unwrap_or(Ty::Error) {
    Ty::Int { signed, width } => {
      let bits = match width {
        IntWidth::S8 | IntWidth::U8 => "8",
        IntWidth::S16 | IntWidth::U16 => "16",
        IntWidth::S32 | IntWidth::U32 => "32",
        IntWidth::S64 | IntWidth::U64 => "64",
        IntWidth::Arch => "size",
      };

      format!("{}{bits}", if signed { 'i' } else { 'u' })
    }
    Ty::Float(width) => match width {
      FloatWidth::F32 => "f32".to_string(),
      FloatWidth::F64 => "f64".to_string(),
      FloatWidth::Arch => "fsize".to_string(),
    },
    Ty::Bool => "bool".to_string(),
    Ty::Char => "char".to_string(),
    Ty::Str => "str".to_string(),
    Ty::Bytes => "bytes".to_string(),
    Ty::Unit => "unit".to_string(),
    other => format!("{other:?}"),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  use zo_interner::Symbol;

  // `struct { a: int, b: str, c: bool }` — three one-word leaves in
  // the serialized form (a `str` leaf is one heap-handle word, like
  // every scalar), so offsets walk 0, 1, 2 and the whole is 3.
  #[test]
  fn struct_field_word_offset_walks_leaves() {
    let tys = vec![
      Ty::Int {
        signed: true,
        width: IntWidth::S32,
      },
      Ty::Str,
      Ty::Bool,
      Ty::Struct(StructTyId(0)),
    ];

    let mut ty_table = TyTable::default();
    let sid = ty_table.intern_struct(
      Symbol(10),
      &[
        (Symbol(11), TyId(0), false),
        (Symbol(12), TyId(1), false),
        (Symbol(13), TyId(2), false),
      ],
    );

    assert_eq!(sid, StructTyId(0));

    let s = TyId(3);

    assert_eq!(struct_leaf_words(s, &tys, &ty_table), 3);
    assert_eq!(struct_field_word_offset(s, 0, &tys, &ty_table), 0);
    assert_eq!(struct_field_word_offset(s, 1, &tys, &ty_table), 1);
    assert_eq!(struct_field_word_offset(s, 2, &tys, &ty_table), 2);
    // Out-of-range index is the whole struct's word count.
    assert_eq!(struct_field_word_offset(s, 9, &tys, &ty_table), 3);
  }
}
