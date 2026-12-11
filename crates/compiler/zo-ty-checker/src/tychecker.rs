use zo_error::{Error, ErrorKind};
use zo_interner::{Interner, Symbol};
use zo_reporter::report_error;
use zo_sir::{BinOp, UnOp};
use zo_span::Span;
use zo_ty::FloatWidth;
use zo_ty::{InferVarId, IntWidth, Ty, TyId, TyTable};

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

/// Most levels a type may nest: an array of an array, a tuple in
/// a tuple. Far past what a program writes, and far under what
/// the checker's recursion can take.
pub const MAX_TYPE_NESTING: u32 = 64;

/// Type scheme for let-polymorphism (∀α. τ)
/// Represents a polymorphic type with quantified type variables
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TyScheme {
  /// Quantified type variables (the ∀α part)
  pub quantified: Vec<InferVarId>,
  /// The actual type (the τ part)
  pub ty: TyId,
}

/// Undo log entry for O(1) scope push / O(k) scope pop.
/// Tracks what changed so we can restore on pop_scope.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum UndoEntry {
  /// Key was freshly inserted (remove on undo).
  Insert(Symbol),
  /// Key was overwritten (restore old value on undo).
  Overwrite(Symbol, TyId),
}

/// Snapshot of the inference-variable frontier at a point
/// in time. Paired with [`TyChecker::truncate_to`] to wipe
/// speculative substitutions from pre-scan passes while
/// leaving type-table registrations (struct/enum
/// placeholders) intact.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct TyCheckerBaseline {
  next_infer_var: InferVarId,
}

/// Type checker implementing Hindley-Milner W algorithm
#[derive(serde::Serialize, serde::Deserialize)]
pub struct TyChecker {
  /// Counter for fresh type IDs (for all types in tys)
  next_ty_id: u32,
  /// Counter for fresh inference variable IDs
  next_infer_var: InferVarId,
  /// Type storage - structure of arrays (Data-oriented design)
  /// Each TyId indexes into this array
  tys: Vec<Ty>,
  /// Type interning map for O(1) deduplication
  /// Maps concrete Ty to its canonical TyId
  intern_map: HashMap<Ty, TyId>,
  /// Type table for compound types (functions, arrays, refs)
  pub ty_table: TyTable,
  /// Substitution environment (for W algorithm)
  /// Maps inference variable ID to resolved type
  substitutions: HashMap<InferVarId, TyId>,
  /// Levels each type nests, as far as it has been asked. See
  /// [`TyChecker::is_nested_too_deep`]. Rebuilt on demand, so it
  /// stays out of the serialized checker.
  #[serde(skip)]
  nesting: HashMap<TyId, u32>,
  /// Undo log for `substitutions` — pairs each
  /// (var, previous_value) so `pop_scope` can roll back
  /// every binding added during the just-closed scope.
  /// Required because outer-pass execution of generic
  /// method bodies unifies the apply-level `$T` with a
  /// per-body fresh, corrupting the shared var globally.
  /// Scope wraps each body so those unifications are
  /// scoped to the body.
  subst_undo: Vec<(InferVarId, Option<TyId>)>,
  /// Scope boundaries into subst_undo (index at each
  /// push_scope).
  subst_marks: Vec<usize>,
  /// Level for each inference variable (for efficient generalization)
  /// Maps inference variable ID to its creation level
  var_levels: HashMap<InferVarId, u32>,
  /// Current scope level (incremented on push_scope, decremented on pop)
  current_level: u32,
  /// Variable to type mapping (current scope)
  ty_env: HashMap<Symbol, TyId>,
  /// Undo log for ty_env — replays on pop_scope
  env_undo: Vec<UndoEntry>,
  /// Scope boundaries into env_undo (index at each push_scope)
  env_marks: Vec<usize>,
  /// Let-polymorphism: Track which type variables can be generalized
  /// Maps a let-bound variable to its generic type scheme
  poly_schemes: HashMap<Symbol, TyScheme>,
  /// Type aliases: maps alias name to underlying type
  /// e.g., "type FooBar = u32" stores FooBar -> u32
  ty_aliases: HashMap<Symbol, TyId>,
  /// Undo log for ty_aliases — replays on pop_scope
  alias_undo: Vec<UndoEntry>,
  /// Scope boundaries into alias_undo
  alias_marks: Vec<usize>,
  /// Symbols declared by `abstract <Name> { ... }` blocks.
  /// Read by `resolve_ty_symbol` so a type-annotation
  /// (`item: Eq`) referencing an abstract resolves to
  /// `Ty::Abstract(sym)`; the analyzer then erases this
  /// via the implicit-mono lowering. The full method-set
  /// stays at the executor (`abstract_defs: HashMap<Symbol,
  /// AbstractDef>`) which can depend on
  /// `zo-module-resolver`; the type checker only needs
  /// the membership test, so a set of names is enough.
  abstracts: HashSet<Symbol>,
  /// File index for error tagging. Set by the executor
  /// before analysis so every `report_error` call in the
  /// type checker carries the correct source file.
  current_file_id: u16,
  /// Gate for `report`. When set, `unify` runs its full
  /// logic but emits no diagnostic, so a caller that knows
  /// better spans (e.g. a branch's two arms) can report the
  /// mismatch itself. See [`TyChecker::unify_silent`].
  suppress_reports: bool,
}
impl TyChecker {
  /// Create a new type checker with pre-registered primitives.
  ///
  /// All primitive types are registered eagerly so their TyIds
  /// are deterministic across all TyChecker instances. This is
  /// critical for cross-module type compatibility.
  pub fn new() -> Self {
    let mut checker = Self {
      next_ty_id: 0,
      next_infer_var: InferVarId(0),
      tys: Vec::with_capacity(1024),
      intern_map: HashMap::default(),
      ty_table: TyTable::new(),
      substitutions: HashMap::default(),
      nesting: HashMap::default(),
      var_levels: HashMap::default(),
      current_level: 0,
      ty_env: HashMap::default(),
      env_undo: Vec::new(),
      env_marks: Vec::new(),
      poly_schemes: HashMap::default(),
      ty_aliases: HashMap::default(),
      alias_undo: Vec::new(),
      alias_marks: Vec::new(),
      abstracts: HashSet::default(),
      subst_undo: Vec::new(),
      subst_marks: Vec::new(),
      current_file_id: 0xFFFF,
      suppress_reports: false,
    };

    // Core types.
    checker.intern_ty(Ty::Error); // TyId(0)
    checker.intern_ty(Ty::Unit); // TyId(1)
    checker.intern_ty(Ty::Bool); // TyId(2)
    checker.intern_ty(Ty::Char); // TyId(3)
    checker.intern_ty(Ty::Str); // TyId(4)
    checker.intern_ty(Ty::Bytes); // TyId(5)

    // Signed integers.
    checker.intern_ty(Ty::Int {
      signed: true,
      width: IntWidth::S8,
    }); // TyId(6)
    checker.intern_ty(Ty::Int {
      signed: true,
      width: IntWidth::S16,
    }); // TyId(7)
    checker.intern_ty(Ty::Int {
      signed: true,
      width: IntWidth::S32,
    }); // TyId(8)
    checker.intern_ty(Ty::Int {
      signed: true,
      width: IntWidth::S64,
    }); // TyId(9)
    checker.intern_ty(Ty::Int {
      signed: true,
      width: IntWidth::Arch,
    }); // TyId(10)

    // Unsigned integers.
    checker.intern_ty(Ty::Int {
      signed: false,
      width: IntWidth::U8,
    }); // TyId(11)
    checker.intern_ty(Ty::Int {
      signed: false,
      width: IntWidth::U16,
    }); // TyId(12)
    checker.intern_ty(Ty::Int {
      signed: false,
      width: IntWidth::U32,
    }); // TyId(13)
    checker.intern_ty(Ty::Int {
      signed: false,
      width: IntWidth::U64,
    }); // TyId(14)

    // Floats.
    checker.intern_ty(Ty::Float(FloatWidth::F32)); // TyId(15)
    checker.intern_ty(Ty::Float(FloatWidth::F64)); // TyId(16)
    checker.intern_ty(Ty::Float(FloatWidth::Arch)); // TyId(17)

    // Special.
    checker.intern_ty(Ty::Template); // TyId(18)
    checker.intern_ty(Ty::Type); // TyId(19)
    checker.intern_ty(Ty::Unknown); // TyId(20)

    checker
  }

  /// Create a fresh type variable (α, β, γ, ...)
  /// In pure W algorithm, all type variables are uniform
  /// Register an `abstract <Name> { ... }` declaration. The
  /// executor calls this from `execute_abstract` so
  /// type-annotation resolution downstream can recognize the
  /// name as an abstract and route through the implicit-mono
  /// lowering.
  /// Sets the file index for error tagging.
  pub fn set_file_id(&mut self, file_id: u16) {
    self.current_file_id = file_id;
  }

  /// Reports an error tagged with the current file.
  fn report(&self, kind: ErrorKind, span: Span) {
    if self.suppress_reports {
      return;
    }

    report_error(Error::with_file(kind, span, self.current_file_id));
  }

  /// Unify without emitting a diagnostic on failure.
  ///
  /// The caller inspects the `None` result and reports the
  /// mismatch with spans it controls — e.g. a branch's
  /// offending arm as the primary and the first arm as the
  /// secondary. Substitutions are still installed; only the
  /// report is withheld.
  pub fn unify_silent(&mut self, t1: TyId, t2: TyId) -> Option<TyId> {
    self.suppress_reports = true;

    let result = self.unify(t1, t2, Span::ZERO);

    self.suppress_reports = false;

    result
  }

  pub fn register_abstract(&mut self, name: Symbol) {
    self.abstracts.insert(name);
  }

  /// `true` when `name` was registered by a prior
  /// `abstract <Name> { ... }`. Used by `resolve_ty_symbol`.
  pub fn is_abstract(&self, name: Symbol) -> bool {
    self.abstracts.contains(&name)
  }

  /// Capture the inference-variable frontier so a
  /// speculative pre-scan can be rewound without losing
  /// type-table registrations (struct/enum placeholders).
  pub fn baseline(&self) -> TyCheckerBaseline {
    TyCheckerBaseline {
      next_infer_var: self.next_infer_var,
    }
  }

  /// Wipe substitutions and var-level entries minted after
  /// `baseline`. Struct/enum/function type-table entries
  /// survive — the main pass overwrites their placeholder
  /// fields via `intern_struct` / `intern_enum`.
  pub fn truncate_to(&mut self, baseline: TyCheckerBaseline) {
    self
      .substitutions
      .retain(|k, _| k.0 < baseline.next_infer_var.0);
    self
      .var_levels
      .retain(|k, _| k.0 < baseline.next_infer_var.0);
  }

  pub fn fresh_var(&mut self) -> TyId {
    let var_id = self.next_infer_var;
    self.next_infer_var = InferVarId(self.next_infer_var.0 + 1);

    // Record the level at which this variable was created
    self.var_levels.insert(var_id, self.current_level);

    // Use intern_ty for consistency
    self.intern_ty(Ty::Infer(var_id))
  }

  /// Get or create the unit type
  pub fn unit_type(&mut self) -> TyId {
    self.intern_ty(Ty::Unit)
  }

  /// Get or create the bool type
  pub fn bool_type(&mut self) -> TyId {
    self.intern_ty(Ty::Bool)
  }

  /// Get or create the f32 type
  pub fn f32_type(&mut self) -> TyId {
    self.intern_ty(Ty::Float(FloatWidth::F32))
  }

  /// Get or create the f64 type
  pub fn f64_type(&mut self) -> TyId {
    self.intern_ty(Ty::Float(FloatWidth::F64))
  }

  /// Get or create the s32 type
  pub fn s32_type(&mut self) -> TyId {
    self.intern_ty(Ty::Int {
      signed: true,
      width: IntWidth::S32,
    })
  }

  /// Get or create the u32 type
  pub fn u32_type(&mut self) -> TyId {
    self.intern_ty(Ty::Int {
      signed: false,
      width: IntWidth::U32,
    })
  }

  /// Get or create the s64 type
  pub fn s64_type(&mut self) -> TyId {
    self.intern_ty(Ty::Int {
      signed: true,
      width: IntWidth::S64,
    })
  }

  /// Get or create the char type
  pub fn char_type(&mut self) -> TyId {
    self.intern_ty(Ty::Char)
  }

  /// Get or create the bytes type
  pub fn bytes_type(&mut self) -> TyId {
    self.intern_ty(Ty::Bytes)
  }

  /// Get or create the str type
  pub fn str_type(&mut self) -> TyId {
    self.intern_ty(Ty::Str)
  }

  /// Get or create the default int type (s32)
  pub fn int_type(&mut self) -> TyId {
    self.s32_type()
  }

  /// Get or create the type type (the type of types)
  pub fn type_type(&mut self) -> TyId {
    self.intern_ty(Ty::Type)
  }

  /// Get or create the error type (for error recovery)
  pub fn error_type(&mut self) -> TyId {
    self.intern_ty(Ty::Error)
  }

  /// Whether `ty` nests more than [`MAX_TYPE_NESTING`] levels: an
  /// array of an array, a tuple in a tuple, a function type in a
  /// parameter. `int` is no level and `[]int` is one. A struct or
  /// an enum is no level whatever it holds: its fields are reached
  /// by name, not walked here.
  ///
  /// The checker walks a type by recursion, one frame per level,
  /// so the type of `[[[[…]]]]` nested without bound would
  /// overflow the compiler's own stack. The depth of each type is
  /// remembered: a tuple that holds one type twice would otherwise
  /// be walked twice at every level.
  pub fn is_nested_too_deep(&mut self, ty: TyId) -> bool {
    self.nesting_of(ty) > MAX_TYPE_NESTING
  }

  /// Levels `ty` nests, counted up to one past the limit.
  fn nesting_of(&mut self, ty: TyId) -> u32 {
    if let Some(&known) = self.nesting.get(&ty) {
      return known;
    }

    // The executor asks about each type as it builds it, inner
    // types first, so a child's depth is already known and the
    // recursion below is short. The cap ends it in any case.
    let deepest_child = match self.kind_of(ty) {
      Ty::Array(array) => self
        .ty_table
        .array(array)
        .map(|array| array.elem_ty)
        .map_or(0, |elem| self.nesting_of(elem)),
      Ty::Ref(reference) => self
        .ty_table
        .reference(reference)
        .map(|reference| reference.inner_ty)
        .map_or(0, |inner| self.nesting_of(inner)),
      Ty::Tuple(tuple) => {
        let elems = self
          .ty_table
          .tuple(tuple)
          .map(|tuple| self.ty_table.tuple_elems(tuple).to_vec())
          .unwrap_or_default();

        self.deepest_of(&elems)
      }
      Ty::Fun(fun) => {
        let parts = self
          .ty_table
          .fun(&fun)
          .map(|fun| {
            let mut parts = self.ty_table.fun_params(fun).to_vec();

            parts.push(fun.return_ty);
            parts
          })
          .unwrap_or_default();

        self.deepest_of(&parts)
      }
      // An unbound variable may yet become a deep type: its depth
      // is not remembered. Any other type is a leaf.
      _ => return 0,
    };

    let nesting = (deepest_child + 1).min(MAX_TYPE_NESTING + 1);

    self.nesting.insert(ty, nesting);

    nesting
  }

  /// The deepest nesting among `tys`, zero when there is none.
  fn deepest_of(&mut self, tys: &[TyId]) -> u32 {
    let mut deepest = 0;

    for &ty in tys {
      deepest = deepest.max(self.nesting_of(ty));

      if deepest > MAX_TYPE_NESTING {
        break;
      }
    }

    deepest
  }

  /// Get or create the template type
  pub fn template_ty(&mut self) -> TyId {
    self.intern_ty(Ty::Template)
  }

  /// Intern a `Tx<T>` sender type where `elem_ty` is `T`.
  pub fn channel_tx_type(&mut self, elem_ty: TyId) -> TyId {
    self.intern_ty(Ty::ChannelTx(elem_ty))
  }

  /// Intern an `Rx<T>` receiver type where `elem_ty` is `T`.
  pub fn channel_rx_type(&mut self, elem_ty: TyId) -> TyId {
    self.intern_ty(Ty::ChannelRx(elem_ty))
  }

  /// Intern a `Task<T>` type where `return_ty` is `T`.
  pub fn task_type(&mut self, return_ty: TyId) -> TyId {
    self.intern_ty(Ty::Task(return_ty))
  }

  /// Intern a type - deduplicates and returns existing if already present
  /// Uses HashMap for O(1) lookup instead of O(n) linear scan
  pub fn intern_ty(&mut self, kind: Ty) -> TyId {
    // Don't intern inference variables - each is unique
    if matches!(kind, Ty::Infer(_)) {
      let id = TyId(self.next_ty_id);

      self.next_ty_id += 1;

      // Ensure tys has enough space
      if self.tys.len() <= id.0 as usize {
        self.tys.resize(id.0 as usize + 1, Ty::Error);
      }

      self.tys[id.0 as usize] = kind;

      return id;
    }

    // Check if this concrete type already exists in O(1)
    if let Some(id) = self.intern_map.get(&kind) {
      return *id;
    }

    // Create new type
    let id = TyId(self.next_ty_id);

    self.next_ty_id += 1;

    // Ensure tys has enough space
    if self.tys.len() <= id.0 as usize {
      self.tys.resize(id.0 as usize + 1, Ty::Error);
    }

    self.tys[id.0 as usize] = kind;

    self.intern_map.insert(kind, id);

    id
  }

  /// Resolve a TyId to its underlying Ty (mainly for tests)
  pub fn resolve_ty(&self, ty_id: TyId) -> Ty {
    if (ty_id.0 as usize) < self.tys.len() {
      self.tys[ty_id.0 as usize]
    } else {
      Ty::Error
    }
  }

  /// Slice view of the type-storage vector. Downstream
  /// crates (e.g. codegen backends needing AAPCS struct
  /// walks) consume this without needing a `TyChecker`
  /// dependency.
  pub fn tys(&self) -> &[Ty] {
    &self.tys
  }

  /// Gets the kind of a type.
  pub fn kind(&self, ty: TyId) -> Option<&Ty> {
    self.tys.get(ty.0 as usize)
  }

  // === PHASE 1.2: UNIFICATION ENGINE ===

  /// Unify two types (Hindley-Milner unification)
  /// Returns the unified type if successful, None if type mismatch
  pub fn unify(&mut self, t1: TyId, t2: TyId, span: Span) -> Option<TyId> {
    let repr1 = self.resolve_id(t1);
    let repr2 = self.resolve_id(t2);

    // If already unified to same representative
    if repr1 == repr2 {
      return Some(repr1);
    }

    let ty1 = *self.tys.get(repr1.0 as usize)?;
    let ty2 = *self.tys.get(repr2.0 as usize)?;

    match (ty1, ty2) {
      // Two inference variables: point the younger
      // (higher `InferVarId`) at the older. This stops a
      // shared scope-level var (e.g. an `apply []$T { ... }`
      // method's apply-level `$T`) from being bound to a
      // per-body fresh — every body-internal empty-array
      // / annotation-driven unify (`mut out: []$T = []`)
      // would otherwise install `$T_apply → fresh_local`
      // in the global substitutions map, leaking the
      // pollution to every subsequent call site of any
      // method on this `$T`. By construction
      // `younger.id > older.id`, so older vars stay as
      // their own representative.
      (Ty::Infer(var1), Ty::Infer(var2)) => {
        let (target_var, target_repr) = if var1.0 >= var2.0 {
          (var1, repr2)
        } else {
          (var2, repr1)
        };

        if self.occurs_check(target_var, target_repr) {
          self.report(ErrorKind::InfiniteType, span);
          return None;
        }

        self.set_substitution(target_var, target_repr);

        Some(target_repr)
      }

      // One is an inference variable
      (Ty::Infer(var), _) => {
        if self.occurs_check(var, repr2) {
          self.report(ErrorKind::InfiniteType, span);
          return None;
        }

        self.set_substitution(var, repr2);
        Some(repr2)
      }
      (_, Ty::Infer(var)) => {
        if self.occurs_check(var, repr1) {
          self.report(ErrorKind::InfiniteType, span);
          return None;
        }

        self.set_substitution(var, repr1);
        Some(repr1)
      }

      // Fun types - unify params and return
      (Ty::Fun(f1), Ty::Fun(f2)) => {
        // Get function types (FunctionTy is Copy now)
        let fun1 = *self.ty_table.fun(&f1)?;
        let fun2 = *self.ty_table.fun(&f2)?;

        if fun1.param_count != fun2.param_count {
          self.report(ErrorKind::ArgumentCountMismatch, span);
          return None;
        }

        // Get parameter slices
        let params1 = self.ty_table.fun_params(&fun1).to_vec();
        let params2 = self.ty_table.fun_params(&fun2).to_vec();

        // Unify parameters pairwise
        for (p1, p2) in params1.iter().zip(params2.iter()) {
          self.unify(*p1, *p2, span)?;
        }

        // Unify return types
        self.unify(fun1.return_ty, fun2.return_ty, span)?;

        // Return the canonical representative after all unifications
        Some(self.resolve_id(repr1))
      }

      // Array types - unify element types
      (Ty::Array(a1), Ty::Array(a2)) => {
        let arr1 = *self.ty_table.array(a1)?;
        let arr2 = *self.ty_table.array(a2)?;

        // Unify element types
        self.unify(arr1.elem_ty, arr2.elem_ty, span)?;

        // Check sizes match if both are fixed. A dynamic
        // array (None) is compatible with any fixed size.
        if let (Some(s1), Some(s2)) = (arr1.size, arr2.size)
          && s1 != s2
        {
          self.report(ErrorKind::ArraySizeMismatch, span);

          return None;
        }

        // Return the canonical representative after unification
        Some(self.resolve_id(repr1))
      }

      // Reference types - unify inner types
      (Ty::Ref(r1), Ty::Ref(r2)) => {
        let ref1 = *self.ty_table.reference(r1)?;
        let ref2 = *self.ty_table.reference(r2)?;

        // Check mutability matches
        if ref1.mutability != ref2.mutability {
          self.report(ErrorKind::TypeMismatch, span);
          return None;
        }

        // Unify inner types
        self.unify(ref1.inner_ty, ref2.inner_ty, span)?;

        // Return the canonical representative after unification
        Some(self.resolve_id(repr1))
      }

      // Tuple types — unify element-wise.
      (Ty::Tuple(t1), Ty::Tuple(t2)) => {
        let tup1 = *self.ty_table.tuple(t1)?;
        let tup2 = *self.ty_table.tuple(t2)?;

        if tup1.elem_count != tup2.elem_count {
          self.report(ErrorKind::TypeMismatch, span);

          return None;
        }

        let e1 = self.ty_table.tuple_elems(&tup1).to_vec();
        let e2 = self.ty_table.tuple_elems(&tup2).to_vec();

        for (a, b) in e1.iter().zip(e2.iter()) {
          self.unify(*a, *b, span)?;
        }

        Some(self.resolve_id(repr1))
      }

      // Channel sender halves — unify element types.
      // `Tx<T>` unifies only with `Tx<T'>` where `T` and
      // `T'` unify; Tx/Rx mixtures fall through to the
      // concrete-mismatch arm and report TypeMismatch.
      (Ty::ChannelTx(e1), Ty::ChannelTx(e2)) => {
        self.unify(e1, e2, span)?;

        Some(self.resolve_id(repr1))
      }

      // Channel receiver halves — unify element types.
      (Ty::ChannelRx(e1), Ty::ChannelRx(e2)) => {
        self.unify(e1, e2, span)?;

        Some(self.resolve_id(repr1))
      }

      // Task types — unify return types.
      (Ty::Task(r1), Ty::Task(r2)) => {
        self.unify(r1, r2, span)?;

        Some(self.resolve_id(repr1))
      }

      // Named type parameters — nominal equality.
      (Ty::Param(s1), Ty::Param(s2)) if s1 == s2 => Some(repr1),

      // Concrete types must match exactly
      // No substitutions were added, so repr1 is still canonical
      (
        Ty::Int {
          signed: s1,
          width: w1,
        },
        Ty::Int {
          signed: s2,
          width: w2,
        },
      ) if s1 == s2 && w1 == w2 => Some(repr1),

      (Ty::Float(w1), Ty::Float(w2)) if w1 == w2 => Some(repr1),
      (Ty::Bool, Ty::Bool) => Some(repr1),
      (Ty::Bytes, Ty::Bytes) => Some(repr1),
      (Ty::Char, Ty::Char) => Some(repr1),
      (Ty::Str, Ty::Str) => Some(repr1),
      (Ty::Unit, Ty::Unit) => Some(repr1),

      // Error absorbs — don't cascade errors.
      (Ty::Error, _) => Some(repr2),
      (_, Ty::Error) => Some(repr1),

      _ => {
        self.report(ErrorKind::TypeMismatch, span);
        None
      }
    }
  }

  /// Install a substitution `var(var_ty) → target` and return
  /// the previous value, if any. The instantiation pass uses
  /// this to make a generic function's original inference
  /// variables temporarily resolve to the concrete types of
  /// a specific monomorphization, so `resolve_id` / `kind_of`
  /// applied to cloned SIR's `ty_id` fields returns concrete
  /// types instead of `Ty::Infer(..)`.
  ///
  /// `var_ty` must point to a `Ty::Infer(..)` entry — any
  /// other shape is a no-op and returns `None`.
  pub fn install_substitution(
    &mut self,
    var_ty: TyId,
    target: TyId,
  ) -> Option<TyId> {
    let var_id = match self.tys.get(var_ty.0 as usize) {
      Some(Ty::Infer(id)) => *id,
      _ => return None,
    };

    // Bypass the undo log: the caller pairs this with
    // `clear_substitution` for an explicit lifetime that
    // spans across body re-execution (mono pipeline).
    // Going through `set_substitution` here would let the
    // body's `pop_scope` roll back the installation
    // before `clear_substitution` ever fires.
    self.substitutions.insert(var_id, target)
  }

  /// Record a substitution AND log the previous value for
  /// `pop_scope` to roll back. Every `substitutions.insert`
  /// must go through here so scoped body execution stays
  /// scoped — without the undo log, a generic method body
  /// that unifies the apply-level `$T` with a per-body
  /// fresh corrupts `$T` globally for every later call site.
  fn set_substitution(
    &mut self,
    var: InferVarId,
    target: TyId,
  ) -> Option<TyId> {
    let prev = self.substitutions.insert(var, target);
    self.subst_undo.push((var, prev));

    prev
  }

  /// Revert a substitution installed via
  /// [`install_substitution`]. Pass the return value from
  /// that call as `prev` — `None` clears the mapping entirely.
  pub fn clear_substitution(&mut self, var_ty: TyId, prev: Option<TyId>) {
    let var_id = match self.tys.get(var_ty.0 as usize).copied() {
      Some(Ty::Infer(id)) => id,
      _ => return,
    };

    if let Some(p) = prev {
      self.substitutions.insert(var_id, p);
    } else {
      self.substitutions.remove(&var_id);
    }
  }

  /// Resolve a type variable through substitutions to its canonical
  /// representative. Implements path compression for efficiency.
  ///
  /// INVARIANT: Only inference variables can have substitutions.
  /// We extract the InferVarId from the Ty to look up substitutions.
  pub fn resolve_id(&mut self, ty: TyId) -> TyId {
    // First check if this TyId represents an inference variable
    if let Some(kind) = self.tys.get(ty.0 as usize) {
      let var_id = match *kind {
        Ty::Infer(id) => id,
        _ => return ty, // Not an inference variable, already canonical
      };

      if let Some(&subst) = self.substitutions.get(&var_id) {
        // Path compression: update substitution to point directly to the
        // representative
        let repr = self.resolve_id(subst);

        if repr != subst {
          self.set_substitution(var_id, repr);
        }

        return repr;
      }
    }

    ty
  }

  /// Get the kind of a type (after resolution).
  /// Follows type variable indirections via
  /// resolve_id + path compression.
  pub fn kind_of(&mut self, ty: TyId) -> Ty {
    let repr = self.resolve_id(ty);

    self.tys[repr.0 as usize]
  }

  /// Read-only [`kind_of`] — follows inference-variable
  /// substitutions without path compression. For the
  /// diagnostic path, where the caller holds `&self` (e.g.
  /// while a `FunCtx` is borrowed).
  pub fn kind_of_ro(&self, ty: TyId) -> Ty {
    let mut cur = ty;

    loop {
      match self.tys.get(cur.0 as usize) {
        Some(Ty::Infer(var)) => match self.substitutions.get(var) {
          Some(&subst) => cur = subst,
          None => return Ty::Infer(*var),
        },
        Some(kind) => return *kind,
        None => return Ty::Error,
      }
    }
  }

  /// Occurs check - prevents infinite types like α = List<α>
  fn occurs_check(&mut self, var: InferVarId, ty: TyId) -> bool {
    match self.kind_of(ty) {
      Ty::Infer(v) if v == var => true,
      Ty::Fun(f) => {
        let fun = *self.ty_table.fun(&f).unwrap();
        let params = self.ty_table.fun_params(&fun).to_vec();

        for param in params {
          if self.occurs_check(var, param) {
            return true;
          }
        }

        self.occurs_check(var, fun.return_ty)
      }
      Ty::Array(a) => {
        let arr = *self.ty_table.array(a).unwrap();

        self.occurs_check(var, arr.elem_ty)
      }
      Ty::Ref(r) => {
        let ref_ty = *self.ty_table.reference(r).unwrap();

        self.occurs_check(var, ref_ty.inner_ty)
      }
      Ty::Tuple(t) => {
        let tup = *self.ty_table.tuple(t).unwrap();
        let elems = self.ty_table.tuple_elems(&tup).to_vec();

        for elem in elems {
          if self.occurs_check(var, elem) {
            return true;
          }
        }

        false
      }
      _ => false,
    }
  }

  // === PHASE 1.3: TYPE ENVIRONMENT ===

  /// Push a new scope. O(1) — just records a boundary marker.
  pub fn push_scope(&mut self) {
    self.env_marks.push(self.env_undo.len());
    self.alias_marks.push(self.alias_undo.len());
    self.subst_marks.push(self.subst_undo.len());

    self.current_level += 1;
  }

  /// Pop a scope. O(k) where k = bindings added in this scope.
  /// Replays the undo log to restore the previous state.
  pub fn pop_scope(&mut self) {
    if let Some(mark) = self.env_marks.pop() {
      while self.env_undo.len() > mark {
        match self.env_undo.pop().unwrap() {
          UndoEntry::Insert(sym) => {
            self.ty_env.remove(&sym);
          }
          UndoEntry::Overwrite(sym, old_ty) => {
            self.ty_env.insert(sym, old_ty);
          }
        }
      }
    }

    if let Some(mark) = self.alias_marks.pop() {
      while self.alias_undo.len() > mark {
        match self.alias_undo.pop().unwrap() {
          UndoEntry::Insert(sym) => {
            self.ty_aliases.remove(&sym);
          }
          UndoEntry::Overwrite(sym, old_ty) => {
            self.ty_aliases.insert(sym, old_ty);
          }
        }
      }
    }

    if let Some(mark) = self.subst_marks.pop() {
      while self.subst_undo.len() > mark {
        let (var, prev) = self.subst_undo.pop().unwrap();

        match prev {
          Some(old_ty) => {
            self.substitutions.insert(var, old_ty);
          }
          None => {
            self.substitutions.remove(&var);
          }
        }
      }
    }

    if self.current_level > 0 {
      self.current_level -= 1;
    }
  }

  /// Bind a variable to a type in the current scope.
  /// Records an undo entry for pop_scope restoration.
  pub fn bind_var(&mut self, name: Symbol, ty: TyId) {
    let entry = match self.ty_env.get(&name) {
      Some(&old) => UndoEntry::Overwrite(name, old),
      None => UndoEntry::Insert(name),
    };

    self.env_undo.push(entry);
    self.ty_env.insert(name, ty);
  }

  /// Look up a variable's type in the environment
  pub fn lookup_var(&self, name: Symbol) -> Option<TyId> {
    self.ty_env.get(&name).copied()
  }

  /// Generalize a type (for let-polymorphism)
  /// Finds all free type variables and quantifies them
  /// Uses level-based generalization for O(1) performance
  pub fn generalize(&mut self, ty: TyId) -> TyScheme {
    let mut free_vars = Vec::new();

    self.collect_free_vars(ty, &mut free_vars);

    // Only generalize variables created at levels higher than current level
    // This is equivalent to checking if they're not in the environment,
    // but O(1) instead of O(n)
    free_vars.retain(|v| {
      self
        .var_levels
        .get(v)
        .is_some_and(|level| *level > self.current_level)
    });

    TyScheme {
      quantified: free_vars,
      ty,
    }
  }

  /// Instantiate a type scheme with fresh type variables
  pub fn instantiate(&mut self, scheme: &TyScheme) -> TyId {
    if scheme.quantified.is_empty() {
      return scheme.ty;
    }

    // Create fresh variables for each quantified variable
    let mut subst = HashMap::default();

    for var in &scheme.quantified {
      subst.insert(*var, self.fresh_var());
    }

    // Apply substitution to the type
    self.substitute_ty(&scheme.ty, &subst)
  }

  /// Collect free type variables in a type
  fn collect_free_vars(&mut self, ty: TyId, vars: &mut Vec<InferVarId>) {
    match self.kind_of(ty) {
      Ty::Infer(v) if !vars.contains(&v) => {
        vars.push(v);
      }
      Ty::Fun(f) => {
        let fun = *self.ty_table.fun(&f).unwrap();
        let params = self.ty_table.fun_params(&fun).to_vec();

        for param in params {
          self.collect_free_vars(param, vars);
        }

        self.collect_free_vars(fun.return_ty, vars);
      }
      Ty::Array(id) => {
        let arr = *self.ty_table.array(id).unwrap();

        self.collect_free_vars(arr.elem_ty, vars);
      }
      Ty::Ref(r) => {
        let ref_ty = *self.ty_table.reference(r).unwrap();

        self.collect_free_vars(ref_ty.inner_ty, vars);
      }
      Ty::Tuple(t) => {
        let tup = *self.ty_table.tuple(t).unwrap();
        let elems = self.ty_table.tuple_elems(&tup).to_vec();

        for elem in elems {
          self.collect_free_vars(elem, vars);
        }
      }
      _ => {}
    }
  }

  /// Substitute type variables in a type
  pub fn substitute_ty(
    &mut self,
    ty: &TyId,
    subst: &HashMap<InferVarId, TyId>,
  ) -> TyId {
    match self.kind_of(*ty) {
      Ty::Infer(v) => subst.get(&v).copied().unwrap_or(*ty),
      Ty::Fun(f) => {
        let fun = *self.ty_table.fun(&f).unwrap();
        let params = self.ty_table.fun_params(&fun).to_vec();

        let new_params = params
          .iter()
          .map(|p| self.substitute_ty(p, subst))
          .collect::<Vec<_>>();

        let new_return = self.substitute_ty(&fun.return_ty, subst);
        let new_fun_id = self.ty_table.intern_fun(new_params, new_return);

        self.intern_ty(Ty::Fun(new_fun_id))
      }
      Ty::Array(a) => {
        let arr = *self.ty_table.array(a).unwrap();
        let new_elem = self.substitute_ty(&arr.elem_ty, subst);
        let new_arr_id = self.ty_table.intern_array(new_elem, arr.size);

        self.intern_ty(Ty::Array(new_arr_id))
      }
      Ty::Ref(r) => {
        let ref_ty = *self.ty_table.reference(r).unwrap();
        let new_inner = self.substitute_ty(&ref_ty.inner_ty, subst);
        let new_ref_id = self.ty_table.intern_ref(ref_ty.mutability, new_inner);

        self.intern_ty(Ty::Ref(new_ref_id))
      }
      Ty::Tuple(t) => {
        let tup = *self.ty_table.tuple(t).unwrap();
        let elems = self.ty_table.tuple_elems(&tup).to_vec();

        let new_elems = elems
          .iter()
          .map(|e| self.substitute_ty(e, subst))
          .collect::<Vec<_>>();

        let new_tup_id = self.ty_table.intern_tuple(new_elems);

        self.intern_ty(Ty::Tuple(new_tup_id))
      }
      _ => *ty,
    }
  }

  /// Bind a polymorphic type scheme to a variable
  pub fn bind_poly(&mut self, name: Symbol, scheme: TyScheme) {
    self.poly_schemes.insert(name, scheme);
  }

  /// Look up a polymorphic variable and instantiate it
  pub fn lookup_poly(&mut self, name: Symbol) -> Option<TyId> {
    let scheme = self.poly_schemes.get(&name)?.clone();

    Some(self.instantiate(&scheme))
  }

  // === PHASE 1.4: TYPE INFERENCE (W ALGORITHM) ===
  // The W algorithm is THE Hindley-Milner type inference algorithm
  // W(Γ, e) → (S, τ) where:
  // - Γ is the type environment
  // - e is the expression
  // - S is the substitution
  // - τ is the inferred type

  /// Infer type for an integer literal (W algorithm [LIT] rule)
  /// In pure W, literals get fresh type variables
  pub fn infer_int_literal(&mut self, _value: i64) -> TyId {
    self.fresh_var()
  }

  /// Infer type for a float literal (W algorithm [LIT] rule)
  /// In pure W, literals get fresh type variables
  pub fn infer_float_literal(&mut self, _value: f64) -> TyId {
    self.fresh_var()
  }

  /// Infer type for a boolean literal (W algorithm [LIT] rule)
  pub fn infer_bool_literal(&mut self, _value: bool) -> TyId {
    self.bool_type()
  }

  /// Infer type for a string literal (W algorithm [LIT] rule)
  pub fn infer_str_literal(&mut self, _value: &str) -> TyId {
    self.str_type()
  }

  /// Infer type for a char literal (W algorithm [LIT] rule)
  pub fn infer_char_literal(&mut self, _value: char) -> TyId {
    self.char_type()
  }

  /// Infer type for a binary operation
  pub fn infer_binop(
    &mut self,
    op: BinOp,
    lhs_ty: TyId,
    rhs_ty: TyId,
    span: Span,
  ) -> Option<TyId> {
    match op {
      // Arithmetic operations
      BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
        // Mixed-width float arithmetic is handled by the
        // executor's `widen_mixed_float_binop` before
        // `unify` is called — it emits an `Insn::Cast`
        // for the F32 side and feeds matching-width
        // operands here. Unify stays strict so anything
        // that bypasses the widening path still surfaces.
        // Unify both operands - they must be the same numeric type
        let ty = self.unify(lhs_ty, rhs_ty, span)?;

        // Ensure it's a numeric type (int or float)
        let repr = self.resolve_id(ty);

        match self.tys[repr.0 as usize] {
          Ty::Infer(_) => Some(ty),
          Ty::Int { .. } | Ty::Float(_) => Some(ty),
          _ => {
            self.report(ErrorKind::TypeMismatch, span);
            None
          }
        }
      }

      // Comparison operations
      BinOp::Eq
      | BinOp::Neq
      | BinOp::Lt
      | BinOp::Lte
      | BinOp::Gt
      | BinOp::Gte => {
        // Operands must be the same type
        self.unify(lhs_ty, rhs_ty, span)?;
        Some(self.bool_type())
      }

      // Logical operations
      BinOp::And | BinOp::Or => {
        let lhs_ty_bool = self.bool_type();
        let rhs_ty_bool = self.bool_type();

        // Both operands must be bool
        self.unify(lhs_ty, lhs_ty_bool, span)?;
        self.unify(rhs_ty, rhs_ty_bool, span)?;
        Some(self.bool_type())
      }

      // Bitwise operations
      BinOp::BitAnd
      | BinOp::BitOr
      | BinOp::BitXor
      | BinOp::Shl
      | BinOp::Shr => {
        // Must be integer types
        let ty = self.unify(lhs_ty, rhs_ty, span)?;

        // Ensure it's an integer type
        let repr = self.resolve_id(ty);

        match self.tys[repr.0 as usize] {
          Ty::Infer(_) => Some(ty),
          Ty::Int { .. } => Some(ty),
          _ => {
            self.report(ErrorKind::TypeMismatch, span);
            None
          }
        }
      }

      // String concatenation
      BinOp::Concat => {
        // Both operands must be str.
        let str_ty = self.str_type();

        self.unify(lhs_ty, str_ty, span)?;
        self.unify(rhs_ty, str_ty, span)?;

        Some(str_ty)
      }
    }
  }

  /// Infer type for a unary operation
  pub fn infer_unop(
    &mut self,
    op: UnOp,
    rhs_ty: TyId,
    span: Span,
  ) -> Option<TyId> {
    match op {
      UnOp::Neg => {
        // Negation works on numeric types
        let repr = self.resolve_id(rhs_ty);

        match self.tys[repr.0 as usize] {
          Ty::Infer(_) | Ty::Int { .. } | Ty::Float(_) => Some(rhs_ty),
          _ => {
            self.report(ErrorKind::TypeMismatch, span);
            None
          }
        }
      }

      UnOp::Not => {
        let rhs_bool_ty = self.bool_type();

        // Logical not requires bool
        self.unify(rhs_ty, rhs_bool_ty, span)
      }

      UnOp::BitNot => {
        // Bitwise not requires integer
        let repr = self.resolve_id(rhs_ty);

        match self.tys[repr.0 as usize] {
          Ty::Infer(_) | Ty::Int { .. } => Some(rhs_ty),
          _ => {
            self.report(ErrorKind::TypeMismatch, span);
            None
          }
        }
      }
    }
  }

  /// Infer type for a variable reference (W algorithm [VAR] rule)
  /// [VAR]: Γ(x) = σ ⊢ x : τ where τ = inst(σ)
  pub fn infer_var(&mut self, name: Symbol, span: Span) -> Option<TyId> {
    // First check polymorphic bindings (let-bound functions)
    // This implements the instantiation part of the [VAR] rule
    if let Some(ty) = self.lookup_poly(name) {
      return Some(ty);
    }

    // Then check regular bindings (monomorphic variables)
    if let Some(ty) = self.lookup_var(name) {
      return Some(ty);
    }

    self.report(ErrorKind::UndefinedVariable, span);
    None
  }

  /// Handle type annotation (e.g., x: s32)
  pub fn handle_ty_annotation(
    &mut self,
    annotated_ty: TyId,
    inferred_ty: TyId,
    span: Span,
  ) -> Option<TyId> {
    self.unify(annotated_ty, inferred_ty, span)
  }

  // === PHASE 1.5: TYPE ALIASES ===

  /// Define a type alias in the current scope.
  /// Records an undo entry for pop_scope restoration.
  pub fn define_ty_alias(&mut self, name: Symbol, ty: TyId) {
    let entry = match self.ty_aliases.get(&name) {
      Some(&old) => UndoEntry::Overwrite(name, old),
      None => UndoEntry::Insert(name),
    };

    self.alias_undo.push(entry);
    self.ty_aliases.insert(name, ty);
  }

  /// Look up a type alias
  pub fn lookup_ty_alias(&self, name: Symbol) -> Option<TyId> {
    self.ty_aliases.get(&name).copied()
  }

  /// Resolve a type name, which could be:
  /// 1. A type alias (e.g., FooBar -> u32)
  /// 2. A struct type
  /// 3. An enum type
  ///
  /// ---
  ///
  /// Returns None if the name is not found.
  pub fn resolve_ty_name(&mut self, name: Symbol) -> Option<TyId> {
    if let Some(ty) = self.lookup_ty_alias(name) {
      return Some(ty);
    }

    // Check if it's a known struct type.
    if let Some(&id) = self.ty_table.struct_intern_lookup(name) {
      return Some(self.intern_ty(Ty::Struct(id)));
    }

    // Check if it's a known enum type.
    if let Some(&id) = self.ty_table.enum_intern_lookup(name) {
      return Some(self.intern_ty(Ty::Enum(id)));
    }

    // Check if it's a registered abstract. The variant is
    // erased by the analyzer's implicit-mono lowering before
    // SIR — codegen never sees it.
    if self.is_abstract(name) {
      return Some(self.intern_ty(Ty::Abstract(name)));
    }

    None
  }

  /// Resolves `<name>` to a `Ty::Dyn(name)` type IF `name`
  /// is a registered abstract, else returns `None`. Called
  /// at parameter-parsing sites when the executor recognises
  /// the contextual `any` modifier before a type-position
  /// `Ident` — `item: any Drawable` lowers to
  /// `Ty::Dyn(Drawable)`, distinct from `item: Drawable`'s
  /// `Ty::Abstract(Drawable)` (which the implicit-mono pass
  /// erases before SIR).
  pub fn resolve_dyn_ty(&mut self, name: Symbol) -> Option<TyId> {
    if self.is_abstract(name) {
      Some(self.intern_ty(Ty::Dyn(name)))
    } else {
      None
    }
  }

  /// Resolve a type from its Symbol (already interned during tokenization)
  /// This is called during HIR execution when we encounter a type reference
  ///
  /// For builtin types, we check against well-known symbols
  /// For user-defined types, we check type aliases
  pub fn resolve_ty_symbol(
    &mut self,
    sym: Symbol,
    interner: &Interner,
  ) -> Option<TyId> {
    match interner.get(sym) {
      "s8" => Some(self.intern_ty(Ty::Int {
        signed: true,
        width: IntWidth::S8,
      })),
      "s16" => Some(self.intern_ty(Ty::Int {
        signed: true,
        width: IntWidth::S16,
      })),
      "s32" | "int" => Some(self.s32_type()),
      "s64" => Some(self.intern_ty(Ty::Int {
        signed: true,
        width: IntWidth::S64,
      })),
      "u8" => Some(self.intern_ty(Ty::Int {
        signed: false,
        width: IntWidth::U8,
      })),
      "u16" => Some(self.intern_ty(Ty::Int {
        signed: false,
        width: IntWidth::U16,
      })),
      "u32" | "uint" => Some(self.u32_type()),
      "u64" => Some(self.intern_ty(Ty::Int {
        signed: false,
        width: IntWidth::U64,
      })),
      "f32" | "float" => Some(self.f32_type()),
      "f64" => Some(self.f64_type()),
      "bool" => Some(self.bool_type()),
      "bytes" => Some(self.bytes_type()),
      "char" => Some(self.char_type()),
      "str" => Some(self.str_type()),
      "unit" | "()" => Some(self.unit_type()),
      // Concurrency built-ins. Return the ty with a fresh
      // inference variable for the element/return `T`; the
      // generic-arg parse (`<int>`) emits a `<` sequence that
      // the surrounding type-resolution path unifies against
      // this variable, pinning `T` to the concrete type.
      "Task" => {
        let ty = self.fresh_var();

        Some(self.task_type(ty))
      }
      "Tx" => {
        let ty = self.fresh_var();

        Some(self.channel_tx_type(ty))
      }
      "Rx" => {
        let ty = self.fresh_var();

        Some(self.channel_rx_type(ty))
      }
      _ => self.resolve_ty_name(sym),
    }
  }
}
impl Default for TyChecker {
  fn default() -> Self {
    Self::new()
  }
}
