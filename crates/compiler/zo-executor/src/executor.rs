use zo_checker::Checker;
use zo_constant_folding::{ConstFold, FoldResult, Operand};
use zo_error::{Error, ErrorKind};
use zo_interner::{
  DenseMap, Interner, ScopeMark, ScopedDenseMap, Sentinel, Symbol,
};
use zo_module_resolver::{
  AbstractDef, AbstractImpl, AbstractMethod, ExportedComponentBody,
  ExportedGenericBody, ExportedLiteral, ExportedTreeSlice, Slot,
};
use zo_reporter::{
  Detail, TyNames, report_error, report_error_with_detail,
  report_error_with_suggestion, report_error_with_types,
};
use zo_sir::{
  BinOp, ComputedBinding, ConditionalBinding, ImportKind, Insn, LinkEntry,
  LinkPath, LinkResolution, LinkSpec, ListBinding, ListItemCmd, LoadSource,
  NurseryKind, Sir, SpawnKind, TemplateBindings, UnOp, is_library_file_name,
};
use zo_span::Span;
use zo_template_optimizer::TemplateOptimizer;
use zo_token::{Base, InterpSegment, LiteralStore, Token};
use zo_tree::{NodeHeader, NodeValue, Tree};
use zo_ty::{Annotation, FloatWidth, IntWidth, Mutability, SelfKind, Ty, TyId};
use zo_ty_checker::{MAX_TYPE_NESTING, TyChecker};
use zo_ui_protocol::{
  Attr, ElementTag, EventKind, PropValue, StyleScope, UiCommand,
};
use zo_value::{
  AutoDrop, CaptureInfo, ClosureValue, FunDef, FunctionKind, Local, LocalKind,
  Pubness, Value, ValueId, ValueStorage,
};

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use std::cell::Cell;

/// Name prefix for synthetic closures lowered from
/// compound `{expr}` template interpolations. DCE pins
/// these via the `Insn::Template.bindings.computed`
/// side-channel; the runtime invokes them on every state
/// change to recompute the bound `UiCommand::Text`.
const TEMPLATE_INTERP_PREFIX: &str = "__interp_";

/// Output of `Executor::execute`. Bundles the SIR stream
/// plus the four sidecar artifacts every importer needs:
/// the function table, the `abstract` interface
/// definitions, the `(Abstract, Type)` impl registry, and
/// the recorded generic-body splices. Type aliased so the
/// signature stays under the rustfmt line cap and the
/// analyzer / compiler crates destructure against a
/// single nominal type.
pub struct ExecuteOutput {
  /// The typed semantic IR the execution produced.
  pub sir: Sir,
  /// Per-node type annotations, parallel to executed nodes.
  pub annotations: Vec<Annotation>,
  /// The function table THIS module defined (carries
  /// `return_type_args` for ext functions). Export
  /// extraction and folding read only these; the imported
  /// world stays with its owner (the driver).
  pub funs: Vec<FunDef>,
  /// `abstract` interface definitions.
  pub abstract_defs: HashMap<Symbol, AbstractDef>,
  /// `(Abstract, Type) -> AbstractImpl` registrations.
  pub abstract_impls: HashMap<(Symbol, Symbol), AbstractImpl>,
  /// Generic bodies recorded for cross-module splicing.
  pub generic_bodies: Vec<ExportedGenericBody>,
  /// Component body fragments recorded for cross-module
  /// instantiation.
  pub component_bodies: Vec<ExportedComponentBody>,
  /// Identifier use-span → definition-span map (LSP).
  pub use_def_map: HashMap<Span, Span>,
}

/// Instantiation depth backstop for component splices the
/// name-cycle check cannot see (pathological non-cyclic nesting).
/// Far past any real component tree; exceeding it reports
/// `CircularComponent` with the chain.
const MAX_COMPONENT_DEPTH: usize = 64;

/// Arguments a spawned callee can receive. zo passes parameter
/// `i` in the `i`-th argument register of its class, and the
/// runtime replays a spawn's arguments into those eight
/// positions. Mirrors `zo_runtime::task::SPAWN_REGISTER_ARGS`.
const SPAWN_REGISTER_ARGS: usize = 8;

/// dyld's prefix for a library that sits next to the executable.
/// Mirrors `zo_writer_macho::EXECUTABLE_PATH_PREFIX`: a local copy
/// keeps the executor free of a Mach-O dependency for one string.
const EXECUTABLE_PATH_PREFIX: &str = "@executable_path/";

/// One registered component body fragment.
#[derive(Clone)]
struct ComponentFragment {
  /// Fragment node range in this executor's tree.
  range: (usize, usize),
  /// Whether the fragment contains `<slot />`. A slotted
  /// component must always instantiate — its registration-time
  /// bake has no slot content to show.
  slot: Slot,
  /// Body-local `mut` declarations: every instantiation creates
  /// its own cells for these under synthetic per-instance names,
  /// so two `<counter />`s count independently.
  state: Vec<ComponentState>,
}

/// One body-local `mut` a component re-materializes per use site.
#[derive(Clone, Copy)]
struct ComponentState {
  /// The declared name — aliased to the synthetic per-instance
  /// name during the instantiation's body re-execution.
  name: Symbol,
  /// Snapshot of the initial value at registration (the decl's
  /// init already executed; the value store is append-only, so
  /// the id stays valid).
  value_id: ValueId,
  ty_id: TyId,
}

/// One component tag opened with children
/// (`<card title="hi"> … </card>`), awaiting its closing tag.
struct ComponentUseFrame {
  /// The component's symbol — matched against the closing tag.
  name: Symbol,
  /// The use site's attributes (props), held until the close
  /// instantiates.
  attrs: Vec<Attr>,
  /// The opening tag's span, for diagnostics at instantiation.
  tag_span: Span,
  /// `commands.len()` at the open — everything past this is the
  /// children stream.
  commands_mark: usize,
}

/// Children of one component tag, awaiting the body's `<slot />`.
struct SlotContent {
  /// The children's command stream, built in the parent's scope.
  commands: Vec<UiCommand>,
  /// The children's reactive bindings, indices relative to
  /// `commands`.
  bindings: TemplateBindings,
  /// Set when a `<slot />` consumed the content. Unconsumed
  /// children append after the instance, so a slotless component
  /// never silently drops markup.
  consumed: bool,
}

/// Index newtype: position in `Executor::funs`.
/// Reserves `u32::MAX` as the absent sentinel so a
/// `DenseMap<Symbol, FunIdx>` can store it directly with
/// no `Option` overhead.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct FunIdx(u32);

impl Sentinel for FunIdx {
  const ABSENT: FunIdx = FunIdx(u32::MAX);
}

/// Index newtype: position in `Executor::enum_defs`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct EnumIdx(u32);

impl Sentinel for EnumIdx {
  const ABSENT: EnumIdx = EnumIdx(u32::MAX);
}

/// Index newtype: position in `Executor::locals`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct LocalIdx(u32);

impl Sentinel for LocalIdx {
  const ABSENT: LocalIdx = LocalIdx(u32::MAX);
}

/// Scope frame for variable tracking.
pub struct ScopeFrame {
  /// First index in the `locals` array that belongs to
  /// this scope. `pop_scope` truncates `locals` here.
  start: u32,
  /// `ScopedDenseMap` checkpoint snapshot taken at scope
  /// entry. `pop_scope` rolls the shadow stack back to
  /// this point, restoring every outer-scope binding the
  /// inner scope shadowed.
  mark: ScopeMark,
  // TODO: WTF!? Unused — kept to avoid touching every push site.
  count: u32,
  /// Outer `pending_decl` snapshot taken at scope entry.
  /// Without this, an inner `imu y = ...` inside a block
  /// stomps the outer `imu x: T = { … };`'s pending decl,
  /// so the outer binding's `;` finalize finds nothing
  /// and `x` ends up undefined. Restored on `pop_scope`.
  saved_pending_decl: Option<PendingDecl>,
}

/// A single instantiation request recorded at call site
/// and consumed by the re-execution pass.
///
/// `(mangled, base_name, concrete_tys, closure_subs)`:
///
/// - `concrete_tys` — resolved `TyId` per `$T` in the
///   generic's declaration order (empty for non-generic
///   bases). Indexed by position.
/// - `closure_subs` — `(param_sym, closure_fn_sym)` pairs
///   for Fn-typed params specialized to concrete closures
///   (empty when no closure was passed). The re-execution
///   pass rewrites the param's local from a runtime value
///   into a `Value::Closure` binding so `param(x)` in the
///   body dispatches directly to the concrete closure.
///
/// Generic-type and closure-param instantiations share the
/// same pipeline — `concretes` drives type substitution,
/// `closure_subs` drives parameter-to-closure binding, and
/// either (or both) can be empty.
///
/// `apply_ctx` carries the receiver's struct name when
/// the instantiation is for a generic apply-method
/// (`apply Box<$T> { fun get(self) -> $T }` called as
/// `b.get()`). Re-execution sets `self.apply_context` to
/// this so the body's `Self`-type lookups + apply-level
/// `$T` resolve correctly. `None` for plain generic
/// functions.
pub(crate) struct Instantiation {
  pub mangled: Symbol,
  pub generic: Symbol,
  pub concretes: Vec<TyId>,
  pub closure_subs: Vec<(Symbol, Symbol)>,
  pub apply_ctx: Option<Symbol>,
  /// Concrete field types of the receiver for an apply method,
  /// copied from the receiver's construction-time stash. Replayed
  /// under `self` so `self.field` on a generic struct resolves to
  /// the instantiation's type instead of the shared `Ty::Infer`
  /// declaration var. Empty for plain functions and array methods.
  pub self_field_tys: Vec<TyId>,
}

/// Receiver context for monomorphizing an apply method. `apply_ctx`
/// scopes the method body's `$T`; `field_tys` are the receiver's
/// concrete field types, replayed under `self`. Both empty for a
/// plain generic function call.
pub(crate) struct MethodReceiver {
  pub apply_ctx: Option<Symbol>,
  pub field_tys: Vec<TyId>,
}

/// Inputs for emitting a call through a `Fn`-typed local
/// (a function-pointer value). Bundled into a struct so
/// `execute_indirect_call` stays within the argument-count
/// limit while carrying the callee, its resolved signature,
/// and the source spans needed for arg diagnostics.
pub(crate) struct IndirectCall {
  /// Where the code pointer comes from.
  pub callee: IndirectCallee,
  /// Number of call arguments parsed at the call site.
  pub arg_count: usize,
  /// Parameter types from the `Fn` signature.
  pub param_tys: Vec<TyId>,
  /// Return type from the `Fn` signature.
  pub return_ty: TyId,
  /// Parse-node index of the call's opening paren.
  pub lparen_idx: usize,
  /// Parse-node index of the call's closing paren.
  pub rparen_idx: usize,
}

/// The source of an indirect call's code pointer.
#[derive(Clone, Copy)]
pub(crate) enum IndirectCallee {
  /// A local binding that holds it.
  Local(Symbol),
  /// The value under the call's arguments on the stacks, such as
  /// the result of another call (`pick()(5)`).
  Value,
}

/// An open call whose callee is a value rather than a name.
struct ValueCall {
  /// Parse-node index of the call's opening paren.
  lparen_idx: usize,
  /// Depth of `sir_values` at the opening paren. The callee sits
  /// one below, the arguments from here up.
  depth: usize,
  /// Parameter types from the callee's `Fn` signature.
  param_tys: Vec<TyId>,
  /// Return type from the callee's `Fn` signature.
  return_ty: TyId,
}

/// Executor implements compile-time execution of HIR to produce SIR
///
/// Following the manifesto (line 176): "type checking is evaluation"
/// This means we execute the parse tree and produce typed SIR as output
pub struct Executor<'a> {
  /// Parse tree to execute. Cross-module generic body
  /// splices happen BEFORE construction (compiler pre-pass)
  /// so this stays read-only during execution.
  tree: &'a Tree,
  /// String interner — mutable so the executor can intern
  /// new symbols during compile-time execution (e.g.
  /// interpolation desugaring).
  interner: &'a mut Interner,
  /// Literal values from tokenization. Same pre-splice
  /// contract as `tree`.
  literals: &'a LiteralStore,
  /// When set, `Token::Ident` reads of an `imu` local
  /// whose `value_id` is a scalar literal route through
  /// the `LocalKind::Constant` re-emit branch instead of
  /// emitting a `Load`. Lets the template-interp baker
  /// reuse the executor's fold / branch / match paths to
  /// reduce `{x + y}` to a literal at template-build time.
  const_eval_mode: bool,
  /// Operand stack (4 bytes per value - just indices!)
  value_stack: Vec<ValueId>,
  /// Type stack (4 bytes per type)
  ty_stack: Vec<TyId>,
  /// Expected-type context for literal emission. Pushed when
  /// entering a site whose declared / param / return type
  /// should steer a subsequently-emitted literal's width
  /// (e.g. `imu x: s64 = ...`), popped when the site
  /// completes. `ConstInt` / `ConstFloat` emission consults
  /// the top of this stack — `Some(T)` with `T` an int/float
  /// type overrides the language default.
  expected_ty_stack: Vec<Option<TyId>>,
  /// Active call-arg contexts. Entries are pushed at LParen
  /// for user-function calls whose callee signature is
  /// known; each maintains per-arg boundary data so
  /// `maybe_advance_call_arg` can rotate the top of
  /// `expected_ty_stack` as the walker moves between args.
  /// Popped at the matching RParen.
  call_ctx_stack: Vec<CallCtx>,
  /// All values stored in side arrays
  values: ValueStorage,
  /// Block boundaries
  scope_stack: Vec<ScopeFrame>,
  /// All local variables (dense array).
  locals: Vec<Local>,
  /// `Symbol → LocalIdx` lookup for the CURRENT (innermost)
  /// binding of that name. `ScopedDenseMap` couples a
  /// `DenseMap<Symbol, LocalIdx>` for O(1) reads with a
  /// flat shadow stack (`(sym, prev_idx)` saves) so a
  /// scope pop restores every outer binding the scope
  /// shadowed. Direct array load — no hashing, no per-
  /// symbol stack of bindings.
  local_scope: ScopedDenseMap<Symbol, LocalIdx>,
  /// Builds SIR as we execute (placeholder for now)
  sir: Sir,
  /// The type checker instance (borrowed from caller).
  ty_checker: &'a mut TyChecker,
  /// Type annotations for HIR nodes
  annotations: Vec<Annotation>,
  /// Maps value_stack indices to SIR ValueIds for operands
  sir_values: Vec<ValueId>,
  /// Function definitions THIS module registers (own funs,
  /// closures, mono instantiations). The `FunIdx` space is
  /// `imported_funs` first, these after — see [`Self::fun_at`].
  funs: Vec<FunDef>,
  /// Imported function records — the shared world segment,
  /// borrowed from the driver's cumulative imports. Immutable
  /// for this module: ty ids arrive concrete (the defining
  /// module resolved them before export) and every mutating
  /// path targets own records — the borrow is what removed
  /// the per-module world clone.
  imported_funs: &'a [FunDef],
  /// `Symbol → FunIdx` lookup. Direct array load — no
  /// hashing. Maintained in lockstep with `push_fun`.
  /// Replaces the `funs.iter().find(|f| f.name == sym)`
  /// pattern that recurred at 20+ sites and made every
  /// name resolution O(|funs|).
  fun_by_name: DenseMap<Symbol, FunIdx>,
  /// Pack-qualified function lookup keyed by
  /// `(owning_pack, name)`. Populated alongside
  /// `fun_by_name` whenever a `FunDef.owning_pack` is
  /// `Some(_)`. Cross-module qualified calls
  /// (`alpha::process()`) consult this table directly so
  /// two modules can both declare `pub fun process`
  /// without colliding on the bare-name index.
  pack_fun_by_name: HashMap<(Symbol, Symbol), FunIdx>,
  /// One-shot pack hint set by the qualified-call
  /// resolution (`alpha::process()`) right before
  /// `execute_call` runs. `execute_call` reads this to
  /// pick the right `FunDef` from `pack_fun_by_name`
  /// (the bare `fun_by_name` is last-write-wins and
  /// can't disambiguate cross-module name collisions),
  /// stamps the value onto `Insn::Call.callee_pack` so
  /// codegen forms a unique label, then clears the
  /// hint. `None` selects bare-name resolution — the
  /// path every intra-module / FFI / preload call
  /// already uses.
  pending_callee_pack: Option<Symbol>,
  /// Deferred prefix unary op (`!`, `-`) when the operand
  /// is a namespaced call that hasn't resolved yet.
  pending_unop: Option<(UnOp, usize)>,
  /// Current function context (if we're inside a function)
  current_function: Option<FunCtx>,
  /// Loaded `Fn`-typed parameters → their `(function, param-index)`.
  /// Forwarding one to a C-ABI external sets its bit in
  /// `FunDef::bare_fn_param_mask`. Keyed by the load value so a
  /// *called* param isn't taken for a *forwarded* one.
  fn_typed_param_loads: HashMap<ValueId, (Symbol, u32)>,
  /// Templates built as the body value of a `-> </>` function —
  /// the component registry. `<header />` in tag position resolves
  /// here after the local-variable lookup misses. Keyed by the
  /// function's (mangled) name; the value is the `Insn::Template`
  /// id its body produced. Linear execution gives the same
  /// declaration-before-use guarantee as `::=` variables: a
  /// function registers only after its body completes, so
  /// self/mutual splices can never recurse.
  component_templates: HashMap<Symbol, ValueId>,
  /// `Insn::Template.id` → its index in `sir.instructions`.
  /// Component splicing resolves a template PER USE SITE; the
  /// old linear scan over the whole (growing) instruction
  /// stream made a 45k-component page quadratic — 3 s of the
  /// 500k-line zsx bench's 3.2 s. The stream is append-only
  /// during execution, so recorded indexes stay valid; lookups
  /// verify the hit and fall back to the scan, keeping
  /// semantics identical for any emission path that bypasses
  /// the recording site.
  template_insn_index: HashMap<ValueId, usize>,
  /// Body fragment per component function, for instantiation:
  /// `<greeting name="world" />` re-executes the range with the
  /// params bound as compile-time constants, so each use site
  /// bakes its own values and draws fresh widget ids.
  component_fragments: HashMap<Symbol, ComponentFragment>,
  /// Slot content for the instantiation in flight, innermost
  /// last: the commands + bindings built from the children of a
  /// component tag (`<card><p>…</p></card>`), in the *parent's*
  /// scope, consumed by the component body's `<slot />`.
  pending_slot: Vec<SlotContent>,
  /// Set when a fragment walk meets `<slot />` with no slot
  /// content in flight — i.e. at component *definition* time.
  /// Consumed at registration into
  /// `ComponentFragment::slot`.
  saw_slot_tag: bool,
  /// Component tags opened with children, awaiting their close
  /// tag. Stack discipline matches the tag nesting; marks index
  /// the walk-local commands vec of the fragment being built.
  slot_frames: Vec<ComponentUseFrame>,
  /// Non-zero while re-executing a component body for one use
  /// site. Suppresses component registration (the enclosing
  /// function must not re-register with an instance's template).
  instantiating: u32,
  /// Per-instantiation alias frames: the component body's state
  /// names resolve to their synthetic per-instance names
  /// (`count` → `count$3`) while the frame is live. A stack so
  /// nested instantiations compose.
  instance_aliases: Vec<HashMap<Symbol, Symbol>>,
  /// Monotonic id minting the synthetic state names.
  instance_counter: u32,
  /// Components currently being instantiated, outermost first.
  /// Local components can't recurse (registration order), but an
  /// *imported* fragment re-executes where every spliced component
  /// is already registered — without this stack, two mutually
  /// referencing imported components would expand forever at
  /// compile time.
  instantiation_stack: Vec<Symbol>,
  /// Save-stack for nested `fun` inside a function body.
  /// Mirrors the `execute_closure` pattern: when the LBrace
  /// of a nested fun takes over `current_function`, we push
  /// the outer state here; the matching RBrace pops and
  /// restores it so the outer fun can resume. Per the zo
  /// grammar, any `item` (fun, struct, enum, type, val, …)
  /// is allowed at statement level — this is the first
  /// piece that lifts the "items only at top level"
  /// limitation for `fun_decl`.
  saved_outer_funs: Vec<SavedOuterFun>,
  /// Pending function definition (waiting for LBrace)
  pending_function: Option<FunDef>,
  /// True when the pending function has `-> Type` annotation.
  pending_fn_has_return_annotation: bool,
  /// Span of the pending function's return-type annotation
  /// (the `int` in `-> int`). Secondary caret for the
  /// missing-return diagnostic.
  pending_fn_return_ty_span: Span,
  /// Span of the pending function's name identifier. Primary
  /// caret for the missing-return diagnostic — never the
  /// `fun` keyword.
  pending_fn_name_span: Span,
  /// Counter for generating unique template IDs
  template_counter: u32,
  /// Pending variable name from imu/mut for template assignment
  pending_var_name: Option<Symbol>,
  /// Counter for unique widget IDs (buttons, inputs)
  widget_counter: Cell<u32>,
  /// The pending branch contexts for control flow.
  branch_stack: Vec<BranchCtx>,
  /// Monotonically increasing counter used to mint unique
  /// names for synthetic per-branch result locals
  /// (`__branch_result_N__`). see `PLAN_BRANCH_EXPR_PHI.md`.
  branch_result_counter: u32,
  /// Skip main-loop processing until this index.
  skip_until: usize,
  /// Pending variable declaration (deferred to Semicolon).
  pending_decl: Option<PendingDecl>,
  /// Pending assignment target name (deferred to Semicolon).
  pending_assign: Option<(Symbol, Span)>,
  /// Pending compound assignment (deferred to Semicolon).
  pending_compound: Option<(Symbol, BinOp, Span)>,
  /// Receiver of a field compound assign (e.g., `self`
  /// in `self.x += 1`). Set when the target is a field,
  /// consumed by `finalize_pending_compound`.
  pending_compound_receiver: Option<Symbol>,
  /// Nested field compound assign (`a.b.c op= expr`). The
  /// one-level receiver path can't address it — the field
  /// lives in a sub-struct, not the root type. Carries the
  /// read recovered from the last `TupleIndex` so finalize
  /// emits `BinOp + FieldStore` directly, at any depth.
  /// `(base, field_idx, field_ty, old_val, op, root, span)`.
  pending_compound_field:
    Option<(ValueId, u32, TyId, ValueId, BinOp, Symbol, Span)>,
  /// Array context stack — one entry per open `[ ... ]`.
  array_ctx: Vec<ArrayCtx>,
  /// Root variable of the most recently closed index expression
  /// (`arr` for `arr[i]`). The `Eq` store handler reads it to check
  /// the root's mutability, since the array operand may not survive
  /// as a `Load(Local)` to recover the name from.
  last_index_root: Option<Symbol>,
  /// The map index a list-item handler captures (the `i` in
  /// `fn(t, i)`), set only while synthesizing that handler. A use of
  /// it lowers to a `zo_event_row` call, not an undefined var.
  list_item_index_param: Option<Symbol>,
  /// `(item_param, items_var)` while synthesizing a list-item
  /// handler, so `t` maps to `todos[zo_event_row()]`. `items_var` is
  /// also the mutable root for `t.field`'s mutability check.
  list_item_self: Option<(Symbol, Symbol)>,
  /// Pending array element assignment (deferred to Semicolon).
  /// (array_sir, index_sir, array_name, span)
  pending_array_assign: Option<(ValueId, ValueId, Symbol, Span)>,
  /// Pending compound assignment to an array element
  /// (`a[i] op= rhs`), deferred to Semicolon. Carries the
  /// array + index SIR, the already-read old value (`a[i]`),
  /// the operator, the root array name for the mutability
  /// check, the element type, and the span. Finalized as a
  /// `BinOp` + `ArrayStore` — without it the element store was
  /// dropped (silent no-op) and the stale read leaked a stray
  /// value onto the stack.
  ///
  /// (array, index, old_val, op, root, elem_ty, span)
  pending_compound_array:
    Option<(ValueId, ValueId, ValueId, BinOp, Symbol, TyId, Span)>,
  /// Pending struct field assignment `p.field = expr`,
  /// deferred to Semicolon. Without this, the assignment was
  /// a silent no-op outside `apply` methods — the LHS was
  /// pushed onto the stacks (as a `TupleIndex` read), the
  /// RHS was evaluated, and Semicolon dropped both.
  /// `(recv_sir, field_idx, field_ty, recv_name, span)`.
  pending_field_assign: Option<(ValueId, u32, TyId, Symbol, Span)>,
  /// Tuple context stack: stack_depth_at_open.
  tuple_ctx: Vec<usize>,
  /// Deferred binary operators waiting for RHS group to close.
  /// (op, lhs_value, lhs_ty, lhs_sir, node_idx)
  deferred_binops: Vec<(BinOp, ValueId, TyId, ValueId, usize)>,
  /// Deferred short-circuit logical ops waiting for RHS to
  /// be pushed onto the stacks. Each entry records the
  /// synthetic sink local and the end label emitted at the
  /// `&&`/`||` site — the RHS-finalization path stores into
  /// the sink, emits the end label, and loads the merged
  /// result. Parallel to `deferred_binops` but finalized via
  /// the φ-sink machinery instead of a plain `BinOp`.
  deferred_short_circuits: Vec<DeferredShortCircuit>,
  /// Index of the tree node the main loop is processing.
  /// `rhs_settled` reads the next node from it to decide
  /// whether a deferred short-circuit's RHS is complete.
  current_node_idx: usize,
  /// Bypass the `rhs_settled` gate for one finalization —
  /// set at the statement boundary, where any pending
  /// short-circuit's RHS must be complete.
  sc_force_finalize: bool,
  /// Receiver type + (when receiver is a bare ident) the
  /// receiver's symbol, captured at every Dot that turned
  /// out to be a method call, keyed by the Dot's tree
  /// index. `is_dot_method_call` peeks `ty_stack[len-2]`
  /// while the member ident is still on top — by the
  /// time `execute_potential_call` runs the receiver has
  /// been shifted under N call args, so the type can no
  /// longer be read off the stack uniformly. The optional
  /// symbol drives apply-method monomorphization in
  /// `execute_dot_method_call` — it's the key into
  /// `local_struct_type_args` that supplies the
  /// receiver's concrete generic args.
  dot_method_recv_ty: HashMap<usize, (TyId, Option<Symbol>)>,
  /// Counter for generating unique closure names.
  closure_counter: u32,
  /// Known enum types by name → (EnumTyId, TyId).
  enum_defs: Vec<(Symbol, zo_ty::EnumTyId, TyId)>,
  /// `Symbol → EnumIdx` lookup. Direct array load — no
  /// hashing. Maintained in lockstep with
  /// `push_enum_def`. Replaces the
  /// `enum_defs.iter().find(|e| e.0 == sym)` /
  /// `interner.get(...).to_owned()` + `==` pattern that
  /// recurred at every enum reference and match arm.
  enum_def_by_name: DenseMap<Symbol, EnumIdx>,
  /// Concrete type args from the last ext function call
  /// with a parameterized return type. Consumed by the
  /// match handler to type bindings correctly.
  /// Per-variable return type args from ext function calls.
  /// Keyed by the variable name (Symbol) that stores the
  /// call result. Used by the match handler to type bindings.
  var_return_type_args: HashMap<u32, Vec<zo_ty::Ty>>,
  /// Generic-arg list parsed from a `imu m: HashMap<K, V>`
  /// style annotation, keyed by the bound symbol's id.
  /// Drives codegen for HashMap/HashSet/Vec ::new() — the
  /// runtime needs `key_kind`/`key_sz`/`val_sz` derived
  /// from `K` and `V` at call emit time, but the type
  /// system doesn't carry per-instance generic args
  /// through to a struct's TyId. This stash bridges the
  /// gap until proper monomorphization-style instances
  /// are tracked.
  decl_annotation_args: HashMap<u32, Vec<TyId>>,
  /// Generic-parameter inference vars per struct, keyed by
  /// `StructTyId.0`. Populated at struct definition; consumed
  /// at construction to instantiate fresh per-call vars
  /// (avoids the global-substitution leak that breaks two
  /// different `Box2<...>` instantiations in the same
  /// function).
  struct_generic_params: HashMap<u32, Vec<TyId>>,
  /// Same shape as `struct_generic_params` but for enums.
  /// `Result<$T, $E>` registers `[$T, $E]` here keyed by
  /// `EnumTyId.0`. Read at variant-construction time to
  /// unify with fresh per-instance vars and stash the
  /// resolved args for the match-arm binding lookup.
  enum_generic_params: HashMap<u32, Vec<TyId>>,
  /// Concrete field types per struct construction, keyed by
  /// the bound local's `Symbol.as_u32()`. Populated when a
  /// generic struct is constructed into a `pending_decl`;
  /// consumed by the Dot field-access path so showln /
  /// codegen see the right `Ty::Str` (etc.) instead of the
  /// declaration's shared `Ty::Infer(_)`.
  local_struct_field_tys: HashMap<u32, Vec<TyId>>,
  /// Concrete generic type args per struct construction,
  /// keyed by the bound local's `Symbol.as_u32()`.
  /// `Box<int>` stores `[Ty::Int]`. Consumed by
  /// `execute_dot_method_call` to drive apply-method
  /// monomorphization — the receiver's args become the
  /// substitutions for the method's `$T`.
  local_struct_type_args: HashMap<u32, Vec<TyId>>,
  /// Stack of pending enum constructions: (enum_name,
  /// variant_disc, variant_field_count, ty_id). One entry
  /// per opened `Type::Variant(` not yet closed by its
  /// matching `)`. Stack (not Option) so nested
  /// constructions like `Outer::Wrap(Inner::A(42))` don't
  /// overwrite each other — the inner finalizes first,
  /// the outer pops at its own RParen.
  pending_enum_construct: Vec<(Symbol, u32, u32, TyId, usize)>,
  /// Current `apply Type` context — the type name being
  /// applied. Methods get mangled as `Type::method`.
  apply_context: Option<Symbol>,
  /// Set to `Some(abstract_name)` while `execute_apply`
  /// walks an `apply Abstract for Type { ... }` block.
  /// `execute_fun` reads this to stamp each inner method
  /// with `Pubness::Yes`: an interface impl IS its public
  /// surface, and the method symbols MUST ride the
  /// cross-module export channel so the importing
  /// module's `==` / `Show` dispatcher can link against
  /// them. Mirrors Rust / C# / Java: implementing a
  /// public trait method is inherently public, regardless
  /// of the lexical `pub` keyword in the source. `None`
  /// outside any apply block or inside an inherent
  /// `apply Type { ... }` (no `for`); `execute_apply`
  /// snapshots + restores around the body walk.
  apply_abstract_for: Option<Symbol>,
  /// Apply-block-level type parameter NAMES, indexed by
  /// receiver type symbol. For `apply Box<$T> { ... }`,
  /// `apply_type_params[Box] = [$T]`. Used by the
  /// instantiation pass to re-install apply-level type
  /// params before the method body re-executes — without
  /// this, `$T` references in the body's signature or
  /// expressions fail to resolve because the apply block
  /// itself is not re-entered during re-execution.
  apply_type_params: HashMap<Symbol, Vec<Symbol>>,
  /// Nested `pack` context — each entry is
  /// `(pack_name, rbrace_idx)` where `rbrace_idx` is the
  /// tree index of the pack's closing `}`. Functions
  /// declared inside get their name prefixed with the
  /// joined pack chain (`inner::inner2::hello`). The
  /// closing RBrace at a matching `rbrace_idx` pops the
  /// entry. Mirrors `apply_context` at nested-stack arity.
  pack_context: Vec<(Symbol, usize)>,
  /// Every simple pack name that has been declared
  /// anywhere in the program (e.g. `inner`, `inner2`).
  /// Needed so bare idents like `inner` and `inner2`
  /// inside `inner.inner2.hello()` are not rejected as
  /// undefined variables — they are namespace prefixes.
  /// Resolution into the mangled callee happens in
  /// `execute_potential_call`.
  pack_names: HashSet<Symbol>,
  /// Most recently declared pack at the top level — set
  /// on every `Insn::PackDecl` emission. Survives the
  /// `pack X;` → bare items pattern that empties
  /// `pack_context` after the decl. Used by
  /// `#link { ... }` to attach dylib metadata to its
  /// owning pack.
  top_pack: Option<Symbol>,
  /// Implicit pack derived from the filename for non-`lib.zo`
  /// / non-`main.zo` files. When `Some`, `execute` emits a
  /// synthetic `Insn::PackDecl` and seeds `top_pack` /
  /// `pack_context` before walking the tree — unless the
  /// tree already starts with an explicit `pack` (transitional
  /// state, removed once std files are stripped).
  implicit_pack: Option<Symbol>,
  /// `<exe-dir>/../lib/vendor` resolved once at executor
  /// construction. Used by `resolve_link_entry`'s vendor
  /// fallback to locate prebuilt dylibs the compiler
  /// distribution stages there. `None` when
  /// `current_exe()` fails (sandboxed test runners,
  /// exotic platforms) — vendor resolution then silently
  /// short-circuits.
  vendor_dir: Option<std::path::PathBuf>,
  /// Directory of the source `.zo` file being executed.
  /// Used to resolve relative path-valued template
  /// attributes (`<img src="…">`, `<script src="…">`, …)
  /// to absolute paths at attribute-build time, so the
  /// compiled binary holds CWD-independent asset
  /// references. `None` for preload packs / module
  /// imports — their content never reaches the renderer
  /// with path attributes.
  source_dir: Option<std::path::PathBuf>,
  /// Absolute path of the source file the executor is
  /// analysing. Used by `abstract_impls` to stamp each
  /// registration with its defining module so a downstream
  /// coherence error (two modules each implementing the
  /// same `(Abstract, Type)`) can render both call sites
  /// in the diagnostic. `None` for synthetic / in-memory
  /// fragments (`html_inline` etc.) where there's no
  /// on-disk source to point at.
  source_path: Option<std::path::PathBuf>,
  /// Index into the compiler's file table. `0` = entry
  /// file; `0xFFFF` = unset. Stamped onto every
  /// `Error::with_file` so the renderer resolves the
  /// span against the correct source text.
  current_file_id: u16,
  /// Convention checks (naming today) run as declarations
  /// execute — implementations live in `zo-checker` so the
  /// execution loop stays free of lint logic.
  checker: Checker,
  /// Attributes (`%% name [= literal | (arg)].`) the
  /// parser emitted just before the next item. Drained
  /// and applied when the next `FunDef` / `StructDef` /
  /// etc. is emitted. Currently only `link_name` is
  /// consumed (by `pub ffi` declarations); other names
  /// are silently ignored until their consumers land.
  pending_attributes: Vec<(Symbol, Option<Symbol>)>,
  /// Global compile-time constants (`val` at module level).
  /// Visible from all functions.
  global_constants: Vec<Local>,
  /// Position in `global_constants` of the first constant of
  /// each name: an identifier that is no local resolves here
  /// without a walk of the list.
  global_constant_index: HashMap<Symbol, usize>,
  /// Pack-qualified constant lookup keyed by
  /// `(owning_pack, name)`. Populated alongside
  /// `global_constants` when `top_pack` is `Some(_)`.
  /// Enables `os::ENOENT` style access on `val` decls.
  pack_constants: HashMap<(Symbol, Symbol), usize>,
  /// Active type parameters: `$T → TyId`. Set during
  /// generic function definition, cleared after.
  type_params: Vec<(Symbol, TyId)>,
  /// Levels of tuple and function types the type being read is
  /// nested in. Each level is one call of the resolver, so the
  /// count is what keeps a type nested without bound from
  /// overflowing the stack.
  type_syntax_depth: u32,
  /// Generic constraints: `$T: Eq` maps the type param name
  /// to the abstract name(s). Verified at call site by
  /// `register_mono_instantiation`. The `Vec` shape supports
  /// multi-bound syntax (`<$T: Eq + Show>`); a single bound
  /// is just a one-element vec.
  type_constraints: HashMap<Symbol, Vec<Symbol>>,
  /// Per-function counter for synthetic `$__T<n>` parameters
  /// minted when a parameter is annotated `item: Eq`. Reset
  /// at every `execute_fun` so each function starts at 0;
  /// cross-function uniqueness comes from the
  /// `<pack>__<fn>__$__T<n>` prefix, not the counter.
  implicit_param_counter: u32,
  /// Generic type aliases: `type Pair<$T> = ($T, $T);` →
  /// `(params, body)` where `params` are the original
  /// inference vars minted at definition and `body` is the
  /// alias body containing those same vars. At each use
  /// site (e.g. `Pair<int>`), we substitute params with
  /// the concrete args (or fresh vars) so the shared body
  /// vars never get bound globally — that global bind is
  /// what would make a second `Pair<str>` after `Pair<int>`
  /// fail with a spurious type mismatch.
  generic_aliases: HashMap<Symbol, (Vec<TyId>, TyId)>,
  /// Counter for synthetic closures minted to host
  /// template `{expr}` interpolations. Each `{…}` lowers
  /// to a `__interp_<n>` closure that captures referenced
  /// `mut` locals and returns the expression's value, so
  /// any zo expression (ternaries, if-as-expr, function
  /// calls, match-as-expr) composes the way it would in a
  /// regular let-binding init position. The runtime
  /// invokes the closure on each state change to recompute
  /// the text.
  template_interp_counter: u32,
  /// Tree range `(start, end_exclusive)` of each generic
  /// function's whole declaration (from `Fun` through the
  /// closing `}`). Populated at `execute_fun` time for any
  /// function that has `<$T>` parameters. Consumed by the
  /// instantiation pass to re-execute the body per
  /// concrete-type substitution — producing fresh SIR
  /// directly instead of cloning-and-rewriting the generic
  /// form's SIR.
  generic_tree_ranges: HashMap<Symbol, (u32, u32)>,
  /// Pre-splice tree length. Set by `with_imports` when at
  /// least one cross-module generic body was spliced; the
  /// main pass / prescan caps at this value so spliced
  /// bodies are visited only by the re-execute pass.
  /// `None` when no splice happened — the loops fall back
  /// to `self.tree.nodes.len()`.
  splice_boundary: Option<usize>,
  /// Generic body subtrees harvested at recording time —
  /// cloned `(NodeHeader, Span, sparse NodeValue)` triples
  /// keyed by mangled name. Drained by
  /// `take_generic_bodies` so the importing module can
  /// splice each body into its own tree at
  /// `with_imports` time. Empty until the first
  /// `execute_apply_block`/`execute_fun` records a generic.
  recorded_generic_bodies: Vec<ExportedGenericBody>,
  /// Component body fragments (`pub fun … -> </>`) recorded for
  /// export — the importer splices each into its own tree so
  /// `<header />` can instantiate a component defined here.
  recorded_component_bodies: Vec<ExportedComponentBody>,
  /// Name override applied to the next `execute_fun` call.
  /// Used by the instantiation pass: re-executing a generic
  /// parses the same `Fun` node, which would emit the
  /// generic name again; setting this overrides that to the
  /// mangled name (e.g. `are_equal__Point`).
  mono_name_override: Option<Symbol>,
  /// Generic instantiation requests captured during call
  /// resolution. Each entry is `(mangled, generic_name,
  /// subs)` where `subs` are the type substitutions
  /// (old inference var → concrete TyId) for the
  /// instantiation. Drained by the instantiation pass,
  /// which re-executes the generic's tree range with
  /// those substitutions bound in the ty_checker.
  pending_instantiations: Vec<Instantiation>,
  /// Mangled names whose body SIR has already been emitted
  /// via re-execution — dedup guard against repeated call
  /// sites and recursive generics.
  reexecuted_instantiations: HashSet<Symbol>,
  /// Buffered closure SIR instructions. Closures emit
  /// their FunDef + body here during execution. Flushed
  /// to `self.sir` after the enclosing function's Return
  /// so DCE sees them as separate, non-nested functions.
  deferred_closures: Vec<Insn>,
  /// Parse-node indices for `deferred_closures`, kept 1:1 so
  /// the flush preserves `Sir`'s node-idx/instruction
  /// alignment (resolved to spans with the rest at the end).
  deferred_closure_node_idxs: Vec<u32>,
  /// RParen index of a pending call detected via operator-
  /// skipping at LParen (`Ident Op LParen`). The main loop
  /// suppresses deferred binops until this RParen is reached,
  /// preventing call args from being consumed by the operator.
  pending_call_rparen: Option<usize>,
  /// Open direct-call depth. Incremented at every `is_call`
  /// LParen (when LParen is preceded by a function ident),
  /// decremented at the matching RParen. Used by
  /// `apply_deferred_short_circuit` to distinguish
  ///   `a || f(x)` — SC deferred *outside* the call; finalize
  ///   must wait until the call result is on the stack; and
  ///   `f(a || b)` — SC deferred *inside* the call; finalize
  ///   must happen before the call collects its args.
  /// Without this, both cases look identical by stack depth
  /// alone and the SC captures the wrong value.
  direct_call_depth: u32,
  /// Open calls whose callee is a value, innermost last.
  value_calls: Vec<ValueCall>,
  /// Integer constants whose value did not fit their type when
  /// they were emitted or retyped. A negation or a later typing
  /// can still make one fit, so each is judged once the whole
  /// tree is executed.
  doubtful_int_consts: Vec<ValueId>,
  /// Integer constants a `0b`, `0o` or `0x` literal produced.
  /// Such a constant spells the bits of its type.
  radix_int_consts: Vec<ValueId>,
  /// Pending stylesheet commands collected from `$:` blocks.
  /// Injected into the next `Insn::Template`'s commands.
  pending_styles: Vec<UiCommand>,
  /// Reactive bindings collected during template execution,
  /// consumed when emitting `Insn::Template`. Split into text
  /// and attribute bindings so the runtime can dispatch each
  /// kind to the right patch path.
  template_bindings: zo_sir::TemplateBindings,
  /// Abstract definitions: `abstract Show { fun show(self); }`
  abstract_defs: HashMap<Symbol, AbstractDef>,
  /// Abstract implementations: `apply Show for Rect { ... }`
  /// Maps (abstract_name, target_type_name) → registration
  /// record. The value carries the method symbols plus the
  /// defining-site span + module path so the importer can
  /// raise a precise `DuplicateAbstractImpl` diagnostic on
  /// collision. See [`AbstractImpl`] for the full schema.
  abstract_impls: HashMap<(Symbol, Symbol), AbstractImpl>,
  /// Maps each identifier use-span to its definition-span.
  use_def_map: HashMap<Span, Span>,
  /// Signature-only pre-scan flag. When true, `execute_fun`
  /// registers the `FunDef` in `self.funs` and returns before
  /// any body-level state is touched (no `pending_function`,
  /// no scope push, no param-locals). Enables forward
  /// references between mutually recursive functions — call
  /// resolution in the main pass can look up callee
  /// signatures regardless of source order.
  prescan_only: bool,
  /// Open nursery scopes, one entry per lexically-active
  /// `nursery { }` block. Each entry is `(label, rbrace_idx)`
  /// — the `label` is the unique ID threaded through
  /// `NurseryBegin` / `NurseryEnd`; `rbrace_idx` is the tree
  /// index of the matching `}` that triggers the close.
  /// `spawn` checks `!self.nursery_stack.is_empty()`
  /// so orphan spawns outside a nursery raise an error.
  nursery_stack: Vec<(u32, usize)>,
  /// Set when a `Token::Spawn` introducer is entered and
  /// cleared as soon as the enclosed call finalizes — at
  /// which point the executor emits `TaskSpawn` instead of
  /// `Call`. The tuple is `(spawn_node_idx, rparen_idx,
  /// kind)`: the first two let the call-emission path
  /// recognize the redirect; `kind` distinguishes the
  /// two-tier spawn — `Green` (scheduler-multiplexed)
  /// vs `Thread` (fresh OS thread via `spawn thread
  /// fn()`).
  pending_spawn: Option<(usize, usize, SpawnKind)>,
  /// The current function's reactive cells — the `mut` outer locals
  /// a closure writes. A free reference to one stays a `Load Local`
  /// (codegen rewrites to `_zo_state_get*`) instead of a by-value
  /// capture. Recomputed at each function-body entry by
  /// `collect_reactive_cells`; shipped to codegen as `state_vars`.
  reactive_cells: HashSet<Symbol>,
  /// Captured-variable name → capture index, set only while a
  /// capturing closure's BODY is lowered. A reference to one of
  /// these names emits `Load Capture(i)` (read from the env box)
  /// instead of `Load Local`, since captures are not parameters
  /// under the env-last ABI.
  active_closure_captures: HashMap<Symbol, u32>,
}

/// Deferred short-circuit operator, finalized when the RHS
/// expression has fully materialized on the stacks. See
/// `execute_logical_binop` and `apply_deferred_short_circuit`
/// for the control-flow shape.
///
/// Finalization requires *three* depth markers to avoid
/// capturing transient stack values that land mid-RHS
/// (e.g. a function-call arg being pushed before the call
/// itself emits) — the RHS is "done" only when we're back
/// at the pre-op stack/tuple/call depth and one new value
/// sits on top of the stacks.
struct DeferredShortCircuit {
  /// Synthetic `__branch_result_N__` local receiving both
  /// the LHS (already stored at the op site) and the RHS
  /// (stored on finalization) — mirrors the ternary φ sink.
  sink: Symbol,
  /// Label emitted after the RHS store, reached directly
  /// from the LHS short-circuit path.
  end_label: u32,
  /// `bool` type id, cached to avoid re-looking it up.
  bool_ty: TyId,
  /// `sir_values.len()` right after the LHS was popped, at
  /// the op site. The RHS is "on top" only when the stack
  /// reaches `pre_rhs_depth + 1`.
  pre_rhs_depth: usize,
  /// `tuple_ctx.len()` at defer time. Only finalize when the
  /// tuple context has returned to at most this depth —
  /// otherwise an inner tuple/group element push would be
  /// stolen as the RHS.
  pre_tuple_ctx_len: usize,
  /// `direct_call_depth` at defer time. Mirrors
  /// `pre_tuple_ctx_len` but for function-call scopes,
  /// which don't push `tuple_ctx`. Prevents premature
  /// finalization when the RHS *is* a call: args get pushed
  /// while inside the call, and firing on the first arg
  /// would capture it instead of the call result.
  pre_direct_call_depth: u32,
}

/// Active user-call context tracked during arg evaluation.
/// Pushed onto `call_ctx_stack` at an LParen that opens a
/// user-function call, popped at the matching RParen.
///
/// Lets each argument subexpression be evaluated with the
/// callee's corresponding param type on top of
/// `expected_ty_stack`, so bare literals inside a call
/// adopt the right width even when no enclosing
/// declaration constrains them.
struct CallCtx {
  /// Callee param types in declaration order. Empty for
  /// zero-arg callees (in which case no expected-type
  /// frames are pushed).
  param_tys: Vec<TyId>,
  /// Node indices where each argument subexpression starts.
  /// `arg_starts[0]` is the first node after the opening
  /// LParen; subsequent entries are the first node after
  /// each top-level comma inside the call.
  arg_starts: Vec<usize>,
  /// Node index of the matching RParen that closes this
  /// call. Used by the RParen handler to pop the context
  /// without having to rescan.
  rparen_idx: usize,
  /// Arg whose subexpression is currently on top of
  /// `expected_ty_stack`. Starts at 0 (pushed at LParen);
  /// advanced by `maybe_advance_call_arg` when the walker
  /// crosses the next arg's start index.
  arg_idx: usize,
}

/// Parameters for `emit_nested_enum_pattern`. Bundled to
/// dodge clippy's `too_many_arguments` lint and to make
/// caller call-sites read like a destructuring pattern.
struct NestedEnumPatCtx<'a> {
  field_index: u32,
  field_ty: TyId,
  pat_start: usize,
  pat_end: usize,
  next_arm_label: u32,
  arm_bindings: &'a mut u32,
  int_ty: TyId,
}

/// Parameters for `emit_struct_pattern_arm` —
/// match-arm dispatch for `Type { field, field: lit, .. }`.
struct StructPatArmCtx<'a> {
  scrutinee_sym: Option<Symbol>,
  scrutinee_ty: TyId,
  pat_idx: usize,
  arrow_idx: usize,
  next_arm_label: u32,
  arm_bindings: &'a mut u32,
}

/// Shared type-id bundle for every derive-attribute synth.
///
/// Carries the `Json` struct's symbol and TyId (looked up
/// against the loaded `core::json` preload) plus the three
/// primitive TyIds the synth emits literally: `str` for
/// keys, `int` for counters and discriminants, `bool` for
/// branch conditions and `Json::set` returns.
///
/// Built once per top-level synth in `json_derive_ctx`
/// and threaded by `&` through the per-field helpers so
/// each helper's signature stays under the arg-count
/// limit.
#[derive(Clone, Copy)]
struct DeriveCtx {
  json_sym: Symbol,
  json_ty_id: TyId,
  str_ty: TyId,
  int_ty: TyId,
  bool_ty: TyId,
}

/// Per-variant scope for `emit_enum_from_json_construct`
/// — the enum's interned name + TyId + the synth's
/// `__derive_j` local symbol. Bundled so the construct
/// helper's signature stays under the arg-count limit
/// once `DeriveCtx` already accounts for the shared
/// primitive TyIds.
#[derive(Clone, Copy)]
struct EnumFromJsonCtx {
  enum_name: Symbol,
  enum_ty_id: TyId,
  j_local_sym: Symbol,
}

/// Deferred variable declaration, finalized at Semicolon.
/// One entry per open `[ ... ]`. Tracks whether we're
/// indexing or building a literal, the SIR-value-stack
/// depth at `[`, the receiver name (for indexing), and the
/// SIR-value-stack position recorded if `Token::Ellipsis`
/// was seen — needed to expand `[v...]` / `[v...n]` into a
/// flat `Insn::ArrayLiteral` at `]`.
struct ArrayCtx {
  is_indexing: bool,
  depth: usize,
  array_name: Option<Symbol>,
  ellipsis_at: Option<usize>,
}

struct PendingDecl {
  name: Symbol,
  is_mutable: bool,
  is_constant: bool,
  pubness: Pubness,
  /// Explicit type annotation, if provided.
  annotated_ty: Option<TyId>,
  /// Source span of the declaration (for error reporting).
  span: Span,
  /// Snapshot of `sir.instructions.len()` taken in
  /// `begin_decl` — bounds any post-finalize scan over
  /// the init expression's emitted insns. Replaces a
  /// magic-window scan that could silently miss the
  /// init's `Insn::ArrayLiteral` and re-introduce the
  /// macOS realloc-on-stack UB.
  init_start_idx: usize,
  /// `Some(names)` for tuple-pattern destructuring
  /// (`imu (a, b, c) := expr;`); each name binds the
  /// corresponding tuple element. `None` for the
  /// regular single-name path. The lead `name` field
  /// is unused when this is `Some`.
  tuple_pattern: Option<Vec<Symbol>>,
}
impl<'a> Executor<'a> {
  /// Creates a new [`Executor`] instance.
  pub fn new(
    tree: &'a Tree,
    interner: &'a mut Interner,
    literals: &'a LiteralStore,
    ty_checker: &'a mut TyChecker,
  ) -> Self {
    let capacity = tree.nodes.len();

    Self {
      tree,
      interner,
      literals,
      const_eval_mode: false,
      value_stack: Vec::with_capacity(capacity / 4),
      ty_stack: Vec::with_capacity(capacity / 4),
      expected_ty_stack: Vec::new(),
      call_ctx_stack: Vec::new(),
      values: ValueStorage::new(capacity),
      scope_stack: Vec::with_capacity(32),
      locals: Vec::with_capacity(capacity / 10),
      sir: Sir::new(),
      ty_checker,
      annotations: Vec::with_capacity(capacity),
      sir_values: Vec::with_capacity(capacity / 4),
      funs: Vec::with_capacity(capacity / 100), // Estimate function count
      imported_funs: &[],
      fun_by_name: DenseMap::new(),
      pack_fun_by_name: HashMap::default(),
      pending_callee_pack: None,
      pending_unop: None,
      local_scope: ScopedDenseMap::new(),
      current_function: None,
      fn_typed_param_loads: HashMap::default(),
      component_templates: HashMap::default(),
      template_insn_index: HashMap::default(),
      component_fragments: HashMap::default(),
      pending_slot: Vec::new(),
      saw_slot_tag: false,
      slot_frames: Vec::new(),
      instantiating: 0,
      instance_aliases: Vec::new(),
      instance_counter: 0,
      instantiation_stack: Vec::new(),
      saved_outer_funs: Vec::new(),
      pending_function: None,
      pending_fn_has_return_annotation: false,
      pending_fn_return_ty_span: Span::ZERO,
      pending_fn_name_span: Span::ZERO,
      template_counter: 0,
      pending_var_name: None,
      widget_counter: Cell::new(0),
      branch_stack: Vec::with_capacity(8),
      nursery_stack: Vec::with_capacity(4),
      pending_spawn: None,
      reactive_cells: HashSet::default(),
      active_closure_captures: HashMap::default(),
      branch_result_counter: 0,
      skip_until: 0,
      pending_decl: None,
      pending_assign: None,
      pending_compound: None,
      pending_compound_receiver: None,
      pending_compound_field: None,
      array_ctx: Vec::new(),
      last_index_root: None,
      list_item_index_param: None,
      list_item_self: None,
      pending_array_assign: None,
      pending_compound_array: None,
      pending_field_assign: None,
      tuple_ctx: Vec::new(),
      deferred_binops: Vec::new(),
      deferred_short_circuits: Vec::new(),
      current_node_idx: 0,
      sc_force_finalize: false,
      dot_method_recv_ty: HashMap::default(),
      closure_counter: 0,
      enum_defs: Vec::new(),
      enum_def_by_name: DenseMap::new(),
      var_return_type_args: HashMap::default(),
      decl_annotation_args: HashMap::default(),
      struct_generic_params: HashMap::default(),
      enum_generic_params: HashMap::default(),
      local_struct_field_tys: HashMap::default(),
      local_struct_type_args: HashMap::default(),
      generic_tree_ranges: HashMap::default(),
      splice_boundary: None,
      recorded_generic_bodies: Vec::new(),
      recorded_component_bodies: Vec::new(),
      mono_name_override: None,
      pending_instantiations: Vec::new(),
      reexecuted_instantiations: HashSet::default(),
      pending_enum_construct: Vec::new(),
      apply_context: None,
      apply_abstract_for: None,
      apply_type_params: HashMap::default(),
      pack_context: Vec::new(),
      pack_names: HashSet::default(),
      top_pack: None,
      implicit_pack: None,
      vendor_dir: zo_host_paths::first_existing_lib_dir("vendor"),
      source_dir: None,
      source_path: None,
      current_file_id: 0xFFFF,
      checker: Checker::new(),
      pending_attributes: Vec::new(),
      global_constants: Vec::new(),
      global_constant_index: HashMap::default(),
      pack_constants: HashMap::default(),
      type_params: Vec::new(),
      type_syntax_depth: 0,
      type_constraints: HashMap::default(),
      implicit_param_counter: 0,
      generic_aliases: HashMap::default(),
      template_interp_counter: 0,
      deferred_closures: Vec::new(),
      deferred_closure_node_idxs: Vec::new(),
      pending_call_rparen: None,
      direct_call_depth: 0,
      value_calls: Vec::new(),
      doubtful_int_consts: Vec::new(),
      radix_int_consts: Vec::new(),
      pending_styles: Vec::new(),
      template_bindings: TemplateBindings::default(),
      abstract_defs: HashMap::default(),
      abstract_impls: HashMap::default(),
      use_def_map: HashMap::default(),
      prescan_only: false,
    }
  }

  /// Top-of-stack expected type, filtered to integer kinds.
  /// Returns `None` if the stack is empty, the top frame is
  /// `None`, or the top is a non-integer type (e.g. a struct
  /// annotation on an aggregate-init). Used by the integer
  /// literal arm to pick a `TyId` that matches the enclosing
  /// declaration / argument / return context before falling
  /// back to the language default (`int_type()`).
  fn peek_expected_int_ty(&self) -> Option<TyId> {
    let expected = self.expected_ty_stack.last().copied().flatten()?;

    match self.ty_checker.resolve_ty(expected) {
      Ty::Int { .. } => Some(expected),
      _ => None,
    }
  }

  /// Float counterpart to [`peek_expected_int_ty`]. Matches
  /// `Ty::Float` only; any non-float expected type yields
  /// `None` so the literal falls back to `f64_type()`.
  fn peek_expected_float_ty(&self) -> Option<TyId> {
    let expected = self.expected_ty_stack.last().copied().flatten()?;

    match self.ty_checker.resolve_ty(expected) {
      Ty::Float(_) => Some(expected),
      _ => None,
    }
  }

  /// Drops a literal to single precision. Every `f32`-typed
  /// constant goes through here: literals parse as f64, and an
  /// `f32` carrying f64 precision would make `0.1 as f32 == 0.1`
  /// hold and a literal disagree with the same number narrowed
  /// at run time.
  fn round_to_single(value: f64) -> f64 {
    (value as f32) as f64
  }

  /// The value a float constant of type `ty_id` carries: the
  /// parsed f64 for every width but `f32`, which rounds through
  /// [`Self::round_to_single`].
  fn float_literal_value(&self, value: f64, ty_id: TyId) -> f64 {
    match self.ty_checker.resolve_ty(ty_id) {
      Ty::Float(FloatWidth::F32) => Self::round_to_single(value),
      _ => value,
    }
  }

  /// Opens a call context at an LParen whose callee resolves
  /// to a user [`FunDef`] in `self.funs`. Walks the tree
  /// between the LParen and its matching RParen to pin down
  /// each argument's start index (first node after the
  /// LParen, then first node after each top-level comma),
  /// pushes the [`CallCtx`] onto `call_ctx_stack`, and
  /// primes `expected_ty_stack` with arg 0's param type.
  ///
  /// No-op (returns without pushing) when:
  /// - The callee name can't be resolved to a local FunDef
  ///   (closures, externals — they go through the old path).
  /// - The callee has zero params (nothing to constrain).
  /// - The matching RParen is missing from the stream
  ///   (malformed tree — earlier stages will report it).
  fn begin_call_ctx(&mut self, lparen_idx: usize) {
    let Some(ident_idx) = self.resolve_call_target(lparen_idx) else {
      return;
    };

    let Some(NodeValue::Symbol(name)) = self.node_value(ident_idx) else {
      return;
    };

    // `Type::name(` names a function registered as `Type::name`.
    // Looked up by `name` alone it is not found, and its literal
    // arguments keep the default type.
    let qualified = self.type_qualified_callee(ident_idx, name);

    let Some(fun_def) = qualified
      .and_then(|symbol| self.find_fun(symbol))
      .or_else(|| self.find_fun(name))
    else {
      return;
    };

    let param_tys: Vec<TyId> =
      fun_def.params.iter().map(|(_, ty)| *ty).collect();

    if param_tys.is_empty() {
      return;
    }

    self.open_call_ctx(lparen_idx, param_tys);
  }

  /// The symbol `Type::name` when the identifier at `ident_idx`
  /// follows `Type ::`, where `Type` is a type name or `Self`.
  fn type_qualified_callee(
    &mut self,
    ident_idx: usize,
    name: Symbol,
  ) -> Option<Symbol> {
    if ident_idx < 2
      || self.tree.nodes[ident_idx - 1].token != Token::ColonColon
    {
      return None;
    }

    let type_name = match self.tree.nodes[ident_idx - 2].token {
      Token::Ident => match self.node_value(ident_idx - 2) {
        Some(NodeValue::Symbol(symbol)) => symbol,
        _ => return None,
      },
      Token::SelfUpper => self.apply_context?,
      _ => return None,
    };

    let qualified = format!(
      "{}::{}",
      self.interner.get(type_name),
      self.interner.get(name),
    );

    Some(self.interner.intern(&qualified))
  }

  /// Push a [`CallCtx`] for the call that opens at `lparen_idx`
  /// and prime `expected_ty_stack` with its first parameter
  /// type. With no `param_tys` every argument is evaluated with
  /// no expected type, which keeps the type a surrounding
  /// declaration expects from reaching the arguments.
  fn open_call_ctx(&mut self, lparen_idx: usize, param_tys: Vec<TyId>) {
    // Scan forward from `lparen_idx + 1` to the matching
    // RParen. Track paren depth so only commas at the call's
    // own level advance the arg pointer.
    let mut arg_starts: Vec<usize> = Vec::with_capacity(param_tys.len());

    arg_starts.push(lparen_idx + 1);

    let mut depth: i32 = 1;
    let mut rparen_idx: Option<usize> = None;
    let mut i = lparen_idx + 1;
    let total = self.tree.nodes.len();

    while i < total && depth > 0 {
      match self.tree.nodes[i].token {
        Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
        Token::RParen | Token::RBracket | Token::RBrace => {
          depth -= 1;

          if depth == 0 {
            rparen_idx = Some(i);

            break;
          }
        }
        Token::Comma if depth == 1 => {
          arg_starts.push(i + 1);
        }
        _ => {}
      }

      i += 1;
    }

    let Some(rparen_idx) = rparen_idx else {
      return;
    };

    // Prime the expected-ty stack with arg 0's param type
    // (if we have one). `maybe_advance_call_arg` handles
    // subsequent args.
    let first_expected = param_tys.first().copied();

    self.call_ctx_stack.push(CallCtx {
      param_tys,
      arg_starts,
      rparen_idx,
      arg_idx: 0,
    });
    self.expected_ty_stack.push(first_expected);
  }

  /// Rotates the top of `expected_ty_stack` when the tree
  /// walker steps onto the first node of the next argument
  /// in an active call. Called from the top of
  /// [`execute_node`] for every node.
  ///
  /// A no-op when no call is active, when we've already
  /// advanced past the last boundary, or when `idx` doesn't
  /// match the next arg's start. Pops the previous arg's
  /// expected type and pushes the new one (or `None` if the
  /// call was given more args than its signature has — the
  /// arity check fires later).
  fn maybe_advance_call_arg(&mut self, idx: usize) {
    let next_expected = {
      let Some(ctx) = self.call_ctx_stack.last_mut() else {
        return;
      };
      let next_arg_idx = ctx.arg_idx + 1;

      if next_arg_idx >= ctx.arg_starts.len() {
        return;
      }

      if idx != ctx.arg_starts[next_arg_idx] {
        return;
      }

      ctx.arg_idx = next_arg_idx;
      ctx.param_tys.get(next_arg_idx).copied()
    };

    self.expected_ty_stack.pop();
    self.expected_ty_stack.push(next_expected);
  }

  /// Closes the active call context if `idx` matches its
  /// recorded RParen. Pops the final arg's expected type
  /// plus the [`CallCtx`] itself. No-op otherwise (RParen
  /// of a tuple literal, enum constructor, etc.).
  fn end_call_ctx(&mut self, idx: usize) {
    let pop_it = matches!(
      self.call_ctx_stack.last(),
      Some(ctx) if ctx.rparen_idx == idx
    );

    if pop_it {
      self.call_ctx_stack.pop();
      self.expected_ty_stack.pop();
    }
  }

  /// Upsert a function definition into `self.funs`. Replaces
  /// any existing entry with the same name in place so pre-
  /// scan-registered signatures get updated with real
  /// `body_start` values during the main pass (and re-
  /// executed generic instantiations overwrite their stub).
  fn push_or_replace_fun(&mut self, def: FunDef) {
    // An imported name (`fun_at_mut` returns `None`) is
    // shadowed by pushing an own record — `push_fun` rebinds
    // `fun_by_name`, and the shared segment stays untouched.
    if let Some(idx) = self.fun_by_name.get(def.name)
      && let Some(slot) = self.fun_at_mut(idx)
    {
      *slot = def;
    } else {
      self.push_fun(def);
    }
  }

  /// Checks if the node immediately before `idx` is `Token::Pub`.
  fn is_pub(&self, idx: usize) -> bool {
    self.tree.is_pub_at(idx)
  }

  /// Checks if `Token::Test` appears among the modifier
  /// nodes preceding `idx`.
  fn is_test(&self, idx: usize) -> bool {
    self.tree.is_test_at(idx)
  }

  /// Gets the value associated with a node (if any).
  fn node_value(&self, node_idx: usize) -> Option<NodeValue> {
    self.tree.value(node_idx as u32)
  }

  /// Pop one slot from each of the three stacks that travel together through
  /// expression execution runtime value id, type id, SIR value id. Returns
  /// `None` if any stack is empty, leaving the others untouched — callers
  /// treat that as "nothing to do" and early-return.
  fn pop_stack_triple(&mut self) -> Option<(ValueId, TyId, ValueId)> {
    match (
      self.value_stack.pop(),
      self.ty_stack.pop(),
      self.sir_values.pop(),
    ) {
      (Some(v), Some(t), Some(s)) => Some((v, t, s)),
      _ => None,
    }
  }

  /// Report `CapturingClosureAsFnPointer` for the `i`-th explicit
  /// call argument. The argument's parse node sits at
  /// `lparen_idx + 1 + i*2` (args interleave with commas); fall
  /// back to the call's `(` span if it's out of range.
  fn report_capturing_closure_arg(&mut self, i: usize, lparen_idx: usize) {
    let arg_node = lparen_idx + 1 + i * 2;
    let span = self
      .tree
      .spans
      .get(arg_node)
      .copied()
      .unwrap_or(self.tree.spans[lparen_idx]);

    self.report(ErrorKind::CapturingClosureAsFnPointer, span);
  }

  /// The element type of a `[]T` array type, or the type itself
  /// when it isn't an array. Codegen's float/width selection keys
  /// on the element type (a `Ty::Float`-range id), so array
  /// mutators carry the element type, not the array type.
  fn array_elem_ty(&mut self, arr_ty: TyId) -> TyId {
    if let Ty::Array(aid) = self.ty_checker.kind_of(arr_ty)
      && let Some(at) = self.ty_checker.ty_table.array(aid)
    {
      at.elem_ty
    } else {
      arr_ty
    }
  }

  /// Extracts a symbol's string value from a node, owned.
  fn symbol_str(&self, idx: usize) -> String {
    self
      .node_value(idx)
      .and_then(|value| match value {
        NodeValue::Symbol(s) => Some(self.interner.get(s).to_owned()),
        _ => None,
      })
      .unwrap_or_default()
  }

  /// Gets the variable name from an imu/mut declaration
  fn get_var_name(&self, start_idx: usize, end_idx: usize) -> Option<Symbol> {
    // Look for the Ident token after imu/mut
    for idx in (start_idx + 1)..end_idx {
      if let Some(node) = self.tree.nodes.get(idx)
        && node.token == Token::Ident
        && let Some(NodeValue::Symbol(sym)) = self.node_value(idx)
      {
        return Some(sym);
      }
    }

    None
  }

  /// Gets type from a type value (if any).
  fn ty_value(&self, value_id: ValueId) -> Option<TyId> {
    let idx = value_id.0 as usize;

    if idx < self.values.kinds.len() {
      match self.values.kinds[idx] {
        Value::Type => {
          let type_idx = self.values.indices[idx] as usize;

          self.values.types.get(type_idx).copied()
        }
        _ => None,
      }
    } else {
      None
    }
  }

  /// Look up a local variable (if any). Returns the
  /// innermost (most-recent) binding for `name`.
  fn lookup_local(&self, name: Symbol) -> Option<&Local> {
    self
      .lookup_local_idx(name)
      .map(|i| &self.locals[i as usize])
  }

  /// Index into `self.locals` for the innermost binding of
  /// `name`, if any. Single direct array load — no
  /// hashing.
  fn lookup_local_idx(&self, name: Symbol) -> Option<u32> {
    self.local_scope.get(name).map(|LocalIdx(i)| i)
  }

  /// Push a new local AND record the displaced binding on
  /// the shadow stack. Every `self.locals.push` site must
  /// go through here — direct pushes bypass the index and
  /// re-introduce the linear-find regression.
  fn push_local(&mut self, local: Local) {
    let idx = LocalIdx(self.locals.len() as u32);
    let name = local.name;

    self.locals.push(local);
    self.local_scope.push(name, idx);
  }

  /// Push a new scope. Snapshots the shadow stack so
  /// `pop_scope` can roll every binding pushed in this
  /// scope back to its outer-scope value. Also takes the
  /// current `pending_decl` so an inner `imu`/`mut`/`val`
  /// can't stomp the outer one (block-as-expression case:
  /// `imu x = { imu y = 10; y * 2 };` — without this,
  /// inner `y`'s decl overwrites outer `x`'s pending and
  /// the outer `;` finalize finds nothing).
  fn push_scope(&mut self) {
    self.scope_stack.push(ScopeFrame {
      start: self.locals.len() as u32,
      mark: self.local_scope.checkpoint(),
      count: 0,
      saved_pending_decl: self.pending_decl.take(),
    });
  }

  /// Pops a scope, truncates `locals`, rolls the shadow
  /// stack back so each outer binding is restored, and
  /// puts the saved outer `pending_decl` back in place so
  /// the binding the block was initializing can finalize
  /// against the block's tail value.
  fn pop_scope(&mut self) {
    self.pop_scope_impl(true);
  }

  /// Pop a scope WITHOUT emitting affine drops. Used for loop
  /// scopes: a loop body's owned locals have per-iteration
  /// lifetime, but the loop scope is popped once, after the
  /// loop, at `end_label`. A drop there is reached on the
  /// zero-iteration path (where the local was never declared)
  /// and frees only the final iteration's value — both wrong.
  /// v1 leaves loop-body locals to manual free (or leak);
  /// per-iteration auto-drop is a follow-up. Inner `{ }` blocks
  /// inside the loop still drop normally (per iteration).
  fn pop_scope_no_drops(&mut self) {
    self.pop_scope_impl(false);
  }

  fn pop_scope_impl(&mut self, drops: bool) {
    if let Some(frame) = self.scope_stack.pop() {
      // Affine RAII: a block that falls through frees the
      // owned locals it introduced before they leave scope.
      // Emitted BEFORE the truncate, while the locals are
      // still live. The `pop_scope`s that run after a function's
      // `Return` (body/param teardown) land past the return and
      // are removed as unreachable by DCE — no double free.
      if drops {
        self.emit_owned_drops(frame.start as usize);
      }

      self.local_scope.rollback_to(frame.mark);
      self.locals.truncate(frame.start as usize);
      // No-op when the inner scope still has its own
      // pending decl (broken / incomplete declaration in
      // an error-recovery path) — preserves the inner's
      // partial state so the outer error reporter doesn't
      // resurrect a stale outer decl on top of it.
      if self.pending_decl.is_none() {
        self.pending_decl = frame.saved_pending_decl;
      }
    }
  }

  /// The owned, non-borrow locals in `locals[from..]` eligible
  /// for a scope-exit drop, in reverse declaration order (last
  /// declared freed first). Only `auto_drop` `Variable`s
  /// qualify — parameters, `self`, and borrow bindings (match
  /// payloads, loop variables) alias a value owned elsewhere
  /// and are never dropped here. Droppability by *type* is
  /// decided at emit time (it needs `&mut` type resolution);
  /// reading only `locals` lets this compose with an
  /// outstanding `current_function` borrow at the
  /// implicit-return site.
  fn owned_drop_targets(locals: &[Local], from: usize) -> Vec<(Symbol, TyId)> {
    if from >= locals.len() {
      return Vec::new();
    }

    locals[from..]
      .iter()
      .rev()
      .filter(|local| {
        local.local_kind == LocalKind::Variable
          && local.auto_drop == AutoDrop::Yes
      })
      .map(|local| (local.name, local.ty_id))
      .collect()
  }

  /// Emit an `Insn::Drop` for each owned local in
  /// `locals[from..]` whose type carries a destructor. Takes the
  /// executor's `sir` / `locals` / `ty_checker` as disjoint
  /// borrows so it composes with an outstanding
  /// `current_function` or branch `ctx` borrow at the
  /// implicit-return and ternary-return sites — where a `&mut
  /// self` method call could not. Only named aggregates
  /// (`Struct`/`Enum`) can own a destructor, so a marker is
  /// emitted for those only; the ownership pass later resolves or
  /// elides it. `kind_of` resolves inference vars so a
  /// freshly-bound `Vec` reads as a `Struct`.
  fn emit_drops_into(
    sir: &mut Sir,
    locals: &[Local],
    ty_checker: &mut TyChecker,
    from: usize,
  ) {
    for (name, ty_id) in Self::owned_drop_targets(locals, from) {
      if matches!(ty_checker.kind_of(ty_id), Ty::Struct(_) | Ty::Enum(_)) {
        sir.emit(Insn::Drop { local: name, ty_id });
      }
    }
  }

  /// Scope-exit drops for `self.locals[from..]`.
  fn emit_owned_drops(&mut self, from: usize) {
    Self::emit_drops_into(&mut self.sir, &self.locals, self.ty_checker, from);
  }

  /// The current function's base locals index — its first scope
  /// (`scope_depth`). Drops at a `return` span every open scope
  /// from here.
  fn fn_drop_base(&self) -> usize {
    self
      .current_function
      .as_ref()
      .and_then(|cf| self.scope_stack.get(cf.scope_depth))
      .map(|frame| frame.start as usize)
      .unwrap_or(0)
  }

  /// Emit drops for every owned local live at a `return`, across
  /// all of the current function's open scopes. A `return`
  /// exits the whole function, so the trailing `pop_scope`
  /// teardown lands past the `Return` (unreachable, DCE-removed)
  /// — the live locals must be freed here instead. Parameters
  /// within the base scope are skipped by the `Variable` filter.
  fn emit_return_drops(&mut self) {
    let base = self.fn_drop_base();

    self.emit_owned_drops(base);
  }

  /// Append a function definition AND record its name in
  /// `fun_by_name`. Every `self.funs.push` site must go
  /// through here — direct pushes bypass the index and
  /// re-introduce the linear-find regression.
  ///
  /// @note — when `def.owning_pack` is `Some(_)`, the
  /// fun also lands in `pack_fun_by_name` so qualified
  /// cross-module calls can disambiguate two modules
  /// that declare the same bare name. The bare index
  /// last-write-wins for cross-module collisions, but
  /// qualified resolution bypasses it via the pack key.
  fn push_fun(&mut self, def: FunDef) {
    let idx = FunIdx(self.imported_funs_len() + self.funs.len() as u32);
    let name = def.name;
    let owning_pack = def.owning_pack;

    self.funs.push(def);
    self.fun_by_name.insert(name, idx);

    if let Some(pack) = owning_pack {
      self.pack_fun_by_name.insert((pack, name), idx);
    }
  }

  /// O(1) lookup: returns the `FunDef` for `name`, or
  /// `None` if no function by that name has been pushed.
  /// Direct array load — no hashing.
  fn find_fun(&self, name: Symbol) -> Option<&FunDef> {
    self.fun_by_name.get(name).and_then(|idx| self.fun_at(idx))
  }

  /// The number of imported records leading the `FunIdx` space.
  fn imported_funs_len(&self) -> u32 {
    self.imported_funs.len() as u32
  }

  /// The `FunDef` at `idx`, dispatching on the segment split:
  /// the imported world sits first, own records after.
  fn fun_at(&self, FunIdx(i): FunIdx) -> Option<&FunDef> {
    let imported_len = self.imported_funs_len();

    if i < imported_len {
      self.imported_funs.get(i as usize)
    } else {
      self.funs.get((i - imported_len) as usize)
    }
  }

  /// Mutable access to an OWN record — `None` for an imported
  /// index. The shared segment is immutable; a caller that can
  /// legitimately reach an imported record must treat `None` as
  /// "already carried by the export" (its defining module ran
  /// the same discovery over its own body).
  fn fun_at_mut(&mut self, FunIdx(i): FunIdx) -> Option<&mut FunDef> {
    let imported_len = self.imported_funs_len();

    if i < imported_len {
      None
    } else {
      self.funs.get_mut((i - imported_len) as usize)
    }
  }

  /// O(1) membership test — replaces
  /// `self.funs.iter().any(|f| f.name == name)`.
  fn has_fun(&self, name: Symbol) -> bool {
    self.fun_by_name.contains(name)
  }

  /// Resolve the owning pack of a registered fun. Every
  /// `Insn::Call` emit site reads this to stamp
  /// `callee_pack` so codegen routes to the correct
  /// body when two modules share a bare name. Returns
  /// `None` for unknown names (closure-only indirect
  /// dispatch, intrinsics emitted before registration)
  /// AND for funs whose `value::FunDef.owning_pack` is
  /// `None` (`main`, FFI extern symbols, preload-
  /// injected helpers).
  fn callee_pack_of(&self, name: Symbol) -> Option<Symbol> {
    self.find_fun(name).and_then(|f| f.owning_pack)
  }

  /// Materialize `callee`'s code address as a SIR value via
  /// `Insn::FnAddr`. This is how a non-capturing `Fn()`
  /// operand becomes a real runtime pointer (`s64`), so it
  /// flows unchanged through bindings and across the C-ABI
  /// FFI boundary (e.g. into `zo_pool_spawn`). A call site
  /// that can statically devirtualize (`g()`) ignores this
  /// value, so the emitted `FnAddr` is dead there and DCE
  /// reclaims it.
  fn emit_fn_addr(&mut self, callee: Symbol) -> ValueId {
    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let callee_pack = self.callee_pack_of(callee);

    self.sir.emit(Insn::FnAddr {
      dst,
      callee,
      callee_pack,
    })
  }

  /// Materialize a capturing closure VALUE — a tagged pointer to
  /// a heap box `{ code_ptr, cap_0, … }` — via `Insn::MakeClosure`.
  /// The captured SSA values are boxed alongside the code pointer,
  /// so the closure is storable in a local / struct field / array
  /// row and invoked through `CallIndirect`.
  fn emit_make_closure(
    &mut self,
    callee: Symbol,
    captures: Vec<ValueId>,
  ) -> ValueId {
    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let callee_pack = self.callee_pack_of(callee);

    self.sir.emit(Insn::MakeClosure {
      dst,
      callee,
      callee_pack,
      captures,
    })
  }

  /// True when `value` is a closure that captured at least
  /// one variable. A capturing closure owns a heap environment
  /// (the tagged box), so it cannot become a bare function
  /// pointer when a `Fn()` operand flows into a real-address
  /// position — a C-ABI external argument, where the runtime
  /// calls it as `extern "C" fn()` with no tag-test and no env.
  fn is_capturing_closure(&self, value: ValueId) -> bool {
    self
      .values
      .closure_of(value)
      .is_some_and(|cv| !cv.captures.is_empty())
  }

  /// Pack-qualified lookup. Resolves `<pack>::<name>` to
  /// the `FunDef` declared in `pack`, bypassing the
  /// bare-name index. Two modules can both expose a
  /// `pub fun process` and stay disambiguated here even
  /// though `fun_by_name` only retains the last write.
  fn find_fun_in_pack(&self, pack: Symbol, name: Symbol) -> Option<&FunDef> {
    self
      .pack_fun_by_name
      .get(&(pack, name))
      .and_then(|idx| self.fun_at(*idx))
  }

  /// Pack-qualified membership test. Same disambiguation
  /// guarantee as `find_fun_in_pack`.
  fn has_fun_in_pack(&self, pack: Symbol, name: Symbol) -> bool {
    self.pack_fun_by_name.contains_key(&(pack, name))
  }

  /// Append an enum definition AND record its name in
  /// `enum_def_by_name`. Every push site must go through
  /// here.
  fn push_enum_def(&mut self, entry: (Symbol, zo_ty::EnumTyId, TyId)) {
    let idx = EnumIdx(self.enum_defs.len() as u32);
    let name = entry.0;

    self.enum_defs.push(entry);
    self.enum_def_by_name.insert(name, idx);
  }

  /// O(1) lookup: returns the `(name, EnumTyId, TyId)`
  /// entry for `name`, or `None` if no enum by that name
  /// has been registered. Direct array load — no hashing.
  fn find_enum(&self, name: Symbol) -> Option<(Symbol, zo_ty::EnumTyId, TyId)> {
    self
      .enum_def_by_name
      .get(name)
      .and_then(|EnumIdx(i)| self.enum_defs.get(i as usize).copied())
  }

  /// O(1) membership test for an enum name — replaces
  /// `enum_defs.iter().any(|e| e.0 == sym)`.
  fn has_enum(&self, name: Symbol) -> bool {
    self.enum_def_by_name.contains(name)
  }

  /// Eagerly interns an imported `ExportedEnum` into this
  /// executor's TyChecker + emits the matching
  /// `Insn::EnumDef`. Idempotent — second-+ imports of
  /// the same enum (re-export chains) short-circuit on
  /// `has_enum`.
  ///
  /// Why fresh inference vars for variant fields:
  /// generic enums like `Option<$T>` ship with raw `$T`
  /// markers; the executor monomorphises at call sites
  /// by binding fresh vars to concrete types. The
  /// `push_scope` / `pop_scope` bracket isolates these
  /// vars from function-body HM generalization so a
  /// ternary unifying `Option<int>` and `Option<str>`
  /// doesn't accidentally fix `$T`.
  fn intern_imported_enum(&mut self, en: &zo_module_resolver::ExportedEnum) {
    if self.has_enum(en.name) {
      return;
    }

    self.ty_checker.push_scope();

    let fresh_variants: Vec<(Symbol, u32, Vec<TyId>)> = en
      .variants
      .iter()
      .map(|(name, disc, fields)| {
        let pf: Vec<TyId> =
          fields.iter().map(|_| self.ty_checker.fresh_var()).collect();
        (*name, *disc, pf)
      })
      .collect();

    self.ty_checker.pop_scope();

    let ety_id = self
      .ty_checker
      .ty_table
      .intern_enum(en.name, &fresh_variants);
    let ty_id = self.ty_checker.intern_ty(zo_ty::Ty::Enum(ety_id));

    self.push_enum_def((en.name, ety_id, ty_id));

    self.sir.emit(Insn::EnumDef {
      name: en.name,
      ty_id,
      variants: fresh_variants,
      pubness: zo_value::Pubness::No,
    });
  }

  /// Records the source-file directory. Path-typed
  /// template attributes (e.g. `<img src="…">`) are
  /// resolved against it at attribute-build time, so the
  /// compiled binary holds CWD-independent absolute paths.
  pub fn with_source_dir(mut self, dir: std::path::PathBuf) -> Self {
    self.source_dir = Some(dir);
    self
  }

  /// Records the absolute path of the source file the
  /// analyzer is processing. Stamped into each
  /// `abstract_impls` entry at registration so a
  /// downstream coherence error can point at both
  /// defining modules by name. See [`AbstractImpl`].
  pub fn with_source_path(mut self, path: std::path::PathBuf) -> Self {
    self.source_path = Some(path);
    self
  }

  /// Records the implicit pack name (file basename) for
  /// files that are packs by default. `execute` synthesizes
  /// a `pack <name>;` declaration before walking the tree,
  /// unless the source already begins with an explicit
  /// `pack` (transition state — std files retain explicit
  /// packs until Phase 8 of the module-system rewrite
  /// strips them).
  pub fn with_implicit_pack(mut self, name: Symbol) -> Self {
    self.implicit_pack = Some(name);
    self
  }

  /// Tags every error emitted by this executor with the
  /// given file ID so the renderer resolves spans against
  /// the correct source text.
  pub fn with_file_id(mut self, file_id: u16) -> Self {
    self.current_file_id = file_id;
    self.ty_checker.set_file_id(file_id);
    self
  }

  /// Pre-populates `pack_names` with packs the caller has
  /// already compiled and merged into the SIR (typically
  /// preload's transitive loads — `io`, `vec`, `map`, …).
  /// Without this, the user file's qualified call sites
  /// (`io::showln(...)`) miss the pack-name check and
  /// report `Undefined variable`.
  pub fn with_in_scope_packs(mut self, names: Vec<Symbol>) -> Self {
    for name in names {
      self.pack_names.insert(name);
    }
    self
  }

  /// Reports an error tagged with this executor's file.
  fn report(&self, kind: ErrorKind, span: Span) {
    report_error(Error::with_file(kind, span, self.current_file_id));
  }

  /// Reports an error with a secondary span, tagged with
  /// this executor's file.
  fn report_secondary(&self, kind: ErrorKind, span: Span, secondary: Span) {
    report_error(Error::with_file_and_secondary(
      kind,
      span,
      secondary,
      self.current_file_id,
    ));
  }

  /// Source span of the expression that produced `value`,
  /// or `None` for a synthetic / sentinel value with no
  /// defining instruction. The diagnostic path uses it to
  /// blame the conflicting value in a type mismatch.
  fn span_of_value(&self, value: ValueId) -> Option<Span> {
    self
      .sir
      .node_of_value(value)
      .and_then(|node| self.tree.spans.get(node as usize).copied())
  }

  /// Build a `TypeMismatch` with `primary` as the main caret
  /// and `secondary` as a second caret — dropping the secondary
  /// when its span is absent (`Span::ZERO`), e.g. for a closure
  /// whose name or return type was never captured.
  fn type_mismatch_error(&self, primary: Span, secondary: Span) -> Error {
    if secondary == Span::ZERO {
      Error::with_file(ErrorKind::TypeMismatch, primary, self.current_file_id)
    } else {
      Error::with_file_and_secondary(
        ErrorKind::TypeMismatch,
        primary,
        secondary,
        self.current_file_id,
      )
    }
  }

  /// Report a type mismatch between two values, pointing the
  /// primary caret at `primary.value` and the secondary at
  /// `secondary.value`, and naming each value's type. Falls
  /// back to `fallback` for whichever value has no
  /// recoverable source span.
  fn report_value_mismatch(
    &self,
    primary: MismatchValue,
    secondary: MismatchValue,
    fallback: Span,
  ) {
    let primary_span = self.span_of_value(primary.value).unwrap_or(fallback);
    let secondary_span =
      self.span_of_value(secondary.value).unwrap_or(fallback);

    let error = Error::with_file_and_secondary(
      ErrorKind::TypeMismatch,
      primary_span,
      secondary_span,
      self.current_file_id,
    );

    report_error_with_types(
      error,
      TyNames {
        primary: primary.ty_name.into(),
        secondary: secondary.ty_name.into(),
      },
    );
  }

  /// Human display name for a type — `int`, `str`, a struct /
  /// enum's name, etc. Used to name the conflicting types in
  /// a mismatch diagnostic. `&self` (via `kind_of_ro`) so it
  /// composes with an active `FunCtx` borrow.
  fn ty_display_name(&self, ty_id: TyId) -> String {
    let resolved = self.ty_checker.kind_of_ro(ty_id);

    if let Some(name) = Self::primitive_ty_display_str(&resolved) {
      return name.to_owned();
    }

    match resolved {
      Ty::Struct(sid) => self
        .ty_checker
        .ty_table
        .struct_ty(sid)
        .map(|s| self.interner.get(s.name).to_owned())
        .unwrap_or_else(|| "?".to_owned()),
      Ty::Enum(eid) => self
        .ty_checker
        .ty_table
        .enum_ty(eid)
        .map(|e| self.interner.get(e.name).to_owned())
        .unwrap_or_else(|| "?".to_owned()),
      Ty::Array(aid) => match self.ty_checker.ty_table.array(aid) {
        Some(arr) => {
          let elem = self.ty_checker.kind_of_ro(arr.elem_ty);

          match Self::primitive_ty_display_str(&elem) {
            Some(name) => format!("[]{name}"),
            None => "[]".to_owned(),
          }
        }
        None => "array".to_owned(),
      },
      Ty::Unit => "unit".to_owned(),
      _ => "?".to_owned(),
    }
  }

  /// Render a callee's signature for a diagnostic help line,
  /// e.g. `add(a: int, b: int) -> int`. Pre-rendered in the
  /// executor because it needs the interner and ty-checker the
  /// reporter doesn't have.
  fn render_signature(&self, func: &FunDef) -> String {
    let params: Vec<String> = func
      .params
      .iter()
      .map(|(name, ty)| {
        format!(
          "{}: {}",
          self.interner.get(*name),
          self.ty_display_name(*ty)
        )
      })
      .collect();

    format!(
      "{}({}) -> {}",
      self.interner.get(func.name),
      params.join(", "),
      self.ty_display_name(func.return_ty),
    )
  }

  /// Render a `Fn(param_tys) -> return_ty` signature for a
  /// function-pointer value. Used by the indirect-call
  /// diagnostics where there is no named `FunDef` to render.
  fn render_fn_ty_signature(
    &self,
    param_tys: &[TyId],
    return_ty: TyId,
  ) -> String {
    let params: Vec<String> = param_tys
      .iter()
      .map(|ty| self.ty_display_name(*ty))
      .collect();

    format!(
      "Fn({}) -> {}",
      params.join(", "),
      self.ty_display_name(return_ty),
    )
  }

  /// Report an undefined variable, attaching the closest
  /// in-scope name as a `did you mean …?` suggestion when one
  /// is near enough to be a likely typo.
  fn report_undefined_variable(&self, name: Symbol, span: Span) {
    let error = Error::with_file(
      ErrorKind::UndefinedVariable,
      span,
      self.current_file_id,
    );

    match self.suggest_variable(name) {
      Some(suggestion) => report_error_with_suggestion(error, &suggestion),
      None => report_error(error),
    };
  }

  /// Closest in-scope variable name to `name` by edit
  /// distance, if one is near enough to be a likely typo.
  /// Candidates are the live locals — out-of-scope and
  /// shadowed bindings are skipped.
  fn suggest_variable(&self, name: Symbol) -> Option<String> {
    let target = self.interner.get(name);
    let mut best: Option<(usize, &str)> = None;

    for local in &self.locals {
      if local.name == name || !self.local_scope.contains(local.name) {
        continue;
      }

      let candidate = self.interner.get(local.name);
      let distance = levenshtein(target, candidate);

      // A typo is a small edit relative to the longer name;
      // scale the bound by length so short names stay strict.
      let threshold = (target.len().max(candidate.len()) / 3).max(1);

      if distance <= threshold
        && best.is_none_or(|(best_distance, _)| distance < best_distance)
      {
        best = Some((distance, candidate));
      }
    }

    best.map(|(_, name)| name.to_owned())
  }

  /// Emit `Insn::PackDecl`, mark the pack name in scope,
  /// and seed `top_pack`. Returns `true` when the name was
  /// new — callers can branch on the return to decide
  /// whether to report `DuplicateDefinition`. Single point
  /// of truth shared by the implicit-pack synthesis at
  /// `execute()` entry and `execute_pack` for inline
  /// `pack X { ... }` declarations.
  fn register_pack(&mut self, name: Symbol, pubness: Pubness) -> bool {
    let fresh = self.pack_names.insert(name);

    self.top_pack = Some(name);
    self.sir.emit(Insn::PackDecl { name, pubness });

    fresh
  }

  /// True when the file declares its own pack explicitly
  /// at the top — implicit-pack synthesis must skip to
  /// avoid `DuplicateDefinition`. Delegates to the
  /// reusable `Tree::top_level_starts_with`, which accepts
  /// a leading `Token::Pub` for `pub pack`.
  fn tree_starts_with_pack(&self) -> bool {
    self.tree.top_level_starts_with(Token::Pack)
  }

  /// Return `true` for attribute names whose values are
  /// filesystem paths and should be resolved against the
  /// source file's directory at attribute-build time.
  ///
  /// Only `src` today; future `href`, `poster`, `srcset`,
  /// etc. would join this list. Centralising the check
  /// keeps the four attribute-emission paths (`Token::
  /// String`, `Token::InterpString`, `Token::LBrace`
  /// single-ident, `Token::LBrace` general expression)
  /// agreeing on what "path-typed" means.
  fn is_path_typed_attr(name: &str) -> bool {
    name == "src"
  }

  /// Normalise an attribute value. For path-typed names
  /// (see `is_path_typed_attr`), join against the source
  /// directory and canonicalise; otherwise pass through
  /// unchanged.
  fn normalise_attr_value(&self, name: &str, raw: String) -> String {
    if !Self::is_path_typed_attr(name) {
      return raw;
    }

    self.resolve_asset_path(&raw)
  }

  /// Resolve a path-valued template attribute (e.g.
  /// `<img src="…">`'s `src`) against the source file's
  /// directory. Leaves the value untouched when:
  ///
  /// - we don't know the source dir (preload pack, test
  ///   harness — those don't reach the renderer);
  /// - the value is already absolute (Mach-O / POSIX-rooted);
  /// - the value is an `http(s)://` / `data:` URL;
  /// - the candidate joined path doesn't exist on disk
  ///   (don't silently rewrite a legitimately-relative
  ///   runtime asset — leave it for the renderer's loader
  ///   to surface).
  fn resolve_asset_path(&self, raw: &str) -> String {
    let dir = match &self.source_dir {
      Some(d) => d,
      None => return raw.to_string(),
    };
    let p = std::path::Path::new(raw);

    if p.is_absolute()
      || raw.starts_with("http://")
      || raw.starts_with("https://")
      || raw.starts_with("data:")
    {
      return raw.to_string();
    }

    let candidate = dir.join(p);

    if candidate.exists()
      && let Ok(canon) = candidate.canonicalize()
    {
      return canon.to_string_lossy().into_owned();
    }

    raw.to_string()
  }

  /// Drains the generic-body snapshots recorded during this
  /// executor's run so the compiler can hand them to
  /// `extract_exports`. Each call empties the buffer — a
  /// second call returns an empty vec.
  ///
  /// @note — captured at the same site that inserts into
  /// `generic_tree_ranges`; see PLAN_CROSS_MODULE_GENERICS
  /// for the splice protocol.
  /// Clone a tree subrange into the portable export shape —
  /// nodes, spans, sparse node values, and literal payloads the
  /// importer replays into its own `LiteralStore`. `None` (with a
  /// diagnostic at the range start) when the range carries a
  /// store-backed literal the wire format can't ship yet
  /// (interp/regex range tables).
  fn export_tree_slice(
    &mut self,
    range_start: u32,
    range_end: u32,
  ) -> Option<ExportedTreeSlice> {
    let nodes =
      self.tree.nodes[range_start as usize..range_end as usize].to_vec();
    let spans =
      self.tree.spans[range_start as usize..range_end as usize].to_vec();

    let mut node_values = Vec::new();
    let mut literal_payloads = Vec::new();

    for idx in range_start..range_end {
      let Some(value) = self.tree.value(idx) else {
        continue;
      };

      node_values.push((idx, value));

      // Snapshot the literal payload so the importer can re-push
      // it into its own `LiteralStore`. The defining module's
      // store is gone by the time `with_imports` runs — without
      // capture, the cloned `NodeValue::Literal(i)` dereferences
      // off the END of the importer's store and decodes garbage.
      // v1 covers primitive literals; interp / regex carry range
      // tables and reject loudly until a follow-up handles them.
      if let NodeValue::Literal(literal_idx) = value {
        let token = self.tree.nodes[idx as usize].token;
        let payload = match token {
          Token::Int => ExportedLiteral::Int(
            self.literals.int_literals[literal_idx as usize],
          ),
          Token::Float => ExportedLiteral::Float(
            self.literals.float_literals[literal_idx as usize],
          ),
          Token::Char => ExportedLiteral::Char(
            self.literals.char_literals[literal_idx as usize],
          ),
          Token::String => ExportedLiteral::StringSym(
            self.literals.string_literals[literal_idx as usize],
          ),
          Token::Bytes => ExportedLiteral::Bytes(
            self.literals.bytes_literals[literal_idx as usize],
          ),
          _ => {
            let span = self.tree.spans[range_start as usize];

            self.report(ErrorKind::UnsupportedGenericLiteral, span);

            return None;
          }
        };

        literal_payloads.push((idx, payload));
      }
    }

    Some(ExportedTreeSlice {
      nodes,
      spans,
      node_values,
      literal_payloads,
      origin_start: range_start,
    })
  }

  pub fn take_generic_bodies(&mut self) -> Vec<ExportedGenericBody> {
    std::mem::take(&mut self.recorded_generic_bodies)
  }

  /// Pre-populates the executor with imported function
  /// definitions and constants so they're available during
  /// execution.
  ///
  /// Pre-load every cross-module symbol the executor needs
  /// to resolve user references. Consumes the bundle by
  /// value — the executor owns the data from here on, so
  /// the driver's prior `mod_imports = ctx.imports.clone()`
  /// per-module dance is gone.
  pub fn with_imports(
    mut self,
    imports: Option<&'a zo_module_resolver::ImportedSymbols>,
    spliced: zo_module_resolver::SplicedImports,
  ) -> Self {
    let zo_module_resolver::SplicedImports {
      generic_bodies: spliced_bodies,
      component_bodies: spliced_components,
    } = spliced;

    if let Some(world) = imports {
      self.fun_by_name.clear();
      self.pack_fun_by_name.clear();

      for (i, def) in world.funs.iter().enumerate() {
        let idx = FunIdx(i as u32);

        self.fun_by_name.insert(def.name, idx);

        if let Some(pack) = def.owning_pack {
          self.pack_fun_by_name.insert((pack, def.name), idx);
        }
      }

      self.imported_funs = &world.funs;

      for (i, v) in world.vars.iter().enumerate() {
        let lit = world.var_literals.get(i).cloned().flatten();

        let v = if let Some(ref exported_lit) = lit {
          use zo_module_resolver::ExportedLiteral;

          let value_id = match exported_lit {
            ExportedLiteral::Int(n) => self.values.store_int(*n),
            ExportedLiteral::Float(f) => self.values.store_float(*f),
            ExportedLiteral::StringSym(s) => self.values.store_string(*s),
            ExportedLiteral::Char(c) => self.values.store_int(*c as u64),
            ExportedLiteral::Bytes(b) => self.values.store_int(*b as u64),
          };

          Local { value_id, ..*v }
        } else {
          *v
        };

        if let Some(pack) = v.owning_pack {
          let gc_idx = self.global_constants.len();
          self.global_constants.push(v);
          self.global_constant_index.entry(v.name).or_insert(gc_idx);
          self.pack_constants.insert((pack, v.name), gc_idx);
        }

        self.push_local(v);
      }
      for (sym, def) in &world.abstract_defs {
        // Mirror `execute_abstract`: register with the type
        // checker so cross-module `item: Eq` resolves
        // correctly even when `Eq` was declared in a
        // different module than the consumer.
        self.ty_checker.register_abstract(*sym);
        self.abstract_defs.insert(*sym, def.clone());
      }

      // Coherence enforcement lives in the driver
      // (`compiler.rs::fold_imports_into`) where every import
      // path can see the union and raise
      // `DuplicateAbstractImpl` against both defining sites.
      // By the time the entries land here, the driver has
      // already merged + checked; a plain extend is safe.
      for (key, impl_) in &world.abstract_impls {
        self.abstract_impls.insert(*key, impl_.clone());
      }

      // Eagerly intern every imported enum (Option / Result /
      // Event / Color / …) so the TyId is in `enum_defs`
      // before any reference can fire. The old lazy path —
      // stash in `pending_imported_enums`, intern at first
      // `execute_enum_access` — silently broke codegen when
      // an `pub ffi foo() -> Option<int>` declaration
      // referenced the enum without ever taking the
      // dot-access path that triggered the intern. The
      // shared `session.ty_checker` makes eager interning
      // safe across modules: every analyzer sees the same
      // TyId table, so a second module importing the same
      // enum hits the `has_enum` short-circuit and reuses
      // the first registration.
      for enum_export in &world.enums {
        self.intern_imported_enum(enum_export);
      }

      // Eagerly intern imported structs so the prescan can
      // resolve imported types in function signatures.
      for st in &world.structs {
        self.ty_checker.ty_table.intern_struct(st.name, &st.fields);
      }
    }

    // Cross-module generic body splices ran in the compiler
    // pre-pass (`splice_generic_bodies`), which mutated the
    // shared `Tree` / `LiteralStore` we now hold by `&`.
    // Here we just register the post-splice ranges in the
    // standard mono re-execute lookup tables — the body
    // nodes themselves are already at `range` in
    // `self.tree`.
    //
    // The earliest spliced range's start doubles as the
    // boundary the main pass / prescan caps at, so the
    // spliced bodies are visited only by the re-execute
    // pass, never by the outer walk.
    let generic_starts = spliced_bodies.iter().map(|b| b.range.0 as usize);
    let component_starts =
      spliced_components.iter().map(|b| b.range.0 as usize);

    if let Some(min_start) = generic_starts.chain(component_starts).min() {
      self.splice_boundary = Some(min_start);
    }

    // Imported component fragments register straight into the
    // component registry — `<header />` instantiates them by
    // re-executing the spliced range, exactly like a component
    // defined in this module.
    for entry in &spliced_components {
      self.component_fragments.insert(
        entry.name,
        ComponentFragment {
          range: (entry.range.0 as usize, entry.range.1 as usize),
          slot: entry.slot,
          state: Vec::new(),
        },
      );
    }

    for entry in spliced_bodies {
      self.generic_tree_ranges.insert(entry.name, entry.range);
      self
        .apply_type_params
        .insert(entry.apply_context, entry.type_params);
    }

    self
  }

  /// Walks the Tree in signature-only mode and registers
  /// every top-level `fun` in `self.funs`. Enables forward
  /// references: when the main pass later encounters a call
  /// to a function defined lexically below, the callee's
  /// signature is already in `funs` and resolution succeeds
  /// without reordering source.
  ///
  /// Scope: top-level free functions only. Methods inside
  /// `apply Type { ... }` and closure bodies are not
  /// pre-scanned — mutual recursion across apply blocks or
  /// between closures needs a follow-up (declaration-
  /// collection pass that honors apply context).
  /// Tree length BEFORE any cross-module body splice. The
  /// main-pass / prescan loops cap at this value so spliced
  /// generic bodies (which sit at the tail) are visited only
  /// by the re-execute pass, not the outer walk.
  fn original_tree_len(&self) -> usize {
    self.splice_boundary.unwrap_or(self.tree.nodes.len())
  }

  /// Phase 0: forward-register every top-level struct and
  /// enum NAME so phase 1 (signature prescan) can resolve
  /// types like `Request` in `Fn(Request) -> Response`.
  /// Placeholders only — the main pass fills field layouts
  /// via the idempotent `intern_struct` / `intern_enum`
  /// update path.
  fn prescan_type_declarations(&mut self) {
    let n = self.original_tree_len();
    let mut depth = 0i32;

    for idx in 0..n {
      let tok = self.tree.nodes[idx].token;

      match tok {
        Token::LBrace => depth += 1,
        Token::RBrace => depth -= 1,
        Token::Struct | Token::Enum if depth == 0 => {
          let name_idx = idx + 1;

          if name_idx < n
            && self.tree.nodes[name_idx].token == Token::Ident
            && let Some(NodeValue::Symbol(name)) = self.node_value(name_idx)
          {
            if tok == Token::Struct {
              self.ty_checker.ty_table.intern_struct(name, &[]);
            } else {
              self.ty_checker.ty_table.intern_enum(name, &[]);
            }
          }
        }
        _ => {}
      }
    }
  }

  fn prescan_fun_signatures(&mut self) {
    self.prescan_type_declarations();
    self.prescan_only = true;

    let n = self.original_tree_len();
    let mut idx = 0;
    let mut seen_fun = false;
    // Set once a function or an `apply` block is passed: a body
    // above a type may build that type, so the type needs its
    // fields before the main pass reaches its declaration.
    let mut seen_body = false;
    // Track brace depth so we only register funs at the
    // top level — not funs inside `apply`, `struct`,
    // `abstract`, or a closure body.
    let mut block_depth = 0i32;

    while idx < n {
      let tok = self.tree.nodes[idx].token;

      // Forward-register type definitions that appear AFTER
      // the first function so field layouts, variant tables,
      // and return types resolve inside function bodies.
      if block_depth == 0
        && matches!(tok, Token::Struct | Token::Enum | Token::Abstract)
        && seen_body
      {
        let header = self.tree.nodes[idx];
        let children_end = (header.child_start + header.child_count()) as usize;

        match tok {
          Token::Struct => self.execute_struct(idx, children_end),
          Token::Enum => self.execute_enum(idx, children_end),
          Token::Abstract => {
            self.execute_abstract(idx, children_end);
          }
          _ => unreachable!(),
        }

        idx = children_end.max(idx + 1);

        continue;
      }

      // Register `apply Abstract for Type` relationships
      // so bound checks in function bodies above can find
      // implementations defined below. Only the (abstract,
      // type) key is needed — method bodies compile during
      // the main pass.
      if block_depth == 0 && tok == Token::Apply && seen_fun {
        let header = self.tree.nodes[idx];
        let children_end = (header.child_start + header.child_count()) as usize;

        self.prescan_apply_header(idx, children_end);

        seen_body = true;
        idx = children_end.max(idx + 1);

        continue;
      }

      // Prescan methods inside apply blocks so
      // self.method() forward references resolve.
      if block_depth == 0 && tok == Token::Apply {
        let header = self.tree.nodes[idx];
        let children_end = (header.child_start + header.child_count()) as usize;

        self.prescan_apply_methods(idx, children_end);

        seen_body = true;
        idx = children_end.max(idx + 1);

        continue;
      }

      if block_depth == 0 && tok == Token::Fun {
        seen_fun = true;
        seen_body = true;
        let header = self.tree.nodes[idx];
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_fun(idx, children_end);

        // Advance past the function's matching `}` so the
        // walker resumes at the next top-level item.
        idx = self.fun_body_end(idx, n);

        continue;
      }

      match tok {
        Token::LBrace => block_depth += 1,
        Token::RBrace => block_depth -= 1,
        _ => {}
      }

      idx += 1;
    }

    // Reset state that prescan mutated so the main pass
    // starts from a clean slate.
    // TODO: create a reset function and put every reset thing in there.
    self.prescan_only = false;
    self.skip_until = 0;
    self.pending_fn_has_return_annotation = false;
    self.pending_fn_return_ty_span = Span::ZERO;
    self.pending_fn_name_span = Span::ZERO;
    self.type_params.clear();
    self.type_constraints.clear();
    self.apply_context = None;
  }

  /// Finds the tree index one past the matching `}` of the
  /// function whose header lives at `start_idx`. Used by the
  /// prescan walker to skip over bodies it doesn't execute.
  fn fun_body_end(&self, start_idx: usize, n: usize) -> usize {
    let mut i = start_idx + 1;

    while i < n && self.tree.nodes[i].token != Token::LBrace {
      i += 1;
    }

    if i >= n {
      return n;
    }

    let mut depth = 1i32;
    let mut j = i + 1;

    while j < n && depth > 0 {
      match self.tree.nodes[j].token {
        Token::LBrace => depth += 1,
        Token::RBrace => depth -= 1,
        _ => {}
      }

      if depth == 0 {
        break;
      }

      j += 1;
    }

    j + 1
  }

  /// Lightweight header-only scan of `apply Abstract for Type`.
  /// Registers the `(abstract, type)` key in `abstract_impls`
  /// with an empty placeholder so bound checks in function
  /// bodies compiled before the apply block can find the
  /// implementation. The main pass overwrites the placeholder
  /// with the real entry (compiled methods, vtable symbol).
  /// Prescan methods inside an apply block so forward
  /// references like `self.method()` resolve within the
  /// same block regardless of declaration order.
  fn prescan_apply_methods(&mut self, start_idx: usize, end_idx: usize) {
    let type_name = (start_idx + 1..end_idx).find_map(|i| {
      let tok = self.tree.nodes[i].token;

      if tok == Token::Ident {
        match self.node_value(i) {
          Some(NodeValue::Symbol(s)) => Some(s),
          _ => None,
        }
      } else if Self::is_primitive_type_token(tok) {
        tok.ty_keyword_str().map(|s| self.interner.intern(s))
      } else {
        None
      }
    });

    let type_name = match type_name {
      Some(n) => n,
      None => return,
    };

    // Skip generic applies — type params ($T) aren't
    // in scope during prescan.
    let has_generics = (start_idx + 1..end_idx.min(start_idx + 6))
      .any(|i| self.tree.nodes[i].token == Token::LAngle);

    if has_generics {
      return;
    }

    let prev_apply = self.apply_context.take();

    self.apply_context = Some(type_name);

    let mut cursor = start_idx + 1;

    while cursor < end_idx {
      if self.tree.nodes[cursor].token == Token::Fun {
        let fun_header = self.tree.nodes[cursor];
        let fun_end =
          (fun_header.child_start + fun_header.child_count()) as usize;

        self.execute_fun(cursor, fun_end);

        cursor = self.fun_body_end(cursor, end_idx);

        continue;
      }

      cursor += 1;
    }

    self.apply_context = prev_apply;
  }

  fn prescan_apply_header(&mut self, start_idx: usize, end_idx: usize) {
    // Extract the first name (Abstract or Type for inherent).
    let first_name = (start_idx + 1..end_idx).find_map(|i| {
      let tok = self.tree.nodes[i].token;

      if tok == Token::Ident {
        match self.node_value(i) {
          Some(NodeValue::Symbol(s)) => Some(s),
          _ => None,
        }
      } else if Self::is_primitive_type_token(tok) {
        tok.ty_keyword_str().map(|s| self.interner.intern(s))
      } else {
        None
      }
    });

    let first_name = match first_name {
      Some(n) => n,
      None => return,
    };

    // Scan for `For` to detect `apply Abstract for Type`.
    let scan_start = start_idx + 2;

    for scan in scan_start..end_idx.min(scan_start + 8) {
      if self.tree.nodes[scan].token != Token::For {
        if self.tree.nodes[scan].token == Token::Fun
          || self.tree.nodes[scan].token == Token::LBrace
        {
          break;
        }
        continue;
      }

      // Found `For` — extract the target type name.
      let type_name = if scan + 1 < end_idx {
        let tok = self.tree.nodes[scan + 1].token;

        if tok == Token::Ident {
          self.node_value(scan + 1).and_then(|v| match v {
            NodeValue::Symbol(s) => Some(s),
            _ => None,
          })
        } else if Self::is_primitive_type_token(tok) {
          tok.ty_keyword_str().map(|s| self.interner.intern(s))
        } else {
          None
        }
      } else {
        None
      };

      if let Some(type_name) = type_name {
        let abs_name = first_name;
        let defined_at = self.tree.spans[start_idx];
        let defining_module = self.source_path.clone().unwrap_or_default();
        let vtable_sym = {
          let mangled = format!(
            "__zo_vtable_{}__{}",
            self.interner.get(abs_name),
            self.interner.get(type_name),
          );

          self.interner.intern(&mangled)
        };

        self.abstract_impls.entry((abs_name, type_name)).or_insert(
          AbstractImpl {
            methods: Vec::new(),
            defined_at,
            defining_module,
            pubness: Pubness::Yes,
            vtable_sym,
          },
        );
      }

      return;
    }
  }

  /// Executes a parse tree in one pass to build semantic IR.
  pub fn execute(mut self) -> ExecuteOutput {
    // File = pack by default. When the compiler set an
    // `implicit_pack` (the loaded file is a pack file, not
    // lib.zo/main.zo) AND no explicit `pack X;` is at the
    // top of the tree, emit a synthetic PackDecl, register
    // the name, and set `top_pack` so:
    //   - codegen's FFI walker associates each `pub ffi`
    //     with its declaring pack (`io::showln` →
    //     `pack_dylib[io]`)
    //   - user code's `pack::fn(...)` qualified resolution
    //     finds the pack in `pack_names`
    //
    // Critically, we do NOT push to `pack_context`. That
    // would force every top-level fun AND every method
    // inside `apply T { ... }` to be mangled with the
    // pack prefix — turning `Vec::len` into `vec::Vec::len`
    // and breaking dot-method dispatch (`x.len()` builds
    // the un-prefixed `Vec::len` and would no longer
    // resolve). Top-level standalone funs still resolve
    // via the bare-name + pack-owner fallback at the
    // qualified-call site (`math::sin(x)` → `sin` if
    // `sin`'s `owning_pack` is `math`).
    if let Some(implicit) = self.implicit_pack
      && !self.tree_starts_with_pack()
    {
      self.register_pack(implicit, Pubness::Yes);
    }

    // Pre-scan top-level function signatures so mutual
    // recursion and out-of-order calls resolve during the
    // main pass. Snapshot the type-checker's inference state
    // beforehand and rewind after — the prescan mints
    // temporary inference variables whose substitutions
    // would otherwise pollute the main pass's unification.
    let ty_baseline = self.ty_checker.baseline();
    self.prescan_fun_signatures();
    self.ty_checker.truncate_to(ty_baseline);

    // The main pass walks the original tree only. Cross-
    // module generic body splices land at the tail (see
    // PLAN_CROSS_MODULE_GENERICS) and are only visited via
    // `reexecute_generic_instantiations` — letting the main
    // pass walk them would double-register their `FunDef`s
    // and feed the executor partial-context body code as if
    // it were free-standing.
    let main_pass_end = self.original_tree_len();

    for idx in 0..main_pass_end {
      if idx < self.skip_until {
        continue;
      }

      let header = self.tree.nodes[idx];

      self.current_node_idx = idx;
      self.execute_node(&header, idx);

      // Apply deferred binary operators only when:
      // 1. We're not inside a tuple/grouping context.
      // 2. The RHS value has been pushed to the stack.
      // 3. The next node is NOT an RParen for a call —
      //    that would mean the current value is a call
      //    arg, not the deferred binop's RHS.
      // Clear pending call marker when RParen is reached.
      if self.pending_call_rparen == Some(idx) {
        self.pending_call_rparen = None;
      }

      if self.tuple_ctx.is_empty() && self.pending_call_rparen.is_none() {
        self.apply_deferred_binop();
      }
    }

    // Safety net: flush any remaining deferred closures.
    if !self.deferred_closures.is_empty() {
      let closures = std::mem::take(&mut self.deferred_closures);
      let closure_node_idxs =
        std::mem::take(&mut self.deferred_closure_node_idxs);

      let appended_from = self.sir.instructions.len();

      self.sir.instructions.extend(closures);
      self.sir.node_idxs.extend(closure_node_idxs);
      self.sir.index_definitions_from(appended_from);
    }

    // Re-execute the Tree subtree of each queued
    // instantiation — generic-type, closure-param, or both.
    // Produces fresh SIR directly under the mangled name,
    // no cloning, no post-hoc rewrites. Carbon-aligned:
    // semantic analysis IS execution (manifesto §execution-
    // based compilation), so specialization is "run the
    // body again with a different environment", not "copy
    // SIR and substitute".
    self.reexecute_generic_instantiations();

    // Global `TyId` resolution. Walks every insn and
    // rewrites each `ty_id` through the tychecker's
    // substitution map so any lingering fresh vars (from
    // generic-enum fields, generic function signatures,
    // and friends) land in SIR as their concrete types
    // before codegen reads them. This is what lets the
    // CLIF backend drop its `coerce_int_width` shim:
    // signatures and operand widths are now consistent
    // at every emission site — not just at the generic
    // instantiation boundary that `reexecute_generic_instantiations`
    // already handles for body insns.
    //
    // Also resolves ty_ids in `self.funs` so the registered
    // function signatures that `translate_module` consults
    // (when looking up callees for Call emit) agree with
    // the corresponding `Insn::FunDef` in the stream. Own
    // records only: imported funs went through this exact
    // loop in their defining module before export, so their
    // ids are already concrete.
    //
    // `resolve_id` is O(1) amortized (transitive chase
    // with memoization) and a no-op for already-concrete
    // types; the whole pass is a single linear SIR walk.
    for insn in self.sir.instructions.iter_mut() {
      insn.visit_ty_ids_mut(&mut |id| {
        *id = self.ty_checker.resolve_id(*id);
      });
    }

    for fun in self.funs.iter_mut() {
      fun.return_ty = self.ty_checker.resolve_id(fun.return_ty);

      for (_, ty) in fun.params.iter_mut() {
        *ty = self.ty_checker.resolve_id(*ty);
      }
    }

    // Surface every array type reached by this SIR stream as
    // an `ArrayTyDef` so codegen can populate `array_metas`
    // and print arrays elementwise in `showln`. Codegen does
    // its own pre-scan for these, so they can live at the
    // tail of the instruction list without re-shuffling.
    self.emit_array_ty_defs();

    // Gate `LinkResolutionFailed` diagnostics on actual
    // FFI usage — a pack with a broken `#link` for a
    // library no one calls shouldn't fail the build.
    self.report_used_link_failures();

    // Resolve buffered node indices to spans in one linear
    // pass now that all instructions (including synthetic
    // tail emits) are present and this module's tree is in
    // hand. Done before the SIR leaves the executor, so the
    // merged stream carries final spans.
    self.sir.resolve_spans(&self.tree.spans);
    self.settle_doubtful_int_consts();

    ExecuteOutput {
      sir: self.sir,
      annotations: self.annotations,
      funs: self.funs,
      abstract_defs: self.abstract_defs,
      abstract_impls: self.abstract_impls,
      generic_bodies: self.recorded_generic_bodies,
      component_bodies: self.recorded_component_bodies,
      use_def_map: self.use_def_map,
    }
  }

  /// Post-execution walk over SIR. Emits a
  /// `LinkResolutionFailed` diagnostic for every
  /// `Insn::PackLink { resolution: Failed }` whose pack
  /// actually owns a `pub ffi` reached by an
  /// `Insn::Call`. Packs whose `#link` is broken but
  /// whose symbols are never called stay silent — the
  /// user can declare bindings ahead of usage without
  /// the build breaking.
  fn report_used_link_failures(&self) {
    let mut current_pack: Option<Symbol> = None;
    let mut ffi_to_pack: HashMap<Symbol, Symbol> = HashMap::default();
    let mut failed: Vec<(Symbol, LinkEntry)> = Vec::new();

    for insn in &self.sir.instructions {
      match insn {
        Insn::PackDecl { name, .. } => current_pack = Some(*name),
        Insn::FunDef {
          name,
          kind: FunctionKind::Intrinsic,
          ..
        } => {
          if let Some(pk) = current_pack {
            ffi_to_pack.insert(*name, pk);
          }
        }
        Insn::PackLink {
          pack,
          spec,
          resolution: LinkResolution::Failed,
        } => {
          if let Some(entry) = spec.host_entry() {
            failed.push((*pack, entry.clone()));
          }
        }
        _ => {}
      }
    }

    if failed.is_empty() {
      return;
    }

    let mut used_packs: HashSet<Symbol> = HashSet::default();

    for insn in &self.sir.instructions {
      if let Insn::Call { name, .. } = insn
        && let Some(pk) = ffi_to_pack.get(name)
      {
        used_packs.insert(*pk);
      }
    }

    for (pack, entry) in failed {
      if !used_packs.contains(&pack) {
        continue;
      }

      if let Some(span) = self.staged_link_path_with_directory(&entry) {
        self.report(ErrorKind::LinkPathNotFileName, span);

        continue;
      }

      // `host_entry()` returned `Some(entry)` only when
      // the user wrote at least one of `system` /
      // `vendor`, so `(None, None)` is unreachable.
      match (entry.system, entry.vendor) {
        (Some(sys), Some(ven)) => {
          self.report_secondary(
            ErrorKind::LinkResolutionFailed,
            sys.span,
            ven.span,
          );
        }
        (Some(sys), None) => {
          self.report(ErrorKind::LinkResolutionFailed, sys.span);
        }
        (None, Some(ven)) => {
          self.report(ErrorKind::LinkResolutionFailed, ven.span);
        }
        (None, None) => {
          unreachable!("parse_link_value sets at least one of system / vendor")
        }
      };
    }
  }

  /// Walk every `ty_id` in the emitted SIR, find each unique
  /// array type (`Ty::Array(..)`), and append one
  /// `Insn::ArrayTyDef { array_ty, elem_ty }` per unique
  /// array type. Idempotent via a HashSet dedup on the
  /// array's `TyId.0`.
  fn emit_array_ty_defs(&mut self) {
    let mut seen: HashSet<u32> = HashSet::default();
    let mut to_emit: Vec<(TyId, TyId, Option<u32>)> = Vec::new();
    // One buffer for the whole walk: a fresh one per instruction
    // is an allocation per instruction.
    let mut ty_ids: Vec<TyId> = Vec::new();

    for insn in &self.sir.instructions {
      ty_ids.clear();

      match insn {
        Insn::ConstInt { ty_id, .. }
        | Insn::ConstFloat { ty_id, .. }
        | Insn::ConstBool { ty_id, .. }
        | Insn::ConstString { ty_id, .. }
        | Insn::Load { ty_id, .. }
        | Insn::Store { ty_id, .. }
        | Insn::Return { ty_id, .. }
        | Insn::Call { ty_id, .. }
        | Insn::BinOp { ty_id, .. }
        | Insn::UnOp { ty_id, .. }
        | Insn::ConstDef { ty_id, .. }
        | Insn::VarDef { ty_id, .. }
        | Insn::Directive { ty_id, .. }
        | Insn::Template { ty_id, .. }
        | Insn::ArrayLiteral { ty_id, .. }
        | Insn::ArrayIndex { ty_id, .. }
        | Insn::ArrayStore { ty_id, .. }
        | Insn::ArrayLen { ty_id, .. }
        | Insn::ArrayPush { ty_id, .. }
        | Insn::ArrayPop { ty_id, .. }
        | Insn::TupleLiteral { ty_id, .. }
        | Insn::TupleIndex { ty_id, .. }
        | Insn::EnumConstruct { ty_id, .. }
        | Insn::StructConstruct { ty_id, .. }
        | Insn::FieldStore { ty_id, .. } => ty_ids.push(*ty_id),
        Insn::Cast { to_ty, .. } => ty_ids.push(*to_ty),
        Insn::FunDef {
          return_ty, params, ..
        } => {
          ty_ids.push(*return_ty);

          for (_, ty) in params {
            ty_ids.push(*ty);
          }
        }
        _ => {}
      }

      for &ty_id in &ty_ids {
        if seen.contains(&ty_id.0) {
          continue;
        }

        // Follow inference chain — ArrayLiteral etc. may
        // carry an Infer TyId that resolves to Array only
        // after unification.
        let canonical = self.ty_checker.resolve_id(ty_id);

        if let Ty::Array(aid) = self.ty_checker.resolve_ty(canonical)
          && let Some(arr_ty) = self.ty_checker.ty_table.array(aid)
        {
          // Record under the ORIGINAL `ty_id` — codegen's
          // `value_types` will carry that same TyId as its
          // key, so matching must happen there.
          seen.insert(ty_id.0);

          // Empty array literals (`[]`) must always be
          // dynamic (`size = None`) so the codegen heap-
          // allocates them via malloc. A `size = Some(0)`
          // routes to the stack path which produces a
          // non-growable zero-capacity buffer — any
          // subsequent `push` crashes.
          let size = match insn {
            Insn::ArrayLiteral { elements, .. } if elements.is_empty() => None,
            _ => arr_ty.size,
          };

          to_emit.push((ty_id, arr_ty.elem_ty, size));
        }
      }
    }

    for (array_ty, elem_ty, size) in to_emit {
      self.sir.emit(Insn::ArrayTyDef {
        array_ty,
        elem_ty,
        size,
      });
    }
  }

  /// Returns true if the token introduces a statement —
  /// a construct only valid inside a function body per
  /// the grammar (`fun_body = "{", { stmt }, "}"`)
  fn is_stmt_introducer(token: Token) -> bool {
    matches!(
      token,
      Token::Imu
        | Token::Mut
        | Token::If
        | Token::While
        | Token::For
        | Token::Loop
        | Token::Return
        | Token::Break
        | Token::Continue
    )
  }

  /// Executes a single node from the parse tree.
  /// This is the core of the execution-based compilation model
  fn execute_node(&mut self, header: &NodeHeader, idx: usize) {
    // Stamp the current source location onto every SIR insn
    // emitted while processing this node. Drives SIR-level
    // span diagnostics (use-after-move, …); each parse node is
    // dispatched individually, so an expression's `Load` /
    // `Call` carries that expression's span.
    // Record the node index (a register write, no tree read);
    // `resolve_spans` maps it to a source span in bulk at the
    // end of execution.
    self.sir.set_node(idx as u32);

    // Enforce grammar: `program = { item }`.
    // Statement introducers are only valid inside function
    // bodies. Reject them at top level.
    if self.current_function.is_none()
      && self.apply_context.is_none()
      && self.pending_function.is_none()
      && self.pack_context.is_empty()
      && Self::is_stmt_introducer(header.token)
    {
      let span = self.tree.spans[idx];

      self.report(ErrorKind::InvalidTopLevelItem, span);

      return;
    }

    // When the walker steps onto the first node of a new
    // call argument, rotate `expected_ty_stack` so the
    // literal emission inside that arg sees the callee's
    // param type.
    self.maybe_advance_call_arg(idx);

    match header.token {
      Token::Fun => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_fun(idx, children_end);
      }

      Token::Fn => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_closure(idx, children_end);
      }

      Token::Ffi => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_ffi(idx, children_end);
      }

      Token::Enum => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_enum(idx, children_end);
      }

      Token::Struct => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_struct(idx, children_end);
      }

      Token::Apply => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_apply(idx, children_end);
      }

      Token::Abstract => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_abstract(idx, children_end);
      }

      // === TYPE ALIAS ===
      Token::Type => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_type_alias(idx, children_end);

        self.skip_until = children_end;
      }

      Token::Group => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_group_type(idx, children_end);

        self.skip_until = children_end;
      }

      // === MODULE STATEMENTS ===
      Token::Load => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_load(idx, children_end);

        self.skip_until = children_end;
      }

      Token::Pack => {
        let children_end = (header.child_start + header.child_count()) as usize;

        // `execute_pack` owns its body traversal (mirrors
        // `execute_apply`): emits `PackDecl`, pushes the
        // pack name onto `pack_context`, iterates the body
        // through `execute_node` so nested `fun`s get name-
        // mangled as `pack::fun` (and nested packs as
        // `outer::inner::fun`), then pops and sets
        // `skip_until = end_idx` so the main loop does not
        // re-walk the pack's own `Ident`, `LBrace`, body,
        // or `RBrace` — any of which would otherwise be
        // misread (e.g. bare pack name → Undefined
        // variable).
        self.execute_pack(idx, children_end);
      }

      // === DECLARATIONS ===
      // Deferred: children are processed first by the main
      // loop, then finalized at the Semicolon.
      Token::Imu => {
        self.begin_decl(idx, header, false, false);
      }

      Token::Val => {
        self.begin_decl(idx, header, false, true);
      }

      Token::Mut => {
        self.begin_decl(idx, header, true, false);
      }

      // === CONTROL FLOW ===
      Token::If => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_if(idx, children_end);
      }

      // === TERNARY EXPRESSION: when cond ? true : false ===
      Token::When => {
        let end_label = self.sir.next_label();
        let else_label = self.sir.next_label();

        // Branch-expr φ sink: allocated when the ternary
        // sits in expression position (e.g. `imu y =
        // when ... ? a : b`). each arm stores its result
        // into the sink; the merge-point Load reads it
        // back as the expression's value.
        let (value_sink, _existing_outer) =
          self.mint_branch_sink_if_expr_position();

        self.branch_stack.push(BranchCtx {
          kind: BranchKind::Ternary,
          span: self.tree.spans[idx],
          end_label,
          else_label: Some(else_label),
          // Store stack depth at When for deferred
          // branch detection.
          loop_label: Some(self.sir_values.len() as u32),
          branch_emitted: false,
          for_counter: None,
          scope_depth: self.scope_stack.len(),
          value_sink,
          value_sink_ty: None,
          value_sink_value: None,
          stack_depth_at_entry: self.sir_values.len() as u32,
        });
      }

      Token::Question => {
        // Ternary: condition is on the stack — emit branch.
        if let Some(ctx) = self.branch_stack.last_mut()
          && ctx.kind == BranchKind::Ternary
          && !ctx.branch_emitted
        {
          if let Some(cond_sir) = self.sir_values.last().copied() {
            let target = ctx.else_label.unwrap();

            self.sir.emit(Insn::BranchIfNot {
              cond: cond_sir,
              target,
            });
          }

          self.value_stack.pop();
          self.ty_stack.pop();
          self.sir_values.pop();

          ctx.branch_emitted = true;
        } else {
          // Error propagation: expr? desugars to
          // match expr { Ok(v) => v, Err(e) => return Err(e) }
          self.execute_try_operator(idx);
        }
      }

      Token::While => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_while(idx, children_end);
      }

      Token::For => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_for(idx, children_end);
      }

      Token::Loop => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_loop(idx, children_end);
      }

      Token::Match => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_match(idx, children_end);
      }

      // === CONTROL FLOW ELSE ===
      Token::Else => {
        let is_if = self
          .branch_stack
          .last()
          .is_some_and(|c| c.kind == BranchKind::If);

        if is_if {
          // φ sink (if-as-expression): capture the then-arm
          // value into the branch's sink local BEFORE the
          // `Jump`. Mirrors the Ternary path at
          // `Token::Colon` — both arms must `Store` to the
          // sink before reconverging so the merge `Load`
          // after `end_label` reads a defined slot.
          let ctx_idx = self.branch_stack.len() - 1;

          self.emit_branch_sink_store(ctx_idx);

          // Re-borrow `ctx` for the Jump + else-label emit.
          if let Some(ctx) = self.branch_stack.last_mut() {
            self.sir.emit(Insn::Jump {
              target: ctx.end_label,
            });

            if let Some(else_label) = ctx.else_label.take() {
              self.sir.emit(Insn::Label { id: else_label });
            }
          }
        }
      }

      // === STYLE BLOCKS ===
      Token::Dollar
        if header.child_count() > 0
          && (header.child_start as usize) < self.tree.nodes.len()
          && self.tree.nodes[header.child_start as usize].token
            == Token::Colon =>
      {
        let children_end =
          (header.child_start as usize) + (header.child_count() as usize);

        self.execute_style_block(idx, children_end);

        self.skip_until = children_end;
      }

      // === DIRECTIVES ===
      Token::Hash => {
        let children_end = (header.child_start + header.child_count()) as usize;

        // `#link { ... }` (and any future directive that
        // owns its own `{...}` block) overrides
        // `skip_until` with the matching `}` so trailing
        // top-level items don't get silently absorbed by
        // the parser's greedy child range.
        let override_end = self.execute_directive(idx, children_end);

        self.skip_until = override_end.unwrap_or(children_end);
      }

      // === ATTRIBUTES ===
      // `%% name [= literal | (arg)].` — captures the
      // (name, value) pair into `pending_attributes` for
      // the next item (FunDef / StructDef / ...) to read.
      // Children get skipped so the executor doesn't walk
      // the name / literal as a regular expression.
      Token::Attribute => {
        let children_end = (header.child_start + header.child_count()) as usize;

        self.execute_attribute(idx, children_end);
        self.skip_until = children_end;
      }

      // === TUPLES / GROUPING / TUPLE TYPE ===
      Token::LParen => {
        // Function call: Ident before LParen (direct or
        // with an operator in between). Uses semantic
        // validation to distinguish `f(x)` from `a*(b)`.
        // Also catches pack-dotted calls (`pack.fn()`,
        // `outer.inner.fn()`) which have `Dot` before the
        // LParen rather than an Ident.
        if let Some((param_tys, return_ty)) = self.value_callee_signature(idx) {
          self.direct_call_depth += 1;

          self.value_calls.push(ValueCall {
            lparen_idx: idx,
            depth: self.sir_values.len(),
            param_tys,
            return_ty,
          });

          return;
        }

        let is_call = self.resolve_call_target(idx).is_some()
          || self.resolve_pack_dotted_call(idx).is_some();

        if is_call {
          // Track direct-call depth — consumed by
          // `apply_deferred_short_circuit` to know whether
          // a pending SC's RHS is `f(...)` (finalize *after*
          // the call returns) vs a value inside `f(...)`
          // (finalize when the call's args stabilize).
          self.direct_call_depth += 1;

          // Prime the expected-type stack with the callee's
          // param types so bare literals inside args adopt
          // the right width. Closures / externals /
          // malformed callees are a no-op here and fall
          // through to the unconstrained path.
          self.begin_call_ctx(idx);

          // Skip — RParen handles call.
          // For operator-separated calls (Ident Op LParen),
          // find the matching RParen and suppress deferred
          // binops until the call args are fully evaluated.
          if idx > 1
            && !matches!(self.tree.nodes[idx - 1].token, Token::Ident)
            && !self.deferred_binops.is_empty()
          {
            // Find matching RParen by depth counting.
            let mut depth = 1;
            let mut rp = idx + 1;

            while rp < self.tree.nodes.len() && depth > 0 {
              match self.tree.nodes[rp].token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
              }

              if depth > 0 {
                rp += 1;
              }
            }

            self.pending_call_rparen = Some(rp);
          }
        } else if idx + 1 < self.tree.nodes.len()
          && self.tree.nodes[idx + 1].token.is_ty()
        {
          // Tuple type annotation: (int, float, str).
          let (ty_id, skip_to) = self.resolve_tuple_type(idx);
          let value_id = self.values.store_type(ty_id);

          self.value_stack.push(value_id);
          self.ty_stack.push(self.ty_checker.type_type());
          self.skip_until = skip_to;
        } else if idx > 0 && self.tree.nodes[idx - 1].token == Token::Dot {
          // Method call: receiver.method() — don't
          // enter tuple context. execute_potential_call
          // will handle it at RParen, where each argument is
          // checked against its parameter. Until then an
          // argument has no expected type: without this frame
          // `imu n: s64 = row.column(1)` typed the `1` as an
          // `s64`.
          self.open_call_ctx(idx, Vec::new());
        } else {
          // Tuple literal or grouping.
          let depth = self.sir_values.len();

          self.tuple_ctx.push(depth);
        }
      }

      // === FUNCTION CALLS / TUPLE CLOSE ===
      Token::RParen => {
        // Pop the call context + its final expected type
        // frame if this RParen closes an active user call.
        // A no-op for tuple / grouping / enum-ctor RParens.
        self.end_call_ctx(idx);

        if let Some(call) = self.take_value_call(idx) {
          // Same ordering as a direct call, see below.
          self.apply_deferred_short_circuit();
          self.direct_call_depth = self.direct_call_depth.saturating_sub(1);

          self.execute_indirect_call(IndirectCall {
            callee: IndirectCallee::Value,
            arg_count: self.sir_values.len().saturating_sub(call.depth),
            param_tys: call.param_tys,
            return_ty: call.return_ty,
            lparen_idx: call.lparen_idx,
            rparen_idx: idx,
          });

          self.apply_deferred_short_circuit();
          self.drain_pending_unop();

          return;
        }

        // If this RParen closes something LParen counted as
        // a direct call, decrement here so the counter stays
        // balanced across *every* RParen exit path (enum
        // constructor, direct call, method, etc.).
        let closed_a_direct_call = self.rparen_closes_call(idx);

        // Check if this closes an enum variant constructor.
        // Only pop when the RParen matches the LParen that
        // opened the variant — inner calls like `Type::m(x)`
        // inside the payload must not steal the entry.
        let closes_enum = self.pending_enum_construct.last().is_some_and(
          |&(_, _, _, _, lparen)| {
            let matching = self.find_matching_lparen(idx);

            matching == Some(lparen)
          },
        );

        if let Some((enum_name, disc, field_count, ty_id, _)) = closes_enum
          .then(|| self.pending_enum_construct.pop())
          .flatten()
        {
          if closed_a_direct_call {
            self.direct_call_depth = self.direct_call_depth.saturating_sub(1);
          }
          let mut fields = Vec::with_capacity(field_count as usize);
          let mut field_value_tys = Vec::with_capacity(field_count as usize);

          for _ in 0..field_count {
            if let Some(sv) = self.sir_values.pop() {
              fields.push(sv);
            }
            self.value_stack.pop();
            if let Some(t) = self.ty_stack.pop() {
              field_value_tys.push(t);
            }
          }

          fields.reverse();
          field_value_tys.reverse();

          // Per-instance monomorphization for generic enums.
          // Mirror of the struct B0.5 fix at try_struct_
          // construct: substitute the variant's payload
          // types through fresh inference vars per-instance,
          // unify against the popped value types, then stash
          // the resolved generic args under `pending_decl.
          // name` so the match handler's existing
          // `var_return_type_args` lookup picks them up.
          //
          // Without this, a `Result<int, int>` followed by
          // a `Result<str, int>` either crashes unify on
          // the global `$T` or silently feeds the wrong
          // payload type to showln.
          //
          // Generics are derived directly from the enum's
          // variant fields (collecting unique `Ty::Infer`
          // vars) rather than read from
          // `enum_generic_params` — that map is per-Executor
          // and won't be populated for preload-defined
          // enums (Option/Result). Walking the variant
          // fields works for both local and imported enums
          // since `ty_table` is shared across the session.
          if let Ty::Enum(eid) = self.ty_checker.kind_of(ty_id)
            && let Some(et) = self.ty_checker.ty_table.enum_ty(eid).copied()
          {
            let all_variants =
              self.ty_checker.ty_table.enum_variants(&et).to_vec();

            // Collect unique generic vars in declaration
            // order across all variants.
            let mut generics: Vec<TyId> = Vec::new();

            for v in &all_variants {
              let fields = self.ty_checker.ty_table.variant_fields(v).to_vec();

              for vf_ty in fields {
                let resolved = self.ty_checker.kind_of(vf_ty);

                if matches!(resolved, Ty::Infer(_))
                  && !generics
                    .iter()
                    .any(|g| self.ty_checker.kind_of(*g) == resolved)
                {
                  generics.push(vf_ty);
                }
              }
            }

            if !generics.is_empty() {
              let mut subs: rustc_hash::FxHashMap<zo_ty::InferVarId, TyId> =
                rustc_hash::FxHashMap::default();

              let mut fresh_args: Vec<TyId> =
                Vec::with_capacity(generics.len());

              for orig in &generics {
                if let Ty::Infer(v) = self.ty_checker.kind_of(*orig) {
                  let fresh = self.ty_checker.fresh_var();

                  subs.insert(v, fresh);
                  fresh_args.push(fresh);
                } else {
                  fresh_args.push(*orig);
                }
              }

              // Find the matching variant + unify per-
              // instance field types against the popped
              // value types.
              if let Some(variant) = all_variants
                .iter()
                .find(|v| v.discriminant == disc)
                .copied()
              {
                let variant_field_tys =
                  self.ty_checker.ty_table.variant_fields(&variant).to_vec();

                for (i, vf_ty) in variant_field_tys.iter().enumerate() {
                  let per_instance =
                    self.ty_checker.substitute_ty(vf_ty, &subs);

                  if let Some(&val_ty) = field_value_tys.get(i) {
                    let span = self.tree.spans[idx];

                    self.ty_checker.unify(per_instance, val_ty, span);
                  }
                }
              }

              // Stash resolved per-instance generic args
              // under the decl name. The match handler's
              // existing `var_return_type_args` lookup
              // (CL20) picks them up.
              if let Some(ref decl) = self.pending_decl {
                let resolved: Vec<zo_ty::Ty> = fresh_args
                  .iter()
                  .map(|t| self.ty_checker.kind_of(*t))
                  .collect();

                if resolved.iter().any(|t| !matches!(t, Ty::Infer(_))) {
                  self
                    .var_return_type_args
                    .insert(decl.name.as_u32(), resolved);
                }
              }
            }
          }

          let dst = ValueId(self.sir.next_value_id);

          self.sir.next_value_id += 1;

          let sv = self.sir.emit(Insn::EnumConstruct {
            dst,
            enum_name,
            variant: disc,
            fields,
            ty_id,
          });

          let rid = self.values.store_runtime(0);

          self.value_stack.push(rid);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sv);
        }
        // Closes a call? `(a, b)` as the outer tuple pushed
        // tuple_ctx; a call like `f(x)` inside it did NOT.
        // Without this check, the call's RParen would pop
        // the outer tuple's depth and drop its result.
        else if closed_a_direct_call {
          // Ordering matters for short-circuit finalization:
          //   1. Finalize SCs deferred *inside* this call
          //      (pre_direct_call_depth == current) — their
          //      RHS is the final arg sitting on the stack.
          //      Runs before decrement so the guard passes.
          //   2. Decrement direct_call_depth.
          //   3. Emit the call.
          //   4. Finalize SCs deferred *outside* this call
          //      (pre_direct_call_depth < post-decrement) —
          //      their RHS is the call's return value now on
          //      the stack.
          self.apply_deferred_short_circuit();
          self.direct_call_depth = self.direct_call_depth.saturating_sub(1);
          self.execute_potential_call(idx);
          self.apply_deferred_short_circuit();
          self.drain_pending_unop();
        }
        // Closes a `recv.method(..)` dot-call nested inside an
        // outer grouping (`(recv.method(x)) - y`). `rparen_-
        // closes_call` misses the dot shape, so without this
        // the tuple-close branch below would pop the OUTER
        // `tuple_ctx` and rebuild the un-consumed receiver +
        // args into a bogus `TupleLiteral`, dropping the call.
        // Dispatch via the same path the un-grouped method
        // call uses (`execute_potential_call`), leaving the
        // outer grouping for its own RParen.
        else if self.rparen_closes_dot_method_call(idx) {
          self.apply_deferred_short_circuit();
          self.execute_potential_call(idx);
          self.apply_deferred_short_circuit();
        }
        // Check if this closes a tuple/grouping context.
        else if let Some(depth) = self.tuple_ctx.pop() {
          let count = self.sir_values.len().saturating_sub(depth);

          if count > 1 {
            // Tuple literal: collect elements.
            let mut elements = Vec::with_capacity(count);
            let mut elem_tys = Vec::with_capacity(count);

            for _ in 0..count {
              if let Some(sv) = self.sir_values.pop() {
                elements.push(sv);
              }

              self.value_stack.pop();

              if let Some(ty) = self.ty_stack.pop() {
                elem_tys.push(ty);
              }
            }

            elements.reverse();
            elem_tys.reverse();

            // Build tuple type.
            let tuple_ty_id = self.ty_checker.ty_table.intern_tuple(elem_tys);
            let ty_id = self.ty_checker.intern_ty(Ty::Tuple(tuple_ty_id));
            let ty_id = self.bounded_ty(ty_id, idx);
            let dst = ValueId(self.sir.next_value_id);

            self.sir.next_value_id += 1;

            let sv = self.sir.emit(Insn::TupleLiteral {
              dst,
              elements,
              ty_id,
            });
            let rid = self.values.store_runtime(0);

            self.value_stack.push(rid);
            self.ty_stack.push(ty_id);
            self.sir_values.push(sv);
          }
          // count <= 1: grouping — leave value on stack as-is.
          // Drain SCs whose tuple/grouping RHS just closed.
          self.apply_deferred_short_circuit();
          self.apply_deferred_binop();
        } else {
          // No tuple context → function call (via method or
          // other non-direct path). `direct_call_depth` is
          // not decremented here because LParen's `is_call`
          // branch owns that counter — if we reach this arm
          // the LParen didn't increment.
          self.apply_deferred_short_circuit();
          self.execute_potential_call(idx);
          self.apply_deferred_short_circuit();
        }
      }

      // === SCOPE BOUNDARIES ===
      Token::LBrace => {
        // Check for struct construction: Ident { field: val }
        if self.try_struct_construct(idx) {
          return;
        }

        // Check if we're entering a function body
        // This happens when we have a pending function definition
        if let Some(mut pending_func) = self.pending_function.take() {
          // Nested fun (item at statement level per the
          // grammar): save the outer context + SIR stream so
          // the inner body emits into its own buffer. Outer
          // state is restored at the matching `}`, and the
          // inner FunDef + body are spliced before the outer
          // FunDef via `deferred_closures` (reusing the same
          // lane the closure path already flushes through).
          if self.current_function.is_some() {
            let outer_function = self.current_function.take();
            let outer_value_stack = std::mem::take(&mut self.value_stack);
            let outer_ty_stack = std::mem::take(&mut self.ty_stack);
            let outer_sir_values = std::mem::take(&mut self.sir_values);
            let outer_pending_decl = self.pending_decl.take();

            let mut nested_sir = Sir::new();

            nested_sir.next_value_id = self.sir.next_value_id;
            nested_sir.next_label_id = self.sir.next_label_id;

            let outer_sir = std::mem::replace(&mut self.sir, nested_sir);

            self.saved_outer_funs.push(SavedOuterFun {
              function: outer_function,
              value_stack: outer_value_stack,
              ty_stack: outer_ty_stack,
              sir_values: outer_sir_values,
              sir: outer_sir,
              pending_decl: outer_pending_decl,
              reactive_cells: std::mem::take(&mut self.reactive_cells),
            });
          }

          // Emit the FunDef instruction first
          // Body will start at the NEXT instruction after FunDef
          let body_start = (self.sir.instructions.len() + 1) as u32;

          let fundef_idx = self.sir.instructions.len();

          self.sir.emit(Insn::FunDef {
            name: pending_func.name,
            params: pending_func.params.clone(),
            return_ty: pending_func.return_ty,
            body_start,
            kind: FunctionKind::UserDefined,
            pubness: pending_func.pubness,
            self_kind: pending_func.self_kind,
            link_name: None,
            // Read from `pending_func`, NOT `self.top_pack`.
            // The two diverge for monomorphized generics:
            // `pending_func.owning_pack` is the pack where
            // the SOURCE generic was declared (`arr`),
            // while `self.top_pack` is the user module
            // re-executing the body for instantiation
            // (`array_map_int`). Codegen's
            // `(name, owning_pack)` lookup must agree with
            // every `Insn::Call.callee_pack` derived from
            // `find_fun(name).owning_pack` — and the
            // executor's value table carries the source
            // pack, not the instantiation context.
            // Apply-block wrappers inside a preload pack
            // (`apply Scene { pub fun new() }` inside
            // `pack misato`) still carry their pack
            // identity correctly because their pending_func
            // was constructed with `owning_pack:
            // self.top_pack` at that exact site.
            owning_pack: pending_func.owning_pack,
            span: pending_func.span,
            is_test: pending_func.is_test,
          });

          // Now set the context with the correct body start.
          // scope_depth tracks where we are so only the
          // function body's RBrace triggers function-close.
          self.current_function = Some(FunCtx {
            name: pending_func.name,
            return_ty: pending_func.return_ty,
            fundef_idx,
            has_explicit_return: false,
            has_return_type_annotation: self.pending_fn_has_return_annotation,
            return_ty_span: self.pending_fn_return_ty_span,
            name_span: self.pending_fn_name_span,
            pending_return: false,
            scope_depth: self.scope_stack.len(),
            locals_base: self.locals.len(),
          });

          // Update body_start in the pending function
          pending_func.body_start = body_start;

          // Store function definition for later calls. Upsert:
          // the pre-scan pass may have already registered this
          // function's signature so forward references resolve.
          // The main pass overwrites the stub with the real
          // body_start here.
          self.push_or_replace_fun(pending_func);

          // Clear stacks when entering function body to avoid leftover values
          self.value_stack.clear();
          self.ty_stack.clear();
          self.sir_values.clear();

          // Before any body closure lowers, so a callback declared
          // ahead of the template still frees the mutables a handler
          // writes.
          let body_node = self.tree.nodes[idx];
          let body_end =
            (body_node.child_start + body_node.child_count()) as usize;

          self.reactive_cells = self.collect_reactive_cells(idx, body_end);
        }

        // Reject bare blocks at top level: `block_stmt`
        // is only valid inside function bodies.
        if self.current_function.is_none()
          && self.apply_context.is_none()
          && self.pending_function.is_none()
          && self.branch_stack.is_empty()
          && self.pack_context.is_empty()
        {
          let span = self.tree.spans[idx];

          self.report(ErrorKind::InvalidTopLevelItem, span);

          return;
        }

        // Emit branch instruction for control flow.
        if let Some(ctx) = self.branch_stack.last_mut()
          && !ctx.branch_emitted
        {
          if let Some(cond_sir) = self.sir_values.last().copied() {
            let target = match ctx.kind {
              BranchKind::If | BranchKind::Ternary => {
                ctx.else_label.unwrap_or(ctx.end_label)
              }
              BranchKind::While | BranchKind::For => ctx.end_label,
            };

            // Reject non-bool conditions (`if n { ... }` where
            // `n: int`). zo doesn't auto-coerce ints to bool;
            // a stray int condition was previously accepted and
            // silently emitted a branch comparing the int to 0.
            // For/while are exempt — `BranchKind::For` reuses
            // this site for its synthetic loop predicate, which
            // is built bool by codegen.
            if matches!(ctx.kind, BranchKind::If | BranchKind::Ternary)
              && let Some(&cond_ty) = self.ty_stack.last()
            {
              let resolved = self.ty_checker.resolve_ty(cond_ty);

              if !matches!(resolved, Ty::Bool | Ty::Infer(_)) {
                let span = self.tree.spans[idx];
                let fid = self.current_file_id;

                report_error(Error::with_file(
                  ErrorKind::TypeMismatch,
                  span,
                  fid,
                ));
              }
            }

            self.sir.emit(Insn::BranchIfNot {
              cond: cond_sir,
              target,
            });

            // Pop the condition from stacks — it was consumed
            // by BranchIfNot and must not leak into the block
            // body (e.g. `if x <= 1 { return 1; } return x *
            // fact(x-1);` — the stale condition boolean would
            // become an operand for `*`).
            self.value_stack.pop();
            self.ty_stack.pop();
            self.sir_values.pop();
          }

          ctx.branch_emitted = true;
        }

        self.push_scope();
      }
      Token::RBrace => {
        // Close any `nursery { }` whose body's RBrace is
        // this one. Runs before the other RBrace housekeeping
        // so `NurseryEnd` lands inside the block's SIR span.
        self.close_nursery_at_rbrace(idx);

        // Finalize pending assignments/compounds before
        // closing the block. Assignments evaluate to unit
        // regardless of whether a semicolon follows.
        self.finalize_pending_compound();
        self.finalize_pending_assign();
        // Check for pending return (explicit return without semicolon)
        self.check_pending_return();

        // Check if we're closing the function body (not an
        // inner block like if/else/while).
        // The function body scope is about to be popped.
        // It was pushed AFTER scope_depth was captured, so
        // current depth is scope_depth + 1 at the function
        // body's RBrace, and deeper for inner blocks.
        let at_fn_depth = self
          .current_function
          .as_ref()
          .is_some_and(|c| self.scope_stack.len() == c.scope_depth + 1);

        // Flush deferred binops before implicit return —
        // the function body may end with `x * fact(x - 1)`
        // inside a ternary without a semicolon.
        if at_fn_depth {
          self.apply_deferred_binop();
        }

        if at_fn_depth && let Some(fun_ctx) = &self.current_function {
          // Ternary false arm: the true arm set
          // has_explicit_return, but the false arm still
          // needs its own Return. Emit it here before the
          // function closes.
          let is_ternary_false_arm = fun_ctx.has_explicit_return
            && self
              .branch_stack
              .last()
              .is_some_and(|c| c.kind == BranchKind::Ternary);

          if is_ternary_false_arm {
            let unit_ty = self.ty_checker.unit_type();

            if fun_ctx.return_ty != unit_ty && !self.sir_values.is_empty() {
              let sir_val = self.sir_values.last().copied();
              let ty = self.ty_stack.last().copied().unwrap_or(unit_ty);

              self.emit_return_drops();

              self.sir.emit(Insn::Return {
                value: sir_val,
                ty_id: ty,
              });
            }

            // Pop the ternary and emit its end label.
            if let Some(ctx) = self.branch_stack.pop() {
              self.sir.emit(Insn::Label { id: ctx.end_label });
            }
          }
        }

        // Ternary with φ sink that's the tail expression
        // of the function body: close it now so the merge
        // Load pushes onto the stacks and the
        // implicit-return path below picks it up as the
        // function's return value. mirrors the Semicolon-
        // closing path, just triggered by the closing `}`
        // instead of `;`.
        if at_fn_depth {
          while self.branch_stack.last().is_some_and(|c| {
            c.kind == BranchKind::Ternary && c.value_sink.is_some()
          }) {
            let ctx_idx = self.branch_stack.len() - 1;

            self.emit_branch_sink_store(ctx_idx);

            let ctx = self.branch_stack.pop().unwrap();

            self.sir.emit(Insn::Label { id: ctx.end_label });
            self.emit_branch_sink_load(&ctx);
          }
        }

        if at_fn_depth && let Some(fun_ctx) = &self.current_function {
          // Function-end implicit return. `has_explicit_return`
          // alone is too coarse: it's set when ANY `return` is
          // seen (e.g. inside an `if`-then with no `else`), so
          // gating purely on `!has_explicit_return` drops the
          // fallthrough Return entirely and the function runs
          // off the end of its body into the next symbol.
          //
          // Cases the gate below must cover:
          //   - tail is already a Return/Jump → skip;
          //   - fallthrough has a tail-expression value → emit;
          //   - unit-returning function → always emit;
          //   - non-unit and all paths already terminate
          //     (`has_explicit_return` + dead trailing label) →
          //     emit `ret void` as a dead terminator so the
          //     binary doesn't fall through into the next sym.
          let tail_is_terminator = matches!(
            self.sir.instructions.last(),
            Some(Insn::Return { .. } | Insn::Jump { .. }),
          );

          if !tail_is_terminator {
            // Emit implicit return if needed
            // Check if function returns unit type
            let unit_ty = self.ty_checker.unit_type();
            let func_return_ty = fun_ctx.return_ty;

            let has_value =
              !self.value_stack.is_empty() && !self.ty_stack.is_empty();
            let body_ty = self.ty_stack.last().copied().unwrap_or(unit_ty);

            // Pull the span from the FunDef SIR instruction —
            // `fundef_idx` indexes `sir.instructions`, NOT
            // `tree.spans`. Synthesized SIR pushes the SIR
            // index past the source-tree length, so the old
            // `tree.spans[fundef_idx]` lookup goes out of
            // bounds whenever an earlier item synthesizes
            // extra functions (e.g. `%% serialize.` derive).
            let fn_span = match self.sir.instructions.get(fun_ctx.fundef_idx) {
              Some(Insn::FunDef { span, .. }) => *span,
              _ => Span::ZERO,
            };

            let (return_value, return_ty) = if func_return_ty == unit_ty {
              // Unit functions return void. Only report
              // mismatch when the body has a non-unit value
              // AND the function was explicitly declared with
              // a return type (forced to unit by error recovery
              // in main). Stale values from control flow
              // (while/if) are NOT return values.
              if has_value && body_ty != unit_ty {
                // Point at the produced value, not the `fun`
                // keyword.
                let value_span = self
                  .sir_values
                  .last()
                  .copied()
                  .filter(|v| v.0 != u32::MAX)
                  .and_then(|v| self.span_of_value(v))
                  .unwrap_or(fn_span);

                let found = self.ty_display_name(body_ty);

                if fun_ctx.has_return_type_annotation {
                  // `fun main() -> str { "DONE" }` — main is
                  // forced to unit; the declared type clashes
                  // with the body value.
                  let error = Error::with_file(
                    ErrorKind::TypeMismatch,
                    value_span,
                    self.current_file_id,
                  );

                  report_error_with_types(
                    error,
                    TyNames {
                      primary: found.into(),
                      secondary: "unit".into(),
                    },
                  );
                } else {
                  // The name is primary, the value secondary:
                  // ariadne splits an out-of-order pair into two
                  // boxes, so the earlier span must come first.
                  let name_span = if fun_ctx.name_span == Span::ZERO {
                    fn_span
                  } else {
                    fun_ctx.name_span
                  };

                  let error = self.type_mismatch_error(name_span, value_span);

                  report_error_with_detail(
                    error,
                    Detail::DiscardedValue {
                      found: found.into(),
                    },
                  );
                }
              }

              (None, unit_ty)
            } else if has_value {
              // Non-void function with value on stack.
              // Filter sentinels from non-value-producing
              // instructions (Label, Jump, BranchIfNot).
              let sir_value =
                self.sir_values.last().copied().filter(|v| v.0 != u32::MAX);

              (sir_value, body_ty)
            } else if fun_ctx.has_explicit_return {
              // All paths returned via explicit `return` and
              // the trailing Label is dead. Emit a `ret void`
              // as a binary terminator — the codegen needs a
              // `ret` here so the function doesn't fall
              // through into the next symbol — without
              // surfacing a spurious type-mismatch.
              (None, unit_ty)
            } else {
              // Missing return: a non-unit function falls off
              // its end. Two carets like any type mismatch —
              // the function returns no value (primary, on the
              // name), and it's declared to return a type
              // (secondary, on the annotation). Point at the
              // name, never the `fun` keyword. Single caret
              // when the spans weren't captured (closures).
              let expected = self.ty_display_name(func_return_ty);
              let name_span = if fun_ctx.name_span == Span::ZERO {
                fn_span
              } else {
                fun_ctx.name_span
              };
              let return_ty_span = fun_ctx.return_ty_span;

              let error = self.type_mismatch_error(name_span, return_ty_span);

              report_error_with_detail(
                error,
                Detail::ReturnType {
                  found: "unit".into(),
                  expected: expected.into(),
                },
              );

              (None, unit_ty)
            };

            // Emit implicit return — free this function's live
            // owned locals first (the trailing pop_scope drops
            // land past this Return and are DCE-removed). The
            // disjoint-field helper (not `emit_return_drops`)
            // composes with the live `fun_ctx` borrow.
            let drop_base = self.fn_drop_base();

            Self::emit_drops_into(
              &mut self.sir,
              &self.locals,
              self.ty_checker,
              drop_base,
            );

            self.sir.emit(Insn::Return {
              value: return_value,
              ty_id: return_ty,
            });
          }

          // An empty-body `fun` is a real no-op function, not
          // an intrinsic. The runtime-backed collection methods
          // (`Vec::push`, …) are intercepted by the codegen's
          // name dispatch regardless of kind, so they keep
          // working; FFI/extern intrinsics declare with `ffi`.

          // Flush deferred closure instructions BEFORE the
          // enclosing function's FunDef. This places closure
          // FunDefs as siblings preceding the containing
          // function, so the codegen and register allocator
          // process them first (no forward references).
          if !self.deferred_closures.is_empty() {
            let mut closures = std::mem::take(&mut self.deferred_closures);
            let closure_node_idxs =
              std::mem::take(&mut self.deferred_closure_node_idxs);

            // Fix body_start offsets: they were relative to
            // the temporary SIR (FunDef at 0, body at 1).
            // After insertion, rebase to the main SIR.
            let insert_pos = fun_ctx.fundef_idx;

            for insn in closures.iter_mut() {
              if let Insn::FunDef { body_start, .. } = insn {
                *body_start += insert_pos as u32;
              }
            }

            let closure_len = closures.len();

            // Splice closures before the enclosing FunDef.
            self
              .sir
              .instructions
              .splice(insert_pos..insert_pos, closures);
            self
              .sir
              .node_idxs
              .splice(insert_pos..insert_pos, closure_node_idxs);
            self.sir.index_definitions_from(insert_pos);

            // Adjust the enclosing function's fundef_idx
            // and body_start since we shifted instructions.
            if let Some(Insn::FunDef { body_start, .. }) =
              self.sir.instructions.get_mut(insert_pos + closure_len)
            {
              *body_start += closure_len as u32;
            }
          }

          // Clear function context
          self.current_function = None;

          // Pop body scope + param scope. The param
          // scope was pushed in execute_fun; the body
          // scope was pushed at LBrace. Both must be
          // cleaned up so parameter locals don't leak.
          self.pop_scope(); // body scope
          self.pop_scope(); // param scope

          // Nested fun restore: if we saved an outer
          // function context on the way in, move this
          // nested fun's SIR to `deferred_closures` (so
          // it splices out of the outer body at the outer
          // fun's close) and restore the outer state.
          if let Some(saved) = self.saved_outer_funs.pop() {
            let nested_sir = std::mem::replace(&mut self.sir, saved.sir);

            self.sir.next_value_id = nested_sir.next_value_id;
            self.sir.next_label_id = nested_sir.next_label_id;
            self.deferred_closures.extend(nested_sir.instructions);
            self.deferred_closure_node_idxs.extend(nested_sir.node_idxs);

            self.current_function = saved.function;
            self.value_stack = saved.value_stack;
            self.ty_stack = saved.ty_stack;
            self.sir_values = saved.sir_values;
            self.pending_decl = saved.pending_decl;
            self.reactive_cells = saved.reactive_cells;
          }
        }

        // Close control flow block — but only if this
        // RBrace belongs to the scope that opened the
        // branch. Inner blocks (e.g. `_ => {}` in match
        // arms) must not consume the outer while/if.
        let at_branch_depth = self
          .branch_stack
          .last()
          .is_some_and(|c| self.scope_stack.len() == c.scope_depth + 1);

        // Flush deferred binops before closing a Ternary.
        // `when x <= 1 ? 1 : x * fact(x-1)` defers `*`
        // and the false arm Return needs the Mul result.
        if at_branch_depth
          && self
            .branch_stack
            .last()
            .is_some_and(|c| c.kind == BranchKind::Ternary)
        {
          self.apply_deferred_binop();
        }

        // A loop body's owned locals have per-iteration
        // lifetime, but its block scope is popped once, here,
        // after the increment + `end_label`. Dropping them at
        // that point frees on the zero-iteration path. v1 pops
        // loop bodies without drops (manual free, or leak).
        let mut closed_loop = false;

        if at_branch_depth && let Some(ctx) = self.branch_stack.last() {
          match ctx.kind {
            BranchKind::While => {
              if let Some(loop_label) = ctx.loop_label {
                self.sir.emit(Insn::Jump { target: loop_label });
              }

              self.sir.emit(Insn::Label { id: ctx.end_label });
              self.branch_stack.pop();

              closed_loop = true;
            }
            BranchKind::For => {
              let counter = ctx.for_counter;
              let loop_label = ctx.loop_label;
              let end_label = ctx.end_label;

              if let Some(counter) = counter {
                self.emit_for_step(counter, end_label);
              }

              if let Some(loop_label) = loop_label {
                self.sir.emit(Insn::Jump { target: loop_label });
              }

              self.sir.emit(Insn::Label { id: end_label });
              self.branch_stack.pop();

              closed_loop = true;
            }
            BranchKind::If => {
              // Check if the next tree token is Else.
              let next_is_else = self
                .tree
                .nodes
                .get(idx + 1)
                .is_some_and(|n| n.token == Token::Else);

              if next_is_else {
                // Else follows — don't close yet.
                // Token::Else will emit Jump + Label.
              } else {
                // No else: this RBrace closes either the
                // then-arm of an if-without-else OR the
                // else-arm of an if-else (after `Token::Else`
                // already emitted the else-label + the
                // then-arm's sink store).
                //
                // If `else_label` is still set, we're on the
                // no-else path and need to emit it before
                // the merge label. Either way, when the if
                // is an expression (`ctx.value_sink.is_some()`),
                // store the current arm's top-of-stack into
                // the sink BEFORE `end_label`, then `Load`
                // it back AFTER so the merge pushes the
                // expression's value onto the stacks.
                let had_else_label = ctx.else_label.is_some();

                // Capture the arm's value into the sink.
                let ctx_idx = self.branch_stack.len() - 1;

                self.emit_branch_sink_store(ctx_idx);

                // Re-borrow `ctx` after the emit.
                let ctx = self.branch_stack.last_mut().unwrap();

                if had_else_label && let Some(el) = ctx.else_label {
                  self.sir.emit(Insn::Label { id: el });
                }

                self.sir.emit(Insn::Label { id: ctx.end_label });

                let popped = self.branch_stack.pop().unwrap();

                // Merge: reload the sink so the if-as-
                // expression's value lands on the stacks.
                // No-op for statement-position ifs (no sink).
                self.emit_branch_sink_load(&popped);

                // Cascade: `else if A { … } else if B { … }
                // else { … }` is parsed as nested ifs — the
                // outer if's else-arm IS the inner if. When
                // the inner if closes here, the outer if's
                // branch_ctx is still on the stack with its
                // `else_label` already consumed (by the
                // `Token::Else` that introduced this chain).
                // No subsequent token will trigger its close,
                // so the outer's `end_label` and the merge
                // sink-load never emit — the while loop's
                // back-edge ends up after the outer's missing
                // end-label, the binary runs one iteration
                // and falls into the function epilogue.
                //
                // Walk up the branch stack while every outer
                // entry is an If with no `else_label` left
                // and whose scope_depth matches the current
                // depth (i.e. its else-arm body lives at the
                // same scope level we just exited).
                while self.branch_stack.last().is_some_and(|c| {
                  c.kind == BranchKind::If
                    && c.else_label.is_none()
                    && self.scope_stack.len() == c.scope_depth + 1
                }) {
                  let outer = self.branch_stack.last().unwrap();
                  let end = outer.end_label;

                  let outer_idx = self.branch_stack.len() - 1;

                  self.emit_branch_sink_store(outer_idx);
                  self.sir.emit(Insn::Label { id: end });

                  let popped = self.branch_stack.pop().unwrap();

                  self.emit_branch_sink_load(&popped);
                }
              }
            }
            BranchKind::Ternary => {
              // Emit Return for the false arm. The enclosing
              // `ctx` (branch_stack) borrow is still live, so
              // the drops are emitted inline via disjoint field
              // borrows rather than the `&mut self`
              // `emit_return_drops`.
              let unit_ty = self.ty_checker.unit_type();
              let needs_return = self
                .current_function
                .as_ref()
                .is_some_and(|fc| fc.pending_return || fc.return_ty != unit_ty);

              if needs_return {
                let sir_val = self.sir_values.last().copied();
                let ty = self.ty_stack.last().copied().unwrap_or(unit_ty);

                let drop_base = self.fn_drop_base();

                Self::emit_drops_into(
                  &mut self.sir,
                  &self.locals,
                  self.ty_checker,
                  drop_base,
                );

                self.sir.emit(Insn::Return {
                  value: sir_val,
                  ty_id: ty,
                });

                if let Some(fun_ctx) = &mut self.current_function {
                  fun_ctx.pending_return = false;
                  fun_ctx.has_explicit_return = true;
                }
              }

              self.sir.emit(Insn::Label { id: ctx.end_label });
              self.branch_stack.pop();
            }
          }
        }

        if !at_fn_depth {
          if closed_loop {
            self.pop_scope_no_drops();
          } else {
            self.pop_scope();
          }
        }
      }

      // === LITERALS (push compile-time constants) ===
      Token::Int => {
        // Get the integer value from the node
        if let Some(NodeValue::Literal(lit_idx)) = self.node_value(idx) {
          // Get actual value from literal store (already u64, no cast needed)
          let value = self.literals.int_literals[lit_idx as usize];

          // Context-directed width when the enclosing site
          // (decl / call arg / return / cast) pushed an
          // expected integer type; otherwise fall back to
          // the language default (`int` → `s32`).
          let ty_id = self
            .peek_expected_int_ty()
            .unwrap_or_else(|| self.ty_checker.int_type());

          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value = self.sir.emit(Insn::ConstInt { dst, value, ty_id });

          if self.literals.is_radix_literal(lit_idx) {
            self.radix_int_consts.push(sir_value);
          }

          if !self.int_fits_ty(value, ty_id) {
            self.doubtful_int_consts.push(sir_value);
          }

          // Carry a `b#`/`o#`/`x#` display base to the showln
          // site so codegen formats the value in that base.
          let base = self.literals.int_bases[lit_idx as usize];
          if base != Base::Decimal {
            self.sir.int_bases.insert(dst.0, base);
          }

          let value_id = self.values.store_int(value);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);

          // Create annotation for this integer literal
          self.annotations.push(Annotation {
            node_idx: idx,
            ty_id,
          });
        }
      }

      Token::Float => {
        if let Some(NodeValue::Literal(lit_idx)) = self.node_value(idx) {
          // Context-directed width when the enclosing site
          // pushed an expected float type; otherwise
          // default to `f64`.
          let ty_id = self
            .peek_expected_float_ty()
            .unwrap_or_else(|| self.ty_checker.f64_type());
          let value = self.float_literal_value(
            self.literals.float_literals[lit_idx as usize],
            ty_id,
          );

          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value = self.sir.emit(Insn::ConstFloat { dst, value, ty_id });
          let value_id = self.values.store_float(value);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);

          self.annotations.push(Annotation {
            node_idx: idx,
            ty_id,
          });
        }
      }

      Token::True => {
        let ty_id = self.ty_checker.bool_type();
        let dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let sir_value = self.sir.emit(Insn::ConstBool {
          dst,
          value: true,
          ty_id,
        });
        let value_id = self.values.store_bool(true);

        self.value_stack.push(value_id);
        self.ty_stack.push(ty_id);
        self.sir_values.push(sir_value);

        self.annotations.push(Annotation {
          node_idx: idx,
          ty_id,
        });
      }

      Token::False => {
        let ty_id = self.ty_checker.bool_type();

        // Emit SIR instruction for boolean constant
        let dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let sir_value = self.sir.emit(Insn::ConstBool {
          dst,
          value: false,
          ty_id,
        });

        // Store in value storage and push to stack
        let value_id = self.values.store_bool(false);

        self.value_stack.push(value_id);
        self.ty_stack.push(ty_id);
        self.sir_values.push(sir_value);

        self.annotations.push(Annotation {
          node_idx: idx,
          ty_id,
        });
      }

      Token::Char => {
        if let Some(NodeValue::Literal(lit_idx)) = self.node_value(idx) {
          let value = self.literals.char_literals[lit_idx as usize] as u64;
          let ty_id = self.ty_checker.char_type();

          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value = self.sir.emit(Insn::ConstInt { dst, value, ty_id });
          let value_id = self.values.store_int(value);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);

          self.annotations.push(Annotation {
            node_idx: idx,
            ty_id,
          });
        }
      }

      Token::Bytes => {
        if let Some(NodeValue::Literal(lit_idx)) = self.node_value(idx) {
          let symbol = self.literals.string_literals[lit_idx as usize];
          let ty_id = self.ty_checker.bytes_type();

          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value =
            self.sir.emit(Insn::ConstString { dst, symbol, ty_id });
          let value_id = self.values.store_string(symbol);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);

          self.annotations.push(Annotation {
            node_idx: idx,
            ty_id,
          });
        }
      }

      Token::InterpString => {
        if let Some(NodeValue::Literal(interp_id)) = self.node_value(idx) {
          let str_ty = self.ty_checker.str_type();
          let span = self.tree.spans[idx];
          let segments = self.literals.interp_segs(interp_id).to_vec();

          let mut seg_vids: Vec<ValueId> = Vec::new();

          for seg in &segments {
            match seg {
              InterpSegment::Literal(sym) => {
                let dst = ValueId(self.sir.next_value_id);
                self.sir.next_value_id += 1;

                self.sir.emit(Insn::ConstString {
                  dst,
                  symbol: *sym,
                  ty_id: str_ty,
                });

                seg_vids.push(dst);
              }
              InterpSegment::Variable(sym) => {
                let local_info = self.lookup_local(*sym).map(|l| l.ty_id);

                if let Some(var_ty) = local_info {
                  let load_dst = ValueId(self.sir.next_value_id);
                  self.sir.next_value_id += 1;

                  self.sir.emit(Insn::Load {
                    dst: load_dst,
                    src: LoadSource::Local(*sym),
                    ty_id: var_ty,
                  });

                  if var_ty == str_ty {
                    seg_vids.push(load_dst);
                  } else {
                    let conv_dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ToStr {
                      dst: conv_dst,
                      src: load_dst,
                      src_ty: var_ty,
                    });

                    seg_vids.push(conv_dst);
                  }
                } else {
                  self.report(ErrorKind::UndefinedVariable, span);
                }
              }
            }
          }

          let (result_vid, _sir_value) = if seg_vids.len() == 1 {
            let vid = seg_vids[0];

            (vid, vid)
          } else {
            let dst = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            let sir_val = self.sir.emit(Insn::StringFormat {
              dst,
              segments: seg_vids,
              ty_id: str_ty,
            });

            (dst, sir_val)
          };

          let value_id = self.values.store_int(0);

          self.value_stack.push(value_id);
          self.ty_stack.push(str_ty);
          self.sir_values.push(result_vid);

          self.annotations.push(Annotation {
            node_idx: idx,
            ty_id: str_ty,
          });
        }
      }

      Token::RegexLit => {
        if let Some(NodeValue::Literal(lit_idx)) = self.node_value(idx) {
          self.emit_regex_lit_call(idx, lit_idx);
        }
      }

      Token::String | Token::RawString => {
        // String literals are already interned during
        // tokenization.
        if let Some(NodeValue::Symbol(symbol)) = self.node_value(idx) {
          let ty_id = self.ty_checker.str_type();

          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value =
            self.sir.emit(Insn::ConstString { dst, symbol, ty_id });
          let value_id = self.values.store_string(symbol);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);

          self.annotations.push(Annotation {
            node_idx: idx,
            ty_id,
          });
        }
      }

      // === SELF TYPE ===
      Token::SelfUpper => {
        // In apply context, Self acts as the type name.
        // Do nothing here — struct construction handles
        // it via try_struct_construct looking back at
        // the SelfUpper token and resolving the apply
        // context type name.
      }

      // === SELF VALUE ===
      // `self` in expression context — load the receiver
      // parameter. Added as a local with
      // LocalKind::Parameter during function parameter
      // parsing.
      Token::SelfLower => {
        let sym = Symbol::SELF_LOWER;

        let local_info = self
          .lookup_local(sym)
          .map(|l| (l.value_id, l.ty_id, l.local_kind));

        if let Some((_, ty_id, LocalKind::Parameter)) = local_info {
          let dst = ValueId(self.sir.next_value_id);

          self.sir.next_value_id += 1;

          // self is always param 0.
          let src = LoadSource::Param(0);
          let sv = self.sir.emit(Insn::Load { dst, src, ty_id });
          let rid = self.values.store_runtime(0);

          self.value_stack.push(rid);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sv);
        }
      }

      // === IDENTIFIERS ===
      Token::Ident => {
        // Skip modifier idents (e.g., `lt` in `check@lt`).
        // They are handled by execute_check_modifier at
        // RParen time.
        if idx >= 1 && self.tree.nodes[idx - 1].token == Token::At {
          return;
        }

        if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
          // Inside a component instantiation, a body `mut` resolves
          // to its synthetic per-instance name (`count` → `count$N`)
          // so each instance reads/writes its own cell. A no-op
          // outside instantiation and for non-state symbols.
          let sym = self.resolve_instance_alias(sym);

          // Copy fields to avoid borrow issues.
          let local_info = self.lookup_local(sym).map(|l| {
            (
              l.value_id,
              l.ty_id,
              l.sir_value,
              l.local_kind,
              l.mutability,
              l.span,
            )
          });

          if let Some((_, _, _, _, _, def_span)) = local_info
            && def_span != Span::ZERO
          {
            self.use_def_map.insert(self.tree.spans[idx], def_span);
          }

          if let Some((value_id, ty_id, sir_value, local_kind, mutability, _)) =
            local_info
          {
            // Closure call target: skip pushing if the closure
            // is about to be called. Otherwise it is passed as
            // an argument, or it only shares its name with a
            // method (`value.name()`): push it.
            if matches!(
              self.values.kinds.get(value_id.0 as usize),
              Some(Value::Closure)
            ) && self.ident_is_call_target(idx)
            {
              return;
            }

            // Compile-time constant: re-emit the literal as
            // a fresh SIR instruction each time. No Load,
            // no stack slot. `const_eval_mode` extends this
            // branch to scalar-literal `imu` locals so the
            // template-interp baker can fold across them;
            // the lazy `&&` keeps the lookup cost off the
            // normal-eval hot path.
            let treat_as_constant = local_kind == LocalKind::Constant
              || (self.const_eval_mode
                && mutability == Mutability::No
                && local_kind == LocalKind::Variable
                && self.values.is_scalar_const(value_id, true));

            if treat_as_constant {
              let vi = value_id.0 as usize;

              if vi < self.values.kinds.len() {
                let sv = match self.values.kinds[vi] {
                  Value::Int => {
                    let ii = self.values.indices[vi] as usize;
                    let v = self.values.ints[ii];

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstInt {
                      dst,
                      value: v,
                      ty_id,
                    })
                  }
                  Value::Float => {
                    let fi = self.values.indices[vi] as usize;
                    let v = self.values.floats[fi];

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstFloat {
                      dst,
                      value: v,
                      ty_id,
                    })
                  }
                  Value::Bool => {
                    let bi = self.values.indices[vi] as usize;
                    let v = self.values.bools[bi];

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstBool {
                      dst,
                      value: v,
                      ty_id,
                    })
                  }
                  Value::String => {
                    let si = self.values.indices[vi] as usize;
                    let s = self.values.strings[si];

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstString {
                      dst,
                      symbol: s,
                      ty_id,
                    })
                  }
                  _ => {
                    self.value_stack.push(value_id);
                    self.ty_stack.push(ty_id);

                    if let Some(s) = sir_value {
                      self.sir_values.push(s);
                    }

                    return;
                  }
                };

                self.value_stack.push(value_id);
                self.ty_stack.push(ty_id);
                self.sir_values.push(sv);
              }

              return;
            }

            if self.current_function.is_some() {
              let is_mut = mutability == Mutability::Yes;
              let is_param = local_kind == LocalKind::Parameter;

              if is_param || is_mut {
                // Parameter or mutable local: emit Load.
                // Params use src=param_index (0-7).
                // Mutables use src=100+slot so codegen
                // can distinguish and read from stack.
                let dst = ValueId(self.sir.next_value_id);

                self.sir.next_value_id += 1;

                let src = if let Some(&cap_idx) =
                  self.active_closure_captures.get(&sym)
                {
                  LoadSource::Capture(cap_idx)
                } else if is_param {
                  // Look up param index from the
                  // current function's param list.
                  // Match by name (not body_start) to
                  // avoid collisions with closures.
                  let idx = self
                    .current_function
                    .as_ref()
                    .and_then(|ctx| {
                      self.find_fun(ctx.name).and_then(|f| {
                        f.params.iter().position(|(n, _)| *n == sym)
                      })
                    })
                    .unwrap_or(0) as u32;

                  LoadSource::Param(idx)
                } else {
                  LoadSource::Local(sym)
                };

                // Note a `Fn`-typed param's origin so a later forward
                // into a C-ABI external can mark it a fn-pointer sink.
                let fn_param_origin = match src {
                  LoadSource::Param(idx)
                    if matches!(self.ty_checker.kind_of(ty_id), Ty::Fun(_)) =>
                  {
                    self.current_function.as_ref().map(|c| (c.name, idx))
                  }
                  _ => None,
                };

                let sv = self.sir.emit(Insn::Load { dst, src, ty_id });

                let rid = self.values.store_runtime(0);

                if let Some(origin) = fn_param_origin {
                  self.fn_typed_param_loads.insert(rid, origin);
                }

                self.value_stack.push(rid);
                self.ty_stack.push(ty_id);
                self.sir_values.push(sv);
              } else if sir_value.is_some() {
                // Immutable local: emit Load so
                // liveness analysis tracks it.
                let dst = ValueId(self.sir.next_value_id);
                self.sir.next_value_id += 1;

                let src = match self.active_closure_captures.get(&sym) {
                  Some(&cap_idx) => LoadSource::Capture(cap_idx),
                  None => LoadSource::Local(sym),
                };

                let sv = self.sir.emit(Insn::Load { dst, src, ty_id });

                // For closure locals being passed as
                // arguments, preserve the original
                // ClosureValue so the callee can detect
                // and monomorphize the closure param.
                let vi = value_id.0 as usize;
                let is_closure = vi < self.values.kinds.len()
                  && matches!(self.values.kinds[vi], Value::Closure);

                let push_id = if is_closure {
                  value_id
                } else {
                  self.values.store_runtime(0)
                };

                self.value_stack.push(push_id);
                self.ty_stack.push(ty_id);
                self.sir_values.push(sv);
              }
            } else {
              self.value_stack.push(value_id);
              self.ty_stack.push(ty_id);
              self.sir_values.push(value_id);
            }
          } else {
            // Check global constants (module-level val).
            let global = self
              .global_constant_index
              .get(&sym)
              .map(|&index| &self.global_constants[index])
              .map(|c| (c.value_id, c.ty_id));

            if let Some((gval, gty)) = global {
              // Inline re-emission: emit a fresh ConstInt/
              // ConstFloat/etc into the current function's
              // SIR with a proper ValueId.
              let vi = gval.0 as usize;

              if vi < self.values.kinds.len() {
                let sv = match self.values.kinds[vi] {
                  Value::Int => {
                    let ii = self.values.indices[vi] as usize;

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstInt {
                      dst,
                      value: self.values.ints[ii],
                      ty_id: gty,
                    })
                  }
                  Value::Float => {
                    let fi = self.values.indices[vi] as usize;

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstFloat {
                      dst,
                      value: self.values.floats[fi],
                      ty_id: gty,
                    })
                  }
                  Value::Bool => {
                    let bi = self.values.indices[vi] as usize;

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstBool {
                      dst,
                      value: self.values.bools[bi],
                      ty_id: gty,
                    })
                  }
                  Value::String => {
                    let si = self.values.indices[vi] as usize;

                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::ConstString {
                      dst,
                      symbol: self.values.strings[si],
                      ty_id: gty,
                    })
                  }
                  _ => ValueId(u32::MAX),
                };

                self.value_stack.push(gval);
                self.ty_stack.push(gty);
                self.sir_values.push(sv);

                return;
              }
            }

            // Check if this identifier is a known function
            // — call handling happens at RParen, not here.
            // Functions come from prelude imports or
            // explicit `load` — no hardcoded builtins.
            let is_fun = self.has_fun(sym);
            let sym_str = self.interner.get(sym);
            let is_enum = self.has_enum(sym);
            let is_struct =
              self.ty_checker.ty_table.struct_intern_lookup(sym).is_some();

            // Field/method name idents appear before Dot
            // in postfix order. Push a placeholder so the
            // Dot handler has two values to pop (receiver +
            // member). The actual field name is resolved
            // from the tree node, not the stack value.
            let is_pack = self.pack_names.contains(&sym);

            let next_tok = self.tree.nodes.get(idx + 1).map(|n| n.token);

            let is_dot_member = next_tok == Some(Token::Dot);

            // A pack ident in a *dot* chain (`pack.fn()`)
            // needs a value-stack placeholder so the Dot
            // handler sees a balanced stack. A pack ident
            // before `::` (`pack::fn()`) needs NO push —
            // `execute_enum_access` walks the tree directly
            // and doesn't pop a value. The two forms must
            // not collapse: pushing for both leaves a
            // phantom that the next call consumes as a
            // stale operand. Either way, the bottom
            // `!is_pack` check below skips `Undefined
            // variable` so the ident isn't misreported.
            if is_dot_member || (is_pack && next_tok == Some(Token::Dot)) {
              // Pack-prefix idents (`inner`, `inner2` in
              // `inner.inner2.hello()`) are namespace
              // segments — not variables. Push a
              // placeholder so the Dot / call sites see
              // balanced stacks; `execute_potential_call`
              // walks the tree to build the mangled name
              // (`inner::inner2::hello`).
              let placeholder = self.values.store_runtime(0);

              self.value_stack.push(placeholder);
              self.ty_stack.push(self.ty_checker.unit_type());
              self.sir_values.push(ValueId(u32::MAX));
            } else if is_fun && !self.ident_is_call_target(idx) {
              // Fun name used as a first-class value (e.g.
              // `ho(direct)` passing `direct` to a `Fn(...)`
              // parameter). Push a synthetic `Value::Closure`
              // with zero captures pointing at the fun —
              // downstream the closure-param mono path
              // (line ~10025) sees `Value::Closure` at the
              // arg slot, builds a `__cl<fun>` specialization
              // of the callee, and binds the param to this
              // fun's name so `f(x)` inside the body lowers
              // to `call <fun>(x)` directly.
              //
              // `ident_is_call_target` mirrors
              // `resolve_call_target`'s logic: direct (`f(`)
              // OR operator-separated (`a + f(` / `a && f(`)
              // both keep the ident as a callee and must NOT
              // push a closure value — that would land on the
              // operator's operand stack and break the binop.
              let fun_def = self.find_fun(sym);

              let fun_ty = if let Some(fd) = fun_def {
                let param_tys: Vec<TyId> =
                  fd.params.iter().map(|(_, t)| *t).collect();
                let fun_ty_id =
                  self.ty_checker.ty_table.intern_fun(param_tys, fd.return_ty);

                self.ty_checker.intern_ty(Ty::Fun(fun_ty_id))
              } else {
                self.ty_checker.unit_type()
              };

              let closure_val = self.values.store_closure(ClosureValue {
                fun_name: sym,
                captures: Vec::new(),
              });

              // Materialize the function's real address. A
              // bare fn name captures nothing, so it can flow
              // as a code pointer into an FFI / binding. A
              // devirtualizable `g()` ignores this and DCE
              // reclaims it; only a real-pointer use reads it.
              let fn_addr = self.emit_fn_addr(sym);

              self.value_stack.push(closure_val);
              self.ty_stack.push(fun_ty);
              self.sir_values.push(fn_addr);
            } else if sym_str == "channel" && self.ident_is_call_target(idx) {
              // `channel` is a compiler intrinsic, not a
              // FunDef — skip the undefined-variable report
              // here and let `execute_potential_call` route
              // the RParen through `execute_channel_builtin`.
            } else if let Some((item, items)) = self.list_item_self
              && sym == item
            {
              // `t` is the firing row `todos[zo_event_row()]`, so
              // lower it as a reactive `ArrayIndex` on the list.
              let items_ty = self
                .lookup_local(items)
                .map(|l| l.ty_id)
                .unwrap_or_else(|| self.ty_checker.error_type());

              let elem_ty = match self.ty_checker.kind_of_ro(items_ty) {
                Ty::Array(aid) => self
                  .ty_checker
                  .ty_table
                  .array(aid)
                  .map(|arr| arr.elem_ty)
                  .unwrap_or(items_ty),
                _ => items_ty,
              };

              let arr_dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let arr_sv = self.sir.emit(Insn::Load {
                dst: arr_dst,
                src: LoadSource::Local(items),
                ty_id: items_ty,
              });

              let row_dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let int_ty = self.ty_checker.int_type();
              let event_row = self.interner.intern("zo_event_row");
              let row_sv = self.sir.emit(Insn::Call {
                dst: row_dst,
                name: event_row,
                callee_pack: None,
                args: Vec::new(),
                ty_id: int_ty,
              });

              let elem_dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let elem_sv = self.sir.emit(Insn::ArrayIndex {
                dst: elem_dst,
                array: arr_sv,
                index: row_sv,
                ty_id: elem_ty,
                owner: Some(items),
              });

              // Publish the list as the index root so `t.field = …`
              // checks mutability on the (mutable) list, not `t`.
              self.last_index_root = Some(items);

              let rid = self.values.store_runtime(0);

              self.value_stack.push(rid);
              self.ty_stack.push(elem_ty);
              self.sir_values.push(elem_sv);
            } else if self.list_item_index_param == Some(sym) {
              // The captured map index `i`: the map closure never
              // runs per-row, so read the firing row via
              // `zo_event_row()`.
              let dst = ValueId(self.sir.next_value_id);

              self.sir.next_value_id += 1;

              let int_ty = self.ty_checker.int_type();
              let event_row = self.interner.intern("zo_event_row");
              let sv = self.sir.emit(Insn::Call {
                dst,
                name: event_row,
                callee_pack: None,
                args: Vec::new(),
                ty_id: int_ty,
              });
              let rid = self.values.store_runtime(0);

              self.value_stack.push(rid);
              self.ty_stack.push(int_ty);
              self.sir_values.push(sv);
            } else if !is_fun
              && !is_enum
              && !is_struct
              && !is_pack
              && !(next_tok == Some(Token::ColonColon)
                && self.is_pack_chain_segment(idx))
            {
              let span = self.tree.spans[idx];

              self.report_undefined_variable(sym, span);

              let error_id = self.values.store_runtime(u32::MAX);

              self.value_stack.push(error_id);
              self.ty_stack.push(self.ty_checker.error_type());
            }
          }

          // Record use→def for same-file function refs.
          // Cross-file defs (owning_pack differs from this
          // file) are left out — the LSP fallback resolves
          // them via pack_paths + file read.
          if local_info.is_none()
            && let Some(f) = self.find_fun(sym)
            && f.span != Span::ZERO
            && (f.owning_pack.is_none() || f.owning_pack == self.implicit_pack)
          {
            self.use_def_map.insert(self.tree.spans[idx], f.span);
          }
        }
      }

      // === ARRAYS ===
      Token::LBracket => {
        // Determine context: indexing (preceded by a
        // token that left a value on the stack) or
        // literal. Value-producing predecessors:
        //   Ident     — variable pushed directly.
        //   RBracket  — chained indexing `m[0][0]`.
        //   SelfLower — `self[i]` inside apply bodies.
        //   Dot       — field access `a.b[i]` (Shunting
        //               Yard emits `a b Dot` before `[`).
        //   RParen    — call result `f()[i]`.
        let is_indexing = idx > 0
          && matches!(
            self.tree.nodes[idx - 1].token,
            Token::Ident
              | Token::RBracket
              | Token::SelfLower
              | Token::Dot
              | Token::RParen
          );

        // Resolve the array's root binding once, here, where
        // its shape is in front of us. `arr[` → the ident;
        // `self.f[` → walk the receiver chain; `m[i][` → the
        // inner index already resolved the same root, inherit
        // it O(1). Carried on the ctx so the store handler
        // never re-scans SIR for provenance.
        let array_name = if is_indexing && idx > 0 {
          match self.tree.nodes[idx - 1].token {
            Token::Ident => self.node_value(idx - 1).and_then(|v| match v {
              NodeValue::Symbol(s) => Some(s),
              _ => None,
            }),
            Token::SelfLower => Some(Symbol::SELF_LOWER),
            Token::Dot => self.field_assign_root(idx - 1),
            Token::RBracket => self.last_index_root,
            _ => None,
          }
        } else {
          None
        };

        let depth = self.sir_values.len();

        self.array_ctx.push(ArrayCtx {
          is_indexing,
          depth,
          array_name,
          ellipsis_at: None,
        });
      }

      Token::Ellipsis => {
        // Mark the position of `...` inside the active
        // array literal. Expansion happens at `]` once we
        // know the prefix and the optional count. Outside
        // an array literal `...` is not a valid token (the
        // parser already rejects it), so a missing context
        // here means a malformed tree — silently ignore.
        if let Some(ctx) = self.array_ctx.last_mut()
          && !ctx.is_indexing
        {
          ctx.ellipsis_at = Some(self.sir_values.len());
        }
      }

      Token::RBracket => {
        if let Some(ctx) = self.array_ctx.pop() {
          let ArrayCtx {
            is_indexing,
            depth,
            array_name,
            ellipsis_at,
          } = ctx;
          let int_ty = self.ty_checker.int_type();

          if is_indexing {
            // Publish the resolved root for a following `=`
            // store (and for an enclosing chained index).
            self.last_index_root = array_name;

            // Slice (`s[lo..hi]` / `s[lo..=hi]`). Detect by
            // looking at the node immediately before the
            // closing bracket — the parser emits postorder,
            // so `DotDot` / `DotDotEq` sits at `idx - 1`.
            // Compile-time only in v1: both bounds and the
            // receiver must be compile-time constants. A
            // runtime slice would need a view layout or
            // heap allocation, neither of which exist yet.
            let is_slice = idx > 0
              && matches!(
                self.tree.nodes[idx - 1].token,
                Token::DotDot | Token::DotDotEq
              );

            if is_slice {
              self.execute_str_slice_const(idx, depth);

              return;
            }

            // Pop index and array from stacks.
            if let (Some(_idx_val), Some(idx_ty)) =
              (self.value_stack.pop(), self.ty_stack.pop())
            {
              let idx_sir = self.sir_values.pop().unwrap_or(ValueId(u32::MAX));

              // Pop array/string value.
              if let (Some(_arr_val), Some(arr_ty)) =
                (self.value_stack.pop(), self.ty_stack.pop())
              {
                let arr_sir =
                  self.sir_values.pop().unwrap_or(ValueId(u32::MAX));

                let span = self.tree.spans[idx];

                // Validate index type is integer.
                let idx_is_int =
                  matches!(self.ty_checker.resolve_ty(idx_ty), Ty::Int { .. });

                if !idx_is_int {
                  self.report(ErrorKind::InvalidIndex, span);
                }

                let dst = ValueId(self.sir.next_value_id);

                self.sir.next_value_id += 1;

                // Resolve element type from the base type.
                let base_ty = self.ty_checker.resolve_ty(arr_ty);

                let elem_ty = match base_ty {
                  Ty::Array(aid) => match self.ty_checker.ty_table.array(aid) {
                    Some(at) => at.elem_ty,
                    None => int_ty,
                  },
                  Ty::Str => self.ty_checker.char_type(),
                  _ => {
                    self.report(ErrorKind::InvalidIndex, span);

                    int_ty
                  }
                };

                let sv = self.sir.emit(Insn::ArrayIndex {
                  dst,
                  array: arr_sir,
                  index: idx_sir,
                  ty_id: elem_ty,
                  owner: array_name,
                });

                let rid = self.values.store_runtime(0);

                self.value_stack.push(rid);
                self.ty_stack.push(elem_ty);
                self.sir_values.push(sv);
              }
            }
          } else {
            // Array literal: collect elements from
            // stacks (everything since depth).
            let total = self.sir_values.len().saturating_sub(depth);
            let span = self.tree.spans[idx];

            // Resolve `...` repeat literal into a flat element
            // list before the regular path runs. Three forms:
            //   [v...]        — N from `[N]T` annotation
            //   [v...n]       — N from a literal int after `...`
            //   [v1,v2,v3...] — N from annotation, last value
            //                   spreads to fill the remainder
            let (prefix_count, final_count) = if let Some(eat) = ellipsis_at {
              let prefix = eat.saturating_sub(depth);
              let post = total.saturating_sub(prefix);

              if prefix == 0 {
                self.report(ErrorKind::ExpectedExpression, span);

                (0, 0)
              } else if post == 1 {
                // [v...n] — pop the count from stacks. Must be
                // an integer literal in v1.
                let n = self.value_stack.last().and_then(|vid| {
                  let i = vid.0 as usize;

                  if i < self.values.kinds.len()
                    && matches!(self.values.kinds[i], Value::Int)
                  {
                    let ii = self.values.indices[i] as usize;
                    Some(self.values.ints[ii] as u32)
                  } else {
                    None
                  }
                });

                self.value_stack.pop();
                self.ty_stack.pop();
                self.sir_values.pop();

                match n {
                  Some(n) if (n as usize) >= prefix => (prefix, n as usize),
                  Some(_) => {
                    self.report(ErrorKind::RepeatLengthMismatch, span);
                    (prefix, prefix)
                  }
                  None => {
                    self.report(ErrorKind::RepeatCountNotConst, span);
                    (prefix, prefix)
                  }
                }
              } else if post == 0 {
                // [v...] — pull N from the pending decl's
                // annotated `[N]T` type.
                let n = self
                  .pending_decl
                  .as_ref()
                  .and_then(|d| d.annotated_ty)
                  .and_then(|t| match self.ty_checker.resolve_ty(t) {
                    Ty::Array(aid) => self
                      .ty_checker
                      .ty_table
                      .array(aid)
                      .and_then(|at| at.size.map(|s| s as usize)),
                    _ => None,
                  });

                match n {
                  Some(n) if n >= prefix => (prefix, n),
                  Some(_) => {
                    self.report(ErrorKind::RepeatLengthMismatch, span);
                    (prefix, prefix)
                  }
                  None => {
                    self.report(ErrorKind::RepeatRequiresKnownLength, span);
                    (prefix, prefix)
                  }
                }
              } else {
                // > 1 nodes after `...`: parser should reject
                // this, but be defensive.
                self.report(ErrorKind::UnexpectedToken, span);
                (prefix, prefix)
              }
            } else {
              (total, total)
            };

            // Element type from the first prefix element on
            // the stacks; empty literals get a fresh var.
            let elem_ty = if depth < self.ty_stack.len() {
              self.ty_stack[depth]
            } else {
              self.ty_checker.fresh_var()
            };

            // Pop the prefix in reverse to recover original
            // order.
            let mut prefix_elems = Vec::with_capacity(prefix_count);

            for _ in 0..prefix_count {
              if let Some(sv) = self.sir_values.pop() {
                prefix_elems.push(sv);
              }

              self.value_stack.pop();
              self.ty_stack.pop();
            }

            prefix_elems.reverse();

            // Spread the last prefix element to reach
            // final_count. If no `...` was seen, this loop
            // doesn't run (final_count == prefix_count).
            let mut elements = Vec::with_capacity(final_count);

            elements.extend_from_slice(&prefix_elems);

            if final_count > prefix_count
              && let Some(spread) = prefix_elems.last().copied()
            {
              for _ in 0..(final_count - prefix_count) {
                elements.push(spread);
              }
            }

            let arr_ty_id = self
              .ty_checker
              .ty_table
              .intern_array(elem_ty, Some(final_count as u32));

            let arr_ty = self.ty_checker.intern_ty(Ty::Array(arr_ty_id));
            let arr_ty = self.bounded_ty(arr_ty, idx);

            let dst = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            let sv = self.sir.emit(Insn::ArrayLiteral {
              dst,
              elements,
              ty_id: arr_ty,
            });

            let rid = self.values.store_runtime(0);

            self.value_stack.push(rid);
            self.ty_stack.push(arr_ty);
            self.sir_values.push(sv);
          }
        }
      }

      // === FUNCTION TYPE ANNOTATION: Fn(T1, T2) -> R ===
      Token::FnType => {
        let (ty_id, skip_to) = self.resolve_fn_type(idx);
        let value_id = self.values.store_type(ty_id);

        self.value_stack.push(value_id);
        self.ty_stack.push(self.ty_checker.type_type());

        self.skip_until = skip_to;
      }

      // === TYPE LITERALS ===
      _ if header.token.is_ty() => {
        let ty_id = self.resolve_type_token(idx);
        let value_id = self.values.store_type(ty_id);

        self.value_stack.push(value_id);
        self.ty_stack.push(self.ty_checker.type_type());
      }

      // === FIELD ACCESS / METHOD CALL: tup.0, s.lo, s.method() ===
      Token::Dot if self.value_stack.len() >= 2 => {
        // Shunting Yard reorders `obj . member` to postfix:
        // `obj member .`. Stack: [..., obj_val, member_val].

        // Pack-dotted chain (`pack.fn()`,
        // `outer.inner.fn()`): the Idents on the stack are
        // pure namespace placeholders, not runtime values,
        // and resolution to the mangled callee happens at
        // RParen. Collapse the two placeholders into a
        // single placeholder for intermediate chain dots
        // (`outer . inner` in `outer.inner.fn()`), or drop
        // both for the leaf dot that precedes `(` — there
        // is no receiver-as-`self` to preserve.
        if self.is_pack_chain_dot(idx) {
          self.value_stack.pop();
          self.ty_stack.pop();
          self.sir_values.pop();
          self.value_stack.pop();
          self.ty_stack.pop();
          self.sir_values.pop();

          let next_is_call = idx + 1 < self.tree.nodes.len()
            && self.tree.nodes[idx + 1].token == Token::LParen;

          if !next_is_call {
            // Intermediate dot: keep a placeholder on the
            // stack for the next Ident in the chain to pair
            // with.
            let placeholder = self.values.store_runtime(0);

            self.value_stack.push(placeholder);
            self.ty_stack.push(self.ty_checker.unit_type());
            self.sir_values.push(ValueId(u32::MAX));
          }

          return;
        }

        // Peek at receiver type to detect method calls.
        // If the member is a method (not a field), skip
        // the Dot — execute_potential_call will handle
        // it at RParen.
        if self.is_dot_method_call(idx) {
          // Stash the receiver's type before we pop the
          // member ident — the dispatch site (RParen)
          // can no longer recover it from the stack
          // because args will have been pushed in
          // between. Keyed by the Dot's tree index.
          if self.ty_stack.len() >= 2 {
            let recv_ty = self.ty_stack[self.ty_stack.len() - 2];

            // For bare-ident receivers, capture the
            // symbol too — apply-method dispatch
            // (`execute_dot_method_call`) consults
            // `local_struct_type_args[recv_sym]` for
            // monomorphization. Non-ident receivers
            // (`s[0].m()`, `f().m()`) yield None and
            // skip the mono path.
            let recv_sym =
              if idx >= 2 && self.tree.nodes[idx - 2].token == Token::Ident {
                match self.node_value(idx - 2) {
                  Some(NodeValue::Symbol(s)) => Some(s),
                  _ => None,
                }
              } else {
                None
              };

            self.dot_method_recv_ty.insert(idx, (recv_ty, recv_sym));
          }

          // Don't consume stack — method call needs
          // the receiver as an argument.
          // Pop only the method name ident from stacks
          // (it's not a real value).
          self.value_stack.pop();
          self.ty_stack.pop();
          self.sir_values.pop();
          return;
        }

        // Pop index (integer literal or field name).
        let idx_val = self.value_stack.pop().unwrap();
        let _idx_ty = self.ty_stack.pop();

        self.sir_values.pop();

        // Pop struct/tuple.
        let _tup_val = self.value_stack.pop().unwrap();

        let tup_ty = self.ty_stack.pop().unwrap_or(self.ty_checker.unit_type());

        let tup_sir = self.sir_values.pop().unwrap_or(ValueId(u32::MAX));

        // Read the integer index from ValueStorage.
        let mut field_idx = {
          let vi = idx_val.0 as usize;

          if vi < self.values.kinds.len()
            && matches!(self.values.kinds[vi], Value::Int)
          {
            let ii = self.values.indices[vi] as usize;
            self.values.ints[ii] as u32
          } else {
            0
          }
        };

        // Resolve element type from tuple type.
        // Use kind_of to follow type variable indirections
        // (e.g. when tuple was inferred via := binding).
        let elem_ty = if let Ty::Tuple(tid) = self.ty_checker.kind_of(tup_ty) {
          if let Some(tup) = self.ty_checker.ty_table.tuple(tid) {
            let elems = self.ty_checker.ty_table.tuple_elems(tup);

            if (field_idx as usize) < elems.len() {
              elems[field_idx as usize]
            } else {
              // Out of bounds — compile error.
              let span = self.tree.spans[idx];

              self.report(ErrorKind::TypeMismatch, span);
              self.ty_checker.error_type()
            }
          } else {
            self.ty_checker.unit_type()
          }
        } else if let Ty::Struct(sid) = self.ty_checker.kind_of(tup_ty) {
          // Struct field access: resolve field name.
          if let Some(st) = self.ty_checker.ty_table.struct_ty(sid) {
            let st = *st;
            let fields = self.ty_checker.ty_table.struct_fields(&st).to_vec();

            // idx_val is the field name ident.
            let field_name = self.node_value(idx - 1).and_then(|v| match v {
              NodeValue::Symbol(s) => Some(s),
              _ => None,
            });

            if let Some(fname) = field_name {
              let resolved = match fields
                .iter()
                .enumerate()
                .find(|(_, f)| f.name == fname)
              {
                Some((i, f)) => {
                  field_idx = i as u32;
                  f.ty_id
                }
                None => {
                  // Unknown field.
                  let span = self.tree.spans[idx];

                  self.report(ErrorKind::InvalidFieldAccess, span);

                  self.ty_checker.unit_type()
                }
              };

              // For generic structs, the shared field type
              // is still an `Ty::Infer(_)` placeholder. The
              // construction-time stash carries the
              // resolved per-instance type — look up the
              // receiver local and override.
              if matches!(self.ty_checker.kind_of(resolved), Ty::Infer(_))
                && idx >= 2
              {
                // The receiver is a bound local (`b.field`) or
                // `self` inside an apply method. Both stash their
                // per-instance concrete field types under their
                // name; `self` tokenizes as `SelfLower`, not
                // `Ident`, so match it explicitly.
                let recv_sym = match self.tree.nodes[idx - 2].token {
                  Token::Ident => match self.node_value(idx - 2) {
                    Some(NodeValue::Symbol(sym)) => Some(sym),
                    _ => None,
                  },
                  Token::SelfLower => Some(self.interner.intern("self")),
                  _ => None,
                };

                recv_sym
                  .and_then(|s| self.local_struct_field_tys.get(&s.as_u32()))
                  .and_then(|tys| tys.get(field_idx as usize).copied())
                  .unwrap_or(resolved)
              } else {
                resolved
              }
            } else {
              self.ty_checker.unit_type()
            }
          } else {
            self.ty_checker.unit_type()
          }
        } else if matches!(self.ty_checker.kind_of(tup_ty), Ty::Array(_)) {
          // Array property access: only `.len` supported.
          let member_name = self.node_value(idx - 1).and_then(|v| match v {
            NodeValue::Symbol(s) => Some(s),
            _ => None,
          });

          let is_len =
            member_name.is_some_and(|s| self.interner.get(s) == "len");

          if is_len {
            let int_ty = self.ty_checker.int_type();
            let dst = ValueId(self.sir.next_value_id);

            self.sir.next_value_id += 1;

            // A bare-ident receiver names the list, so codegen can
            // read a reactive list's length from its cell.
            let owner = (idx >= 2
              && self.tree.nodes[idx - 2].token == Token::Ident)
              .then(|| self.node_value(idx - 2))
              .flatten()
              .and_then(|v| match v {
                NodeValue::Symbol(sym) => Some(sym),
                _ => None,
              });

            let sv = self.sir.emit(Insn::ArrayLen {
              dst,
              array: tup_sir,
              ty_id: int_ty,
              owner,
            });

            let rid = self.values.store_runtime(0);

            self.value_stack.push(rid);
            self.ty_stack.push(int_ty);
            self.sir_values.push(sv);

            return;
          }

          let span = self.tree.spans[idx];

          self.report(ErrorKind::InvalidFieldAccess, span);

          self.ty_checker.unit_type()
        } else if matches!(self.ty_checker.kind_of(tup_ty), Ty::Str) {
          // String property access: only `.len` supported.
          let member_name = self.node_value(idx - 1).and_then(|v| match v {
            NodeValue::Symbol(s) => Some(s),
            _ => None,
          });

          let is_len =
            member_name.is_some_and(|s| self.interner.get(s) == "len");

          if is_len {
            // String layout: [len:8][data...]. Same as ArrayLen.
            let int_ty = self.ty_checker.int_type();
            let dst = ValueId(self.sir.next_value_id);

            self.sir.next_value_id += 1;

            let sv = self.sir.emit(Insn::ArrayLen {
              dst,
              array: tup_sir,
              ty_id: int_ty,
              owner: None,
            });

            let rid = self.values.store_runtime(0);

            self.value_stack.push(rid);
            self.ty_stack.push(int_ty);
            self.sir_values.push(sv);

            return;
          }

          let is_data_ptr =
            member_name.is_some_and(|s| self.interner.get(s) == "data_ptr");

          if is_data_ptr {
            // str pointer + 8 = address of UTF-8 payload.
            let s64_ty = self.ty_checker.s64_type();

            let const_8 = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;
            self.sir.emit(Insn::ConstInt {
              dst: const_8,
              value: 8,
              ty_id: s64_ty,
            });

            let dst = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            let sv = self.sir.emit(Insn::BinOp {
              dst,
              op: BinOp::Add,
              lhs: tup_sir,
              rhs: const_8,
              ty_id: s64_ty,
            });

            let rid = self.values.store_runtime(0);

            self.value_stack.push(rid);
            self.ty_stack.push(s64_ty);
            self.sir_values.push(sv);

            return;
          }

          let span = self.tree.spans[idx];

          self.report(ErrorKind::InvalidFieldAccess, span);

          self.ty_checker.unit_type()
        } else {
          self.ty_checker.unit_type()
        };

        let dst = ValueId(self.sir.next_value_id);

        self.sir.next_value_id += 1;

        let sv = self.sir.emit(Insn::TupleIndex {
          dst,
          tuple: tup_sir,
          index: field_idx,
          ty_id: elem_ty,
        });

        let rid = self.values.store_runtime(0);

        self.value_stack.push(rid);
        self.ty_stack.push(elem_ty);
        self.sir_values.push(sv);
      }

      // === BINARY OPERATORS ===
      Token::Plus => self.execute_binop(BinOp::Add, idx),
      Token::PlusPlus => self.execute_concat(idx),
      Token::Minus => self.execute_binop(BinOp::Sub, idx),
      Token::UnaryMinus => self.execute_unop(UnOp::Neg, idx),
      Token::Star => self.execute_binop(BinOp::Mul, idx),
      Token::Slash => self.execute_binop(BinOp::Div, idx),
      Token::Percent => self.execute_binop(BinOp::Rem, idx),

      // === COMPARISON OPERATORS ===
      Token::EqEq => self.execute_binop(BinOp::Eq, idx),
      Token::BangEq => self.execute_binop(BinOp::Neq, idx),
      Token::Lt => self.execute_binop(BinOp::Lt, idx),
      Token::LtEq => self.execute_binop(BinOp::Lte, idx),
      Token::Gt => self.execute_binop(BinOp::Gt, idx),
      Token::GtEq => self.execute_binop(BinOp::Gte, idx),

      // === LOGICAL OPERATORS ===
      Token::AmpAmp => self.execute_logical_binop(BinOp::And, idx),
      Token::PipePipe => self.execute_logical_binop(BinOp::Or, idx),

      // === BITWISE OPERATORS ===
      Token::Amp => self.execute_binop(BinOp::BitAnd, idx),
      Token::Pipe => self.execute_binop(BinOp::BitOr, idx),
      Token::Caret => self.execute_binop(BinOp::BitXor, idx),
      Token::LShift => self.execute_binop(BinOp::Shl, idx),
      Token::RShift => self.execute_binop(BinOp::Shr, idx),

      // === UNARY OPERATORS ===
      Token::Bang => {
        if self.value_stack.is_empty() {
          self.pending_unop = Some((UnOp::Not, idx));
        } else {
          self.execute_unop(UnOp::Not, idx);
        }
      }

      // === TYPE CAST: expr as Type ===
      Token::As => {
        // The next token should be a type keyword. Read it
        // and emit Cast. The value to cast is on the stack.
        if idx + 1 < self.tree.nodes.len()
          && self.tree.nodes[idx + 1].token.is_ty()
        {
          let to_ty = self.resolve_type_token(idx + 1);

          self.skip_until = idx + 2;

          if let (Some(_val), Some(from_ty)) =
            (self.value_stack.pop(), self.ty_stack.pop())
          {
            let src_sir = self.sir_values.pop().unwrap_or(ValueId(u32::MAX));

            let dst = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            let sv = self.sir.emit(Insn::Cast {
              dst,
              src: src_sir,
              from_ty,
              to_ty,
            });

            let rid = self.values.store_runtime(0);

            self.value_stack.push(rid);
            self.ty_stack.push(to_ty);
            self.sir_values.push(sv);
          }
        }
      }

      // === ENUM VARIANT ACCESS: Foo::Ok ===
      Token::ColonColon => {
        self.execute_enum_access(idx);
      }

      // === TYPE ANNOTATION / TERNARY FALSE ARM ===
      // === TYPE ANNOTATION ===
      Token::Colon => {
        if self
          .branch_stack
          .last()
          .is_some_and(|c| c.kind == BranchKind::Ternary && c.branch_emitted)
        {
          let ctx_idx = self.branch_stack.len() - 1;
          let ctx = self.branch_stack.last().unwrap();
          let end_label = ctx.end_label;
          let else_label = ctx.else_label.unwrap();
          let has_sink = ctx.value_sink.is_some();

          // Emit Return for the true arm — handles both
          // explicit `return when ...` and implicit return
          // (when as last expression in non-void function).
          //
          // Skipped when the ternary has a value_sink:
          // the sink captures the arm's value for the
          // merge Load, and that merged Load is what the
          // function ultimately returns. Emitting Return
          // here would consume the value before the Store
          // and break the φ.
          if !has_sink {
            let unit_ty = self.ty_checker.unit_type();
            let needs_return = self
              .current_function
              .as_ref()
              .is_some_and(|fc| fc.pending_return || fc.return_ty != unit_ty);

            if needs_return {
              let sir_val = self.sir_values.last().copied();
              let ty = self.ty_stack.last().copied().unwrap_or(unit_ty);

              self.emit_return_drops();

              self.sir.emit(Insn::Return {
                value: sir_val,
                ty_id: ty,
              });

              // Pop the true arm value so it doesn't leak
              // into the false arm (same fix as
              // check_pending_return).
              if sir_val.is_some() {
                self.value_stack.pop();
                self.ty_stack.pop();
                self.sir_values.pop();
              }

              if let Some(fun_ctx) = &mut self.current_function {
                fun_ctx.has_explicit_return = true;
              }
            }
          }

          // φ merge: capture the true-arm's value into the
          // ternary's sink. pops stack top if the sink is
          // live; no-op otherwise. must happen BEFORE the
          // Jump so the Store lands on the true-arm's
          // control-flow path.
          if has_sink {
            self.emit_branch_sink_store(ctx_idx);
          }

          self.sir.emit(Insn::Jump { target: end_label });
          self.sir.emit(Insn::Label { id: else_label });
        } else {
          self.execute_ty_annotation(idx);
        }
      }

      // === TEMPLATE TOKENS ===
      Token::TemplateAssign => {
        let children_end = (header.child_start + header.child_count()) as usize;
        self.execute_template_assign(idx, children_end);
      }

      Token::TemplateFragmentStart => {
        let children_end = (header.child_start + header.child_count()) as usize;
        self.execute_template_fragment(idx, children_end);
        // Skip past the fragment so the parent loop
        // doesn't reprocess tag/text tokens.
        self.skip_until = children_end;
      }

      Token::TemplateText => {
        // Template text is now interned in tokenizer and comes as Symbol
        if let Some(NodeValue::Symbol(symbol)) = self.node_value(idx) {
          let value_id = self.values.store_string(symbol);
          self.value_stack.push(value_id);
          self.ty_stack.push(self.ty_checker.str_type());
        }
      }

      // === CONTROL FLOW ===
      Token::Return => self.execute_return(idx),

      // === STRUCTURED CONCURRENCY ===
      Token::Nursery => {
        self.execute_nursery(idx, header);
      }
      Token::Spawn => {
        self.execute_spawn(idx, header);
      }
      Token::Await => {
        self.execute_await(idx);
      }
      Token::Select => {
        self.execute_select(idx, header);
      }
      Token::Supervise => {
        self.execute_supervise(idx, header);
      }

      Token::Break => {
        if let Some(ctx) = self
          .branch_stack
          .iter()
          .rev()
          .find(|c| matches!(c.kind, BranchKind::While | BranchKind::For))
        {
          self.sir.emit(Insn::Jump {
            target: ctx.end_label,
          });
        }
      }

      Token::Continue => {
        let enclosing_loop = self
          .branch_stack
          .iter()
          .rev()
          .find(|c| matches!(c.kind, BranchKind::While | BranchKind::For))
          .map(|ctx| (ctx.for_counter, ctx.loop_label, ctx.end_label));

        if let Some((counter, loop_label, end_label)) = enclosing_loop {
          // A `for` loop steps its counter before it goes back
          // to the condition.
          if let Some(counter) = counter {
            self.emit_for_step(counter, end_label);
          }

          if let Some(loop_label) = loop_label {
            self.sir.emit(Insn::Jump { target: loop_label });
          }
        }
      }

      // === STATEMENT TERMINATOR ===
      Token::Semicolon => {
        // The statement ends here, so any pending short-circuit
        // RHS is complete — finalize before the assignment /
        // declaration consumes the merged value.
        self.sc_force_finalize = true;
        self.apply_deferred_short_circuit();
        self.sc_force_finalize = false;

        // Close ternary expressions.
        while self
          .branch_stack
          .last()
          .is_some_and(|c| c.kind == BranchKind::Ternary)
        {
          // φ: capture the false-arm's value into the
          // ternary's sink (mirrors the true-arm Store
          // emitted at the ternary's `:`). must happen
          // BEFORE the merge Label so both arms' paths
          // reach a Store before reconverging.
          let ctx_idx = self.branch_stack.len() - 1;

          self.emit_branch_sink_store(ctx_idx);

          let ctx = self.branch_stack.pop().unwrap();

          self.sir.emit(Insn::Label { id: ctx.end_label });

          // Merge: load the sink as the ternary's
          // result and push it onto the stacks. pure
          // no-op when the ternary is in statement
          // position (no sink).
          self.emit_branch_sink_load(&ctx);
        }

        // Finalize pending compound assignment (x += expr;).
        let _had_compound = self.pending_compound.is_some();
        self.finalize_pending_compound();

        // Finalize pending assignment (x = expr;).
        self.finalize_pending_array_assign();
        self.finalize_pending_field_assign();

        let had_assign = self.pending_assign.is_some();
        self.finalize_pending_assign();

        // Finalize any pending variable declaration.
        let had_decl = self.pending_decl.is_some();
        self.finalize_pending_decl();

        // Flush deferred binops before return — without
        // this, `return x * fact(x - 1)` loses the `*`
        // because the Call result is taken as the return
        // value before the deferred Mul resolves.
        self.apply_deferred_binop();

        // Clear any deferred binops that couldn't be
        // applied because the operand stack was empty —
        // they can't belong to the next statement, and
        // leaving them would let the next statement's
        // first pushed value be consumed as a stale rhs.
        //
        // Repro: `check((1) == 1); check(a | b == c);` —
        // the Eq from the first statement defers (parser
        // emits it before the second operand), Semicolon
        // fires before the defer resolves, and the second
        // statement's first push gets eaten as Eq's rhs.
        // Fix: discard any remaining deferred binops here;
        // statement boundaries are hard barriers for the
        // defer queue.
        self.deferred_binops.clear();
        // Same barrier applies to deferred short-circuits
        // that never finalized (e.g. malformed expressions).
        // Emit the dangling `end_label` for each — otherwise
        // the emitted `BranchIfNot` targets an undefined
        // label and codegen produces an invalid jump.
        while let Some(pending) = self.deferred_short_circuits.pop() {
          self.sir.emit(Insn::Label {
            id: pending.end_label,
          });
        }

        // Check if we have a pending return to complete.
        let had_return = self
          .current_function
          .as_ref()
          .is_some_and(|ctx| ctx.pending_return);
        self.check_pending_return();

        // Enforce grammar: assign_stmt and expr_stmt are
        // only valid inside function bodies.
        if self.current_function.is_none()
          && self.apply_context.is_none()
          && self.pack_context.is_empty()
          && (had_assign || (!had_decl && !had_return))
        {
          let span = self.tree.spans[idx];

          self.report(ErrorKind::InvalidTopLevelItem, span);
        }

        // If nothing consumed the stacks, discard the
        // expression value so it doesn't leak to `}`.
        if !had_assign && !had_decl && !had_return {
          self.value_stack.pop();
          self.ty_stack.pop();
          self.sir_values.pop();
        }
      }

      // === ASSIGNMENT ===
      // Defer: the RHS hasn't been processed yet.
      // Pop the target identifier's value (it was pushed
      // as a variable reference but it's actually the
      // assignment target). Record the target name.
      // The Semicolon will finalize after the RHS.
      Token::Eq if idx >= 1 => {
        let target_idx = idx - 1;
        if let Token::Ident = self.tree.nodes[target_idx].token
          && let Some(NodeValue::Symbol(name)) = self.node_value(target_idx)
        {
          self.value_stack.pop();
          self.ty_stack.pop();
          self.sir_values.pop();

          let span = self.tree.spans[target_idx];
          let name = self.resolve_instance_alias(name);

          self.pending_assign = Some((name, span));
        } else if self.tree.nodes[target_idx].token == Token::RBracket {
          // Array element assignment: arr[i] = value.
          // The ArrayIndex result is on the stack. Extract
          // array and index from the last ArrayIndex insn.
          if let Some(Insn::ArrayIndex { array, index, .. }) =
            self.sir.instructions.last()
          {
            let array_sir = *array;
            let index_sir = *index;

            // Root resolved when the index closed (handles
            // `self.f[i]` and parameter arrays, which the array
            // operand's SIR no longer names).
            if let Some(name) = self.last_index_root {
              // Pop the ArrayIndex result from stacks.
              self.value_stack.pop();
              self.ty_stack.pop();
              self.sir_values.pop();

              let span = self.tree.spans[target_idx];

              self.pending_array_assign =
                Some((array_sir, index_sir, name, span));
            }
          }
        } else if self.tree.nodes[target_idx].token == Token::Dot {
          // Struct field assignment: `p.field = value`. The
          // Dot handler emitted `Insn::TupleIndex` (struct
          // field read), pushing the field's value onto the
          // stacks. Recover the receiver SIR + field index
          // from the most recent TupleIndex insn, pop the
          // read result (we don't need the old value), and
          // defer the FieldStore emission to Semicolon
          // alongside the RHS.
          if let Some(Insn::TupleIndex {
            tuple,
            index,
            ty_id,
            ..
          }) = self.sir.instructions.last()
          {
            let recv_sir = *tuple;
            let field_idx = *index;
            let field_ty = *ty_id;

            // The mutability check needs the root variable. A nested
            // LHS (`a.b.c = …`) walks back to `a`; an indexed
            // receiver (`todos[i].field = …`) ends at a `]`, so fall
            // back to the index's array root.
            let recv_name =
              self.field_assign_root(target_idx).or(self.last_index_root);

            if let Some(name) = recv_name {
              self.value_stack.pop();
              self.ty_stack.pop();
              self.sir_values.pop();

              let span = self.tree.spans[target_idx];

              self.pending_field_assign =
                Some((recv_sir, field_idx, field_ty, name, span));
            }
          }
        }
      }

      // === COMPOUND ASSIGNMENTS ===
      Token::PlusEq => self.execute_compound_assignment(BinOp::Add, idx),
      Token::MinusEq => self.execute_compound_assignment(BinOp::Sub, idx),
      Token::StarEq => self.execute_compound_assignment(BinOp::Mul, idx),
      Token::SlashEq => self.execute_compound_assignment(BinOp::Div, idx),
      Token::PercentEq => self.execute_compound_assignment(BinOp::Rem, idx),
      Token::AmpEq => self.execute_compound_assignment(BinOp::BitAnd, idx),
      Token::PipeEq => self.execute_compound_assignment(BinOp::BitOr, idx),
      Token::CaretEq => self.execute_compound_assignment(BinOp::BitXor, idx),
      Token::LShiftEq => self.execute_compound_assignment(BinOp::Shl, idx),
      Token::RShiftEq => self.execute_compound_assignment(BinOp::Shr, idx),

      // Type keywords used as variable names in pattern
      // bindings (e.g., `Result::Pass(bytes)` where `bytes`
      // is tokenized as `BytesType`). Check for a local
      // whose name matches the keyword text and, if found,
      // treat it as a variable reference.
      _ => {
        if let Some(kw) = header.token.ty_keyword_str() {
          let sym = self.interner.intern(kw);
          let local_info = self
            .lookup_local(sym)
            .map(|l| (l.ty_id, l.sir_value, l.mutability));

          if let Some((ty_id, sir_value, _mutability)) = local_info
            && self.current_function.is_some()
            && sir_value.is_some()
          {
            let dst = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            let sv = self.sir.emit(Insn::Load {
              dst,
              src: LoadSource::Local(sym),
              ty_id,
            });

            let rid = self.values.store_runtime(0);

            self.value_stack.push(rid);
            self.ty_stack.push(ty_id);
            self.sir_values.push(sv);
          }
        }
      }
    }
  }

  /// Applies a deferred binary operator if its RHS is ready.
  fn apply_deferred_binop(&mut self) {
    // Finalize any deferred short-circuit whose RHS has
    // just landed on the stacks. Must run BEFORE the
    // regular binop drain — the short-circuit's RHS must
    // be captured into the φ sink before any enclosing
    // deferred binop tries to consume the stack top.
    self.apply_deferred_short_circuit();

    while !self.deferred_binops.is_empty()
      && !self.value_stack.is_empty()
      && !self.ty_stack.is_empty()
      && !self.sir_values.is_empty()
    {
      let (op, lhs, lhs_ty, lhs_sir, op_idx) =
        self.deferred_binops.pop().unwrap();

      // Matching pop for the `expected_ty_stack` push at
      // defer time. Runs before the RHS is consumed so
      // nothing downstream sees a stale frame.
      self.expected_ty_stack.pop();

      let rhs = self.value_stack.pop().unwrap();
      let rhs_ty = self.ty_stack.pop().unwrap();
      let rhs_sir = self.sir_values.pop().unwrap();

      self.value_stack.push(lhs);
      self.ty_stack.push(lhs_ty);
      self.sir_values.push(lhs_sir);

      self.value_stack.push(rhs);
      self.ty_stack.push(rhs_ty);
      self.sir_values.push(rhs_sir);

      self.execute_binop(op, op_idx);

      // After this binop resolves, an enclosing short-
      // circuit's RHS may now be on the stacks. Drain
      // again so nested `a && b && c()` chains finalize
      // in the right order.
      self.apply_deferred_short_circuit();
    }
  }

  /// Finalize any deferred short-circuit whose RHS has
  /// arrived on the stacks. Emits the φ-sink tail
  /// (`Store sink, rhs; Label end; Load dst <- sink`).
  ///
  /// Guards (must ALL hold for the top pending SC to fire):
  ///   - stacks hold ≥ `pre_rhs_depth + 1` entries (the
  ///     RHS produced one new top-of-stack value);
  ///   - `tuple_ctx.len() <= pre_tuple_ctx_len` (we're back
  ///     out of any tuple/group entered after the op);
  ///   - `direct_call_depth <= pre_direct_call_depth` (we're
  ///     out of any direct call entered after the op — this
  ///     is what prevents `a || f(y)` from capturing the
  ///     call's `y` arg as the RHS before the call emits).
  ///
  /// When the guard fails (RHS not yet complete) we stop
  /// draining: the inner SC on the LIFO stack is not ready,
  /// and nothing outer could be either.
  fn drain_pending_unop(&mut self) {
    if let Some((op, node_idx)) = self.pending_unop.take() {
      self.execute_unop(op, node_idx);
    }
  }

  /// Whether a deferred short-circuit's RHS expression is
  /// complete at the current node. The `&&`/`||` RHS ends at a
  /// delimiter, a block opener, or a `≤`-precedence logical op;
  /// a tighter operator or operand means it still extends.
  fn rhs_settled(&self) -> bool {
    // An opener never ends an RHS. Guard the empty-call case
    // `recv.m()` whose `(`'s next token is the matching `)` —
    // finalizing there would capture the receiver, not the
    // call's result.
    if matches!(
      self.tree.nodes.get(self.current_node_idx).map(|n| n.token),
      Some(Token::LParen) | Some(Token::LBracket)
    ) {
      return false;
    }

    matches!(
      self
        .tree
        .nodes
        .get(self.current_node_idx + 1)
        .map(|n| n.token),
      None
        | Some(Token::Semicolon)
        | Some(Token::RParen)
        | Some(Token::RBrace)
        | Some(Token::RBracket)
        | Some(Token::Comma)
        | Some(Token::LBrace)
        | Some(Token::AmpAmp)
        | Some(Token::PipePipe)
    )
  }

  fn apply_deferred_short_circuit(&mut self) {
    while let Some(pending) = self.deferred_short_circuits.last() {
      let depth_ok = self.sir_values.len() > pending.pre_rhs_depth
        && self.ty_stack.len() > pending.pre_rhs_depth
        && self.value_stack.len() > pending.pre_rhs_depth;
      let tuple_ok = self.tuple_ctx.len() <= pending.pre_tuple_ctx_len;
      let call_ok = self.direct_call_depth <= pending.pre_direct_call_depth;
      // A value on the stack isn't enough: a compound RHS like
      // `g() > 0` lands `g()` first. Wait until the RHS expr
      // ends so the whole thing becomes the sink's value.
      let settled = self.sc_force_finalize || self.rhs_settled();

      if !(depth_ok && tuple_ok && call_ok && settled) {
        break;
      }

      let pending = self.deferred_short_circuits.pop().unwrap();

      let rhs_sir = self.sir_values.pop().unwrap();
      let _rhs_val = self.value_stack.pop().unwrap();
      let _rhs_ty = self.ty_stack.pop().unwrap();

      // Store the RHS into the sink. Both arms of the
      // short-circuit now Store into the same slot; the
      // Load that follows picks whichever ran.
      self.sir.emit(Insn::Store {
        name: pending.sink,
        value: rhs_sir,
        ty_id: pending.bool_ty,
      });

      // Merge label reached from both the LHS short-
      // circuit path and the full RHS path.
      self.sir.emit(Insn::Label {
        id: pending.end_label,
      });

      // Load the merged result as the expression's value.
      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      let sv = self.sir.emit(Insn::Load {
        dst,
        src: LoadSource::Local(pending.sink),
        ty_id: pending.bool_ty,
      });

      let rid = self.values.store_runtime(0);

      self.value_stack.push(rid);
      self.ty_stack.push(pending.bool_ty);
      self.sir_values.push(sv);
    }
  }

  /// Execute a short-circuit logical operator (`&&`/`||`).
  ///
  /// Mirrors the ternary φ-sink: allocate a synthetic
  /// `__branch_result_N__` slot, store the LHS into it,
  /// and emit a `BranchIfNot` that skips RHS evaluation
  /// whenever the LHS already determines the result.
  ///
  /// - `&&`: skip RHS when LHS is false. `BranchIfNot lhs`.
  /// - `||`: skip RHS when LHS is true. We don't have
  ///   `BranchIf`, so synthesize `UnOp::Not` into a temp
  ///   and `BranchIfNot` on that (path of least resistance,
  ///   matches the ternary's "no new Insn kinds" policy).
  ///
  /// If the RHS is already on the stacks at this point —
  /// pure constant `true && false` etc. — no side effects
  /// are possible, so delegate to `execute_binop` which
  /// handles constant folding. Only non-trivial RHS (call,
  /// grouping, nested op) takes the control-flow path.
  fn execute_logical_binop(&mut self, op: BinOp, node_idx: usize) {
    debug_assert!(matches!(op, BinOp::And | BinOp::Or));

    // Both operands already on stacks → no RHS work
    // remaining, no side effects to guard. Delegate to
    // the eager binop which handles const folding; codegen
    // of `BinOp::And/Or` on two evaluated bools is fine.
    if self.value_stack.len() >= 2
      && self.ty_stack.len() >= 2
      && self.sir_values.len() >= 2
    {
      self.execute_binop(op, node_idx);
      return;
    }

    // RHS pending — emit the short-circuit skeleton.
    if self.value_stack.is_empty()
      || self.ty_stack.is_empty()
      || self.sir_values.is_empty()
    {
      // Nothing to anchor on — degrade to the eager path
      // which already has its own "not enough operands"
      // defer branch.
      self.execute_binop(op, node_idx);
      return;
    }

    let _lhs_val = self.value_stack.pop().unwrap();
    let _lhs_ty = self.ty_stack.pop().unwrap();
    let lhs_sir = self.sir_values.pop().unwrap();

    // Snapshot stack/context depths *after* the LHS pop —
    // this is the state the RHS expression starts from, and
    // what finalization compares against to know the RHS
    // has fully materialized.
    let pre_rhs_depth = self.sir_values.len();
    let pre_tuple_ctx_len = self.tuple_ctx.len();
    let pre_direct_call_depth = self.direct_call_depth;

    let bool_ty = self.ty_checker.bool_type();

    // Allocate the φ sink.
    let n = self.branch_result_counter;
    self.branch_result_counter += 1;

    let sink = self.interner.intern(&format!("__branch_result_{n}__"));

    // Store(sink, lhs): default result is LHS, so the
    // skipped-RHS path reads LHS back through the sink.
    self.sir.emit(Insn::Store {
      name: sink,
      value: lhs_sir,
      ty_id: bool_ty,
    });

    let end_label = self.sir.next_label();

    // Emit the branch condition.
    //
    // `&&`: skip RHS when LHS is false → `BranchIfNot lhs`.
    // `||`: skip RHS when LHS is true → synthesize `!lhs`
    //       and `BranchIfNot !lhs`.
    let cond_sir = match op {
      BinOp::And => lhs_sir,
      BinOp::Or => {
        let dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        self.sir.emit(Insn::UnOp {
          dst,
          op: UnOp::Not,
          rhs: lhs_sir,
          ty_id: bool_ty,
        })
      }
      _ => unreachable!("execute_logical_binop called with non-logical op"),
    };

    self.sir.emit(Insn::BranchIfNot {
      cond: cond_sir,
      target: end_label,
    });

    self.deferred_short_circuits.push(DeferredShortCircuit {
      sink,
      end_label,
      bool_ty,
      pre_rhs_depth,
      pre_tuple_ctx_len,
      pre_direct_call_depth,
    });

    // `node_idx` kept in the signature for symmetry with
    // `execute_binop` — used for future error reporting at
    // the op's span. Silence the unused warning.
    let _ = node_idx;
  }

  /// Executes a binary operator.
  fn execute_binop(&mut self, op: BinOp, node_idx: usize) {
    // Pop operands (postfix order: left then right)
    if self.value_stack.len() < 2
      || self.ty_stack.len() < 2
      || self.sir_values.len() < 2
    {
      // Not enough operands — the RHS is inside a grouping
      // that hasn't closed yet. Defer this operator: pop the
      // LHS now and re-apply when RParen closes the group.
      if let (Some(lhs_sir), Some(lhs_ty), Some(lhs)) = (
        self.sir_values.pop(),
        self.ty_stack.pop(),
        self.value_stack.pop(),
      ) {
        self
          .deferred_binops
          .push((op, lhs, lhs_ty, lhs_sir, node_idx));

        // Steer the RHS subexpression toward the LHS's
        // type so a bare literal RHS lands with matching
        // width. Balanced by a matching pop in
        // `apply_deferred_binop` when this deferred entry
        // is consumed.
        self.expected_ty_stack.push(Some(lhs_ty));
      }

      return;
    }

    let rhs = self.value_stack.pop().unwrap();
    let lhs = self.value_stack.pop().unwrap();

    let rhs_ty = self.ty_stack.pop().unwrap();
    let lhs_ty = self.ty_stack.pop().unwrap();

    // Pop SIR values for operands
    let rhs_sir = self.sir_values.pop().unwrap();
    let lhs_sir = self.sir_values.pop().unwrap();

    // Post-hoc symmetry for LHS-literal binops like
    // `42 + x`: the literal was emitted before the `+`
    // fired, so the defer-path push can't help it.
    // Rewrite the default-typed literal's `ConstInt` /
    // `ConstFloat` `ty_id` in place to match the concrete
    // operand so unification below succeeds and no silent
    // drop occurs. `narrow_literal` is a no-op unless the
    // source is a default numeric literal; calling both
    // directions covers whichever side is the literal.
    let (lhs_ty, rhs_ty) = {
      let mut lt = lhs_ty;
      let mut rt = rhs_ty;

      if self.narrow_literal(rhs_sir, rt, lt) {
        rt = lt;
      } else if self.narrow_literal(lhs_sir, lt, rt) {
        lt = rt;
      }

      (lt, rt)
    };

    // Get span from the spans array (1:1 with nodes)
    let span = self.tree.spans[node_idx];

    // Float-width promotion (the C-family "usual
    // arithmetic conversions" rule, restricted to the
    // lossless F32 → F64 direction). When the operands
    // disagree on width, widen the smaller side via an
    // `Insn::Cast` so the SIR carries the conversion
    // explicitly instead of relying on a unify-time fudge.
    // F64 → F32 narrowing stays unimplicit — `as f32` is
    // the user-visible spelling.
    let (lhs_ty, lhs_sir, rhs_ty, rhs_sir) =
      self.widen_mixed_float_binop(lhs_ty, lhs_sir, rhs_ty, rhs_sir);

    match self.ty_checker.unify_silent(lhs_ty, rhs_ty) {
      Some(ty_id) => {
        // Try constant folding — but only if both operands
        // are compile-time constants. Skip when either is a
        // runtime value (e.g., function call result) to
        // avoid incorrect folding across executor passes.
        // `with_string=false` because `ConstFold` only
        // folds arithmetic / comparison binops, not string
        // ops. The template-interp baker passes `true`
        // since its gate just stringifies the value.
        let lhs_is_const = self.values.is_scalar_const(lhs, false);
        let rhs_is_const = self.values.is_scalar_const(rhs, false);

        let mut constprop = ConstFold::new(&self.values, self.interner);
        let resolved_ty = self.ty_checker.resolve_ty(ty_id);

        if lhs_is_const
          && rhs_is_const
          && let Some(folded) =
            constprop.fold_binop(op, lhs, rhs, span, resolved_ty)
        {
          match folded {
            FoldResult::Int(value) => {
              self.nop_folded_operands(lhs_sir, rhs_sir);

              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let sir_value =
                self.sir.emit(Insn::ConstInt { dst, value, ty_id });
              let value_id = self.values.store_int(value);

              self.value_stack.push(value_id);
              self.ty_stack.push(ty_id);
              self.sir_values.push(sir_value);
              self.annotations.push(Annotation { node_idx, ty_id });

              return;
            }
            FoldResult::Float(value) => {
              self.nop_folded_operands(lhs_sir, rhs_sir);

              let value = self.float_literal_value(value, ty_id);
              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let sir_value =
                self.sir.emit(Insn::ConstFloat { dst, value, ty_id });
              let value_id = self.values.store_float(value);

              self.value_stack.push(value_id);
              self.ty_stack.push(ty_id);
              self.sir_values.push(sir_value);
              self.annotations.push(Annotation { node_idx, ty_id });

              return;
            }
            FoldResult::Bool(value) => {
              self.nop_folded_operands(lhs_sir, rhs_sir);

              let ty_id = self.ty_checker.bool_type();

              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let sir_value =
                self.sir.emit(Insn::ConstBool { dst, value, ty_id });
              let value_id = self.values.store_bool(value);

              self.value_stack.push(value_id);
              self.ty_stack.push(ty_id);
              self.sir_values.push(sir_value);
              self.annotations.push(Annotation { node_idx, ty_id });

              return;
            }
            FoldResult::Str(symbol) => {
              self.nop_folded_operands(lhs_sir, rhs_sir);

              let str_ty = self.ty_checker.str_type();

              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let sir_value = self.sir.emit(Insn::ConstString {
                dst,
                symbol,
                ty_id: str_ty,
              });
              let value_id = self.values.store_string(symbol);

              self.value_stack.push(value_id);
              self.ty_stack.push(str_ty);
              self.sir_values.push(sir_value);
              self.annotations.push(Annotation {
                node_idx,
                ty_id: str_ty,
              });

              return;
            }
            FoldResult::Forward(operand) => {
              let (fwd_val, fwd_sir) = match operand {
                Operand::Lhs => (lhs, lhs_sir),
                Operand::Rhs => (rhs, rhs_sir),
              };

              self.value_stack.push(fwd_val);
              self.ty_stack.push(ty_id);
              self.sir_values.push(fwd_sir);
              self.annotations.push(Annotation { node_idx, ty_id });

              return;
            }
            FoldResult::Strength(new_op, const_rhs) => {
              // emit the constant rhs (shift amount or mask).
              let rhs_dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let rhs_sir_val = self.sir.emit(Insn::ConstInt {
                dst: rhs_dst,
                value: const_rhs,
                ty_id,
              });

              // emit the cheaper op with lhs forwarded.
              let dst = ValueId(self.sir.next_value_id);

              self.sir.next_value_id += 1;

              let sir_value = self.sir.emit(Insn::BinOp {
                dst,
                op: new_op,
                lhs: lhs_sir,
                rhs: rhs_sir_val,
                ty_id,
              });

              let runtime_id = self.values.store_runtime(0);

              self.value_stack.push(runtime_id);
              self.ty_stack.push(ty_id);
              self.sir_values.push(sir_value);
              self.annotations.push(Annotation { node_idx, ty_id });

              return;
            }
            FoldResult::Error(error) => {
              report_error(error.tagged(self.current_file_id));

              // [note] — push error values to maintain stack consistency.
              let error_id = self.values.store_runtime(u32::MAX);

              self.value_stack.push(error_id);
              self.ty_stack.push(self.ty_checker.error_type());
              self.sir_values.push(ValueId(u32::MAX));

              return;
            }
          }
        }

        // Abstract operator dispatch: if operands have an
        // `Eq` impl, call Type::eq instead of emitting a
        // primitive BinOp. Covers structs AND primitives —
        // `apply Eq for str` in stdlib routes `==` on str
        // through the same trait path as user types, so
        // the SIR carries no string-specific opcode.
        if matches!(op, BinOp::Eq | BinOp::Neq) {
          let resolved = self.ty_checker.kind_of(ty_id);

          let type_name = match resolved {
            Ty::Struct(sid) => {
              self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
            }
            _ => Self::primitive_ty_name_str(&resolved)
              .map(|s| self.interner.intern(s)),
          };

          if let Some(tname) = type_name {
            let eq_sym = self.interner.intern("Eq");

            if self.abstract_impls.contains_key(&(eq_sym, tname)) {
              let ts = self.interner.get(tname).to_owned();
              let mangled = format!("{ts}::eq");
              let eq_fn = self.interner.intern(&mangled);

              if self.has_fun(eq_fn) {
                let call_dst = ValueId(self.sir.next_value_id);
                self.sir.next_value_id += 1;

                let bool_ty = self.ty_checker.bool_type();
                let mut call_sir = self.sir.emit(Insn::Call {
                  dst: call_dst,
                  name: eq_fn,
                  callee_pack: self.callee_pack_of(eq_fn),
                  args: vec![lhs_sir, rhs_sir],
                  ty_id: bool_ty,
                });

                // Neq: negate the result.
                if op == BinOp::Neq {
                  let neg_dst = ValueId(self.sir.next_value_id);
                  self.sir.next_value_id += 1;

                  call_sir = self.sir.emit(Insn::UnOp {
                    dst: neg_dst,
                    op: UnOp::Not,
                    rhs: call_sir,
                    ty_id: bool_ty,
                  });
                }

                let runtime_id = self.values.store_runtime(0);

                self.value_stack.push(runtime_id);
                self.ty_stack.push(bool_ty);
                self.sir_values.push(call_sir);
                self.annotations.push(Annotation {
                  node_idx,
                  ty_id: bool_ty,
                });

                return;
              }
            }
          }
        }

        // Abstract operator dispatch — ordered comparisons.
        // `apply Ord for Type { fun cmp(self, other) -> int }`
        // wires `<` / `<=` / `>` / `>=` through `Type::cmp`
        // followed by a bool against `0`. Same shape as the
        // `Eq` branch above; emitted as `Call Type::cmp`
        // then a primitive `BinOp` on the int result so
        // codegen stays unchanged.
        if matches!(op, BinOp::Lt | BinOp::Lte | BinOp::Gt | BinOp::Gte) {
          let resolved = self.ty_checker.kind_of(ty_id);

          let type_name = match resolved {
            Ty::Struct(sid) => {
              self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
            }
            _ => Self::primitive_ty_name_str(&resolved)
              .map(|s| self.interner.intern(s)),
          };

          if let Some(tname) = type_name {
            let ord_sym = self.interner.intern("Ord");

            if self.abstract_impls.contains_key(&(ord_sym, tname)) {
              let ts = self.interner.get(tname).to_owned();
              let mangled = format!("{ts}::cmp");
              let cmp_fn = self.interner.intern(&mangled);

              if self.has_fun(cmp_fn) {
                let int_ty = self.ty_checker.int_type();
                let bool_ty = self.ty_checker.bool_type();

                let call_dst = ValueId(self.sir.next_value_id);
                self.sir.next_value_id += 1;

                let cmp_sir = self.sir.emit(Insn::Call {
                  dst: call_dst,
                  name: cmp_fn,
                  callee_pack: self.callee_pack_of(cmp_fn),
                  args: vec![lhs_sir, rhs_sir],
                  ty_id: int_ty,
                });

                let zero_dst = ValueId(self.sir.next_value_id);
                self.sir.next_value_id += 1;

                let zero_sir = self.sir.emit(Insn::ConstInt {
                  dst: zero_dst,
                  value: 0,
                  ty_id: int_ty,
                });

                let bool_dst = ValueId(self.sir.next_value_id);
                self.sir.next_value_id += 1;

                let bool_sir = self.sir.emit(Insn::BinOp {
                  dst: bool_dst,
                  op,
                  lhs: cmp_sir,
                  rhs: zero_sir,
                  ty_id: int_ty,
                });

                let runtime_id = self.values.store_runtime(0);

                self.value_stack.push(runtime_id);
                self.ty_stack.push(bool_ty);
                self.sir_values.push(bool_sir);
                self.annotations.push(Annotation {
                  node_idx,
                  ty_id: bool_ty,
                });

                return;
              }
            }
          }
        }

        // Comparison ops produce bool for the type
        // stack; the SIR keeps the operand type so
        // codegen can distinguish int vs float.
        let stack_ty = match op {
          BinOp::Eq
          | BinOp::Neq
          | BinOp::Lt
          | BinOp::Lte
          | BinOp::Gt
          | BinOp::Gte => self.ty_checker.bool_type(),
          _ => ty_id,
        };

        let dst = ValueId(self.sir.next_value_id);

        self.sir.next_value_id += 1;

        let sir_value = self.sir.emit(Insn::BinOp {
          dst,
          op,
          lhs: lhs_sir,
          rhs: rhs_sir,
          ty_id,
        });

        let runtime_id = self.values.store_runtime(0);

        self.value_stack.push(runtime_id);
        self.ty_stack.push(stack_ty);
        self.sir_values.push(sir_value);
        self.annotations.push(Annotation {
          node_idx,
          ty_id: stack_ty,
        });
      }
      None => {
        // Point the carets at the two operands — `1` and
        // `true` in `1 + true` — not at the operator. Primary
        // on the right operand, secondary on the left. Bail
        // without emitting a `BinOp` and push sentinels so
        // the stacks stay balanced.
        let rhs_name = self.ty_display_name(rhs_ty);
        let lhs_name = self.ty_display_name(lhs_ty);

        self.report_value_mismatch(
          MismatchValue {
            value: rhs_sir,
            ty_name: &rhs_name,
          },
          MismatchValue {
            value: lhs_sir,
            ty_name: &lhs_name,
          },
          span,
        );

        let error_id = self.values.store_runtime(u32::MAX);

        self.value_stack.push(error_id);
        self.ty_stack.push(self.ty_checker.error_type()); // Error type
      }
    }
  }

  /// Executes string concatenation (`++`).
  ///
  /// If both operands are compile-time strings, folds into
  /// a single interned ConstString. Otherwise emits a
  /// runtime BinOp::Concat.
  fn execute_concat(&mut self, node_idx: usize) {
    if self.value_stack.len() < 2
      || self.ty_stack.len() < 2
      || self.sir_values.len() < 2
    {
      return;
    }

    let rhs = self.value_stack.pop().unwrap();
    let lhs = self.value_stack.pop().unwrap();

    let rhs_ty = self.ty_stack.pop().unwrap();
    let lhs_ty = self.ty_stack.pop().unwrap();

    let rhs_sir = self.sir_values.pop().unwrap();
    let lhs_sir = self.sir_values.pop().unwrap();

    let span = self.tree.spans[node_idx];
    let str_ty = self.ty_checker.str_type();

    // Type check: both must be str. Blame the non-str
    // operand (primary) and point the other as secondary —
    // `42` and `"hi"` in `42 ++ "hi"`, not the `++`.
    let lhs_ok = self.ty_checker.unify_silent(lhs_ty, str_ty).is_some();
    let rhs_ok = self.ty_checker.unify_silent(rhs_ty, str_ty).is_some();

    if !lhs_ok || !rhs_ok {
      let ((primary_sir, primary_ty), (secondary_sir, secondary_ty)) =
        if !lhs_ok {
          ((lhs_sir, lhs_ty), (rhs_sir, rhs_ty))
        } else {
          ((rhs_sir, rhs_ty), (lhs_sir, lhs_ty))
        };

      let primary_name = self.ty_display_name(primary_ty);
      let secondary_name = self.ty_display_name(secondary_ty);

      self.report_value_mismatch(
        MismatchValue {
          value: primary_sir,
          ty_name: &primary_name,
        },
        MismatchValue {
          value: secondary_sir,
          ty_name: &secondary_name,
        },
        span,
      );

      let error_id = self.values.store_runtime(u32::MAX);

      self.value_stack.push(error_id);
      self.ty_stack.push(self.ty_checker.error_type());

      return;
    }

    // Compile-time fold. Resolve string symbols from
    // value storage (direct literals) or by tracing the
    // SIR Load back to the local's original string value.
    let resolve_sym = |vid: ValueId,
                       sir_vid: ValueId,
                       values: &ValueStorage,
                       locals: &[Local],
                       sir: &Sir|
     -> Option<Symbol> {
      // Direct string value (literal operand).
      let vi = vid.0 as usize;

      if vi < values.kinds.len() && matches!(values.kinds[vi], Value::String) {
        let si = values.indices[vi] as usize;

        return Some(values.strings[si]);
      }

      // Runtime value — find the Load instruction in
      // SIR, get the local name, then resolve. Skip
      // mutable locals: their compile-time value is
      // stale after any reassignment (loop bodies).
      if let Some(index) = sir.definition(sir_vid)
        && let Insn::Load {
          src: LoadSource::Local(sym),
          ..
        } = &sir.instructions[index]
        && let Some(local) = locals.iter().rev().find(|l| l.name == *sym)
      {
        if local.mutability == Mutability::Yes {
          return None;
        }

        let lvi = local.value_id.0 as usize;

        if lvi < values.kinds.len()
          && matches!(values.kinds[lvi], Value::String)
        {
          let si = values.indices[lvi] as usize;

          return Some(values.strings[si]);
        }
      }

      None
    };

    let lhs_sym =
      resolve_sym(lhs, lhs_sir, &self.values, &self.locals, &self.sir);
    let rhs_sym =
      resolve_sym(rhs, rhs_sir, &self.values, &self.locals, &self.sir);

    if let (Some(ls), Some(rs)) = (lhs_sym, rhs_sym) {
      let lstr = self.interner.get(ls);
      let rstr = self.interner.get(rs);
      let result = format!("{lstr}{rstr}");
      let sym = self.interner.intern(&result);

      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      let sir_value = self.sir.emit(Insn::ConstString {
        dst,
        symbol: sym,
        ty_id: str_ty,
      });
      let value_id = self.values.store_string(sym);

      self.value_stack.push(value_id);
      self.ty_stack.push(str_ty);
      self.sir_values.push(sir_value);

      self.annotations.push(Annotation {
        node_idx,
        ty_id: str_ty,
      });

      return;
    }

    // Runtime concat — emit BinOp::Concat.
    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let sir_value = self.sir.emit(Insn::BinOp {
      dst,
      op: BinOp::Concat,
      lhs: lhs_sir,
      rhs: rhs_sir,
      ty_id: str_ty,
    });

    let runtime_id = self.values.store_runtime(0);

    self.value_stack.push(runtime_id);
    self.ty_stack.push(str_ty);
    self.sir_values.push(sir_value);
    self.annotations.push(Annotation {
      node_idx,
      ty_id: str_ty,
    });
  }

  /// Executes a unary operator.
  fn execute_unop(&mut self, op: UnOp, node_idx: usize) {
    if self.value_stack.is_empty()
      || self.ty_stack.is_empty()
      || self.sir_values.is_empty()
    {
      return;
    }

    let rhs_id = self.value_stack.pop().unwrap();
    let rhs_ty = self.ty_stack.pop().unwrap();
    let operand_sir = self.sir_values.pop().unwrap();

    // Get span from the spans array (1:1 with nodes)
    let span = self.tree.spans[node_idx];

    // Type check via the ty_checker's per-op rules so
    // `Neg` rejects bools, `BitNot` rejects floats, and
    // `Not` keeps its bool unification — single source of
    // truth instead of an executor-side ladder that
    // diverged.
    let ty_id = match self.ty_checker.infer_unop(op, rhs_ty, span) {
      Some(t) => t,
      None => {
        self.value_stack.push(self.values.store_runtime(u32::MAX));
        self.ty_stack.push(self.ty_checker.error_type());

        return;
      }
    };

    // Try constant folding using the ConstFold module
    let constprop = ConstFold::new(&self.values, self.interner);
    let resolved_ty = self.ty_checker.resolve_ty(ty_id);

    if let Some(folded) = constprop.fold_unop(op, rhs_id, span, resolved_ty) {
      // The fold judges the negated value, which replaces the
      // operand: `-128` is an `s8` though `128` is not.
      if op == UnOp::Neg {
        self.doubtful_int_consts.retain(|vid| *vid != operand_sir);
      }

      match folded {
        FoldResult::Int(value) => {
          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value = self.sir.emit(Insn::ConstInt { dst, value, ty_id });
          let value_id = self.values.store_int(value);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);
          self.annotations.push(Annotation { node_idx, ty_id });

          return;
        }
        FoldResult::Float(value) => {
          let value = self.float_literal_value(value, ty_id);
          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value = self.sir.emit(Insn::ConstFloat { dst, value, ty_id });
          let value_id = self.values.store_float(value);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);
          self.annotations.push(Annotation { node_idx, ty_id });

          return;
        }
        FoldResult::Bool(value) => {
          let dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_value = self.sir.emit(Insn::ConstBool { dst, value, ty_id });
          let value_id = self.values.store_bool(value);

          self.value_stack.push(value_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(sir_value);
          self.annotations.push(Annotation { node_idx, ty_id });

          return;
        }
        // note: Forward/Strength/Str are unreachable for unary ops,
        // but handle for exhaustiveness.
        FoldResult::Str(_)
        | FoldResult::Forward(_)
        | FoldResult::Strength(..) => {
          self.value_stack.push(rhs_id);
          self.ty_stack.push(ty_id);
          self.sir_values.push(operand_sir);
          self.annotations.push(Annotation { node_idx, ty_id });

          return;
        }
        FoldResult::Error(error) => {
          report_error(error.tagged(self.current_file_id));

          // [note] — push error values to maintain stack consistency.
          let error_id = self.values.store_runtime(u32::MAX);

          self.value_stack.push(error_id);
          self.ty_stack.push(self.ty_checker.error_type());
          self.sir_values.push(ValueId(u32::MAX));

          return;
        }
      }
    }

    // Runtime operation
    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let sir_value = self.sir.emit(Insn::UnOp {
      dst,
      op,
      rhs: operand_sir,
      ty_id,
    });

    let runtime_id = self.values.store_runtime(0);

    self.value_stack.push(runtime_id);
    self.ty_stack.push(ty_id);
    self.sir_values.push(sir_value);
    self.annotations.push(Annotation { node_idx, ty_id });
  }

  /// Executes type annotation.
  fn execute_ty_annotation(&mut self, idx: usize) {
    if self.value_stack.len() >= 2 && self.ty_stack.len() >= 2 {
      // Pop type value
      let ty_value = self.value_stack.pop().unwrap();
      let _ty_ty = self.ty_stack.pop().unwrap(); // Should be Type type
      let span = self.tree.spans[idx];

      if let Some(unified) = self
        .ty_value(ty_value)
        .and_then(|ty| self.ty_stack.last().map(|&var_ty| (ty, var_ty)))
        .and_then(|(ty, var_ty)| self.ty_checker.unify(var_ty, ty, span))
      {
        self.ty_stack.pop();
        self.ty_stack.push(unified);
      }
    }
  }

  /// Executes a `load` statement, classifying it as
  /// Qualified / Glob / Selective. Idents before a `Star`
  /// or `LParen` are path segments; Idents inside `(…)`
  /// are selective imports. `path` always carries the
  /// dotted module path, never the imported names.
  fn execute_load(&mut self, start_idx: usize, end_idx: usize) {
    let pubness = if self.is_pub(start_idx) {
      Pubness::Yes
    } else {
      Pubness::No
    };
    let mut path: Vec<Symbol> = Vec::new();
    let mut selective: Vec<Symbol> = Vec::new();
    let mut kind: Option<ImportKind> = None;
    let mut in_selective = false;

    for child_idx in (start_idx + 1)..end_idx {
      let Some(node) = self.tree.nodes.get(child_idx) else {
        continue;
      };

      match node.token {
        Token::Star if !in_selective => {
          kind = Some(ImportKind::Glob);
          break;
        }
        Token::LParen => {
          in_selective = true;
        }
        Token::RParen if in_selective => {
          kind = Some(ImportKind::Selective(std::mem::take(&mut selective)));
          break;
        }
        Token::Ident => {
          if let Some(NodeValue::Symbol(sym)) = self.node_value(child_idx) {
            if in_selective {
              selective.push(sym);
            } else {
              path.push(sym);
            }
          }
        }
        // Primitive type keywords (`bool`/`char`/`int`/`str`,
        // …) share names with core packs that extend them
        // (`load core::bool::*;` etc.). The tokenizer emits
        // them as `Token::BoolType`/`StrType`/…, not `Ident`,
        // so we re-intern the keyword string into a Symbol.
        // Without this, the segment is silently dropped and
        // the load path collapses to its prefix — breaking
        // re-export resolution at the consumer's seed build.
        other if other.ty_keyword_str().is_some() => {
          let kw = other.ty_keyword_str().unwrap();
          let sym = self.interner.intern(kw);
          if in_selective {
            selective.push(sym);
          } else {
            path.push(sym);
          }
        }
        _ => {}
      }
    }

    let kind = kind.unwrap_or(ImportKind::Qualified);

    // Register the loaded leaf as a pack name so the
    // `pack::function` resolution path (`io::showln(...)`)
    // recognizes `io` as a namespace, not an undefined
    // variable. The leaf is the last segment of the import
    // path — that's the pack file the import targets
    // (`load core::io` → pack `io`, `load core::math` →
    // pack `math`). Without this, the analyzer at
    // line 3465 reports `UndefinedVariable` for any
    // qualified call.
    if let Some(leaf) = path.last() {
      self.pack_names.insert(*leaf);
    }

    self.sir.emit(Insn::ModuleLoad {
      path,
      kind,
      pubness,
    });
  }

  /// Executes a `pack` statement.
  ///
  /// Extracts the pack name from children and emits
  /// `Insn::PackDecl`.
  fn execute_pack(&mut self, start_idx: usize, end_idx: usize) {
    // First name token after `pack` — either a regular
    // `Ident` (most packs) or a primitive type keyword
    // (`pack char;` / `pack int;` / `pack bool;` /
    // `pack str;` etc., where the core pack shares its name
    // with the primitive it extends). Without the latter,
    // `name` stays `None` for those preload packs,
    // `top_pack` never gets set, and any `pub fun` emitted
    // inside `apply <primitive> { ... }` lands with
    // `owning_pack = None` — DCE then can't tell preload-
    // pack pub funs from user-code pub funs and keeps every
    // one as a root.
    let name_idx = ((start_idx + 1)..end_idx).find(|&i| {
      let tok = self.tree.nodes[i].token;

      tok == Token::Ident || Self::is_primitive_type_token(tok)
    });

    let name = name_idx.and_then(|i| {
      let tok = self.tree.nodes[i].token;

      if tok == Token::Ident {
        match self.node_value(i) {
          Some(NodeValue::Symbol(s)) => Some(s),
          _ => None,
        }
      } else {
        // Primitive keyword: synthesize its symbol from the
        // canonical type-keyword string so the symbol
        // matches `execute_apply`'s own primitive-receiver
        // interning ("char" → `self.interner.intern("char")`).
        tok.ty_keyword_str().map(|s| self.interner.intern(s))
      }
    });

    // Locate the pack's own `{` and its matching `}` by
    // bracket-depth counting. `end_idx` from the parser's
    // child-span is UNRELIABLE here — when sibling items
    // (`fun main` after `pack inner { ... }`) are listed
    // under the Pack node, `end_idx` inflates past the
    // pack's own `}`. Same child-span-inflation class as
    // CL13's match / for fixes: always bound iteration by
    // the construct's own terminator.
    let lbrace_idx = name_idx.map(|i| i + 1).unwrap_or(start_idx + 2);
    let lbrace_idx = (lbrace_idx..end_idx)
      .find(|&i| self.tree.nodes[i].token == Token::LBrace);

    let rbrace_idx = lbrace_idx.and_then(|lb| {
      let mut depth = 1_i32;
      let mut j = lb + 1;

      while j < self.tree.nodes.len() && depth > 0 {
        match self.tree.nodes[j].token {
          Token::LBrace => depth += 1,
          Token::RBrace => {
            depth -= 1;

            if depth == 0 {
              return Some(j);
            }
          }
          _ => {}
        }

        j += 1;
      }

      None
    });

    // Real end for this pack's body is rbrace_idx + 1 (so
    // the `}` itself is processed by the body loop for
    // scope pop symmetry).
    let pack_end = rbrace_idx.map(|i| i + 1).unwrap_or(end_idx);

    if let Some(name) = name {
      let pubness = if self.is_pub(start_idx) {
        Pubness::Yes
      } else {
        Pubness::No
      };

      // Reject `pack math::(...); pack math::(...);` —
      // re-declaring the same pack name silently shadowed
      // the first decl before.
      if !self.register_pack(name, pubness) {
        let span = self.tree.spans[name_idx.unwrap_or(start_idx)];

        self.report(ErrorKind::DuplicateDefinition, span);
      }
    }

    // Enter pack context: nested `fun`s will be mangled
    // through `execute_fun` as `outer::inner::name`.
    if let Some(sym) = name {
      self.pack_context.push((sym, pack_end));
    }

    // Advance past the pack's name + `{` to the first body
    // child.
    let mut idx = match lbrace_idx {
      Some(lb) => lb + 1,
      None => pack_end,
    };

    while idx < pack_end {
      if idx < self.skip_until {
        idx += 1;
        continue;
      }

      let node = self.tree.nodes[idx];

      self.execute_node(&node, idx);
      idx += 1;
    }

    if name.is_some() {
      self.pack_context.pop();
    }

    // Prevent the outer main loop from re-walking the
    // pack's own Ident / LBrace / body / RBrace; anything
    // AFTER the pack's own `}` (e.g. `fun main` that the
    // parser folded under our child-span) must fall back
    // to the outer loop.
    self.skip_until = pack_end;
  }

  /// Resolves an N-dimensional array type starting at `start`.
  /// Parses `[N1][N2]...[Nk]T` and returns `(TyId, next_idx)`.
  /// The first `[` is at `start`.
  fn resolve_array_type(
    &mut self,
    start: usize,
    end: usize,
  ) -> Option<(TyId, usize)> {
    let mut j = start;
    let mut dims: Vec<Option<u32>> = Vec::new();

    // Collect all [N] dimensions.
    while j < end && self.tree.nodes[j].token == Token::LBracket {
      let mut k = j + 1;
      let mut dim_size: Option<u32> = None;

      if k < end && self.tree.nodes[k].token == Token::Int {
        if let Some(NodeValue::Literal(lit_idx)) = self.node_value(k) {
          dim_size = Some(self.int_literal_as_u32(lit_idx, k));
        }
        k += 1;
      }

      if k < end && self.tree.nodes[k].token == Token::RBracket {
        k += 1;
      }

      dims.push(dim_size);
      j = k;
    }

    // Resolve the base element type. Accept built-in type
    // tokens (`int`, `bool`, …), `Token::Ident` so user-
    // defined types resolve correctly (`[]Todo`,
    // `[3]Point`), and `Token::Dollar` for generic-alias
    // bodies like `type Grid<$T> = []$T;`. Without these,
    // `mut xs: []Todo` and `Grid<int>` fell through with
    // no element type and the unify at the decl site
    // reported a confusing `Type mismatch`.
    let step = if j < end {
      let tok = self.tree.nodes[j].token;

      if tok == Token::Dollar && j + 1 < end {
        2
      } else if tok.is_ty() || tok == Token::Ident || tok == Token::SelfUpper {
        1
      } else {
        return None;
      }
    } else {
      return None;
    };

    let base_ty = self.resolve_type_token(j);
    j += step;

    // Checked before the loop below builds one type per level.
    if dims.len() > MAX_TYPE_NESTING as usize {
      self.report_type_nesting(start);

      return Some((self.ty_checker.error_type(), j));
    }

    // Build from inside out:
    // [2][3]int → [3]int → [2][3]int.
    let mut ty = base_ty;

    for dim in dims.iter().rev() {
      let aid = self.ty_checker.ty_table.intern_array(ty, *dim);
      ty = self.ty_checker.intern_ty(Ty::Array(aid));
    }

    // The element may be deep itself: a tuple of arrays of tuples.
    Some((self.bounded_ty(ty, start), j))
  }

  /// Resolves a type token at `idx` to a [`TyId`].
  /// If `idx` points at a concurrency-builtin base type
  /// (`Ty::Task` / `Ty::ChannelTx` / `Ty::ChannelRx`
  /// with a fresh inference variable as its argument)
  /// and the next token is `<`, consume `< ArgTy >` and
  /// unify the fresh var with `ArgTy`. Leaves `idx` at
  /// the closing `>` so the caller's own `idx += 1`
  /// moves past it.
  /// Compute the per-call constants prepended to a
  /// collection constructor's args list. Returns the
  /// `(key_kind, key_sz, val_sz)` triple for HashMap and
  /// HashSet calls (HashSet uses `val_sz = 0`), and the
  /// `(elem_kind, elem_sz, 0)` triple for Vec.
  ///
  /// `args` is the binding's parsed generic args (e.g.
  /// `[Ty::Str, Ty::Int]` for `HashMap<str, int>`). When
  /// `None`, the helper returns the legacy MVP defaults
  /// — `(0, 8, 8)` — so older programs without an
  /// explicit `HashMap<int, int>` annotation keep the
  /// behaviour they had pre-Phase-C.
  fn collection_new_type_args(
    &mut self,
    call_name: &str,
    args: Option<&[TyId]>,
  ) -> Vec<u64> {
    // `(KeyKind, key_sz)`. Tuple keys spill a pointer to
    // the tuple's stack-allocated payload to the scratch
    // slot; the runtime's `KeyKind::Tuple` arm
    // dereferences it and reads `key_sz` payload bytes.
    // `key_sz = elem_count * 8` because every tuple slot
    // is a register-width word in zo's runtime layout.
    let key_kind_sz_for = |this: &mut Self, ty: TyId| -> (u64, u64) {
      match this.ty_checker.kind_of(ty) {
        Ty::Str => (1, 8),
        Ty::Tuple(tid) => {
          let n = this
            .ty_checker
            .ty_table
            .tuple(tid)
            .map(|t| this.ty_checker.ty_table.tuple_elems(t).len())
            .unwrap_or(0) as u64;

          (2, n * 8)
        }
        _ => (0, 8),
      }
    };

    match call_name {
      "HashMap::new" => match args {
        Some([k, _v]) => {
          let (kk, sz) = key_kind_sz_for(self, *k);
          vec![kk, sz, 8]
        }
        _ => vec![0, 8, 8],
      },
      "HashSet::new" => match args {
        Some([k]) => {
          let (kk, sz) = key_kind_sz_for(self, *k);
          vec![kk, sz, 0]
        }
        _ => vec![0, 8, 0],
      },
      "Vec::new" => match args {
        Some([t]) => {
          let words = zo_ty::struct_leaf_words(
            *t,
            self.ty_checker.tys(),
            &self.ty_checker.ty_table,
          );

          vec![0, words as u64 * 8, 0]
        }
        _ => vec![0, 8, 0],
      },
      _ => Vec::new(),
    }
  }

  /// Map a key/value type to a `MapFmt` discriminant.
  /// The discriminants are the runtime/codegen ABI for
  /// `_zo_map_show`; keep these in sync with the
  /// `MapFmt` enum in `zo-runtime/src/map.rs`:
  ///
  /// `0=Int, 1=Bool, 2=Char, 3=Str, 4=Float`.
  ///
  /// Anything outside the supported scalars (struct,
  /// enum, tuple, array, …) falls back to `Int` so the
  /// pretty-printer prints the slot's raw byte payload
  /// as an integer rather than panicking. Richer
  /// formats can be added on demand.
  fn map_fmt_for_ty(&mut self, ty: TyId) -> u32 {
    match self.ty_checker.kind_of(ty) {
      Ty::Int { .. } => 0,
      Ty::Bool => 1,
      Ty::Char => 2,
      Ty::Str => 3,
      Ty::Float(_) => 4,
      _ => 0,
    }
  }

  fn bind_concurrency_generic(
    &mut self,
    idx: &mut usize,
    end: usize,
    ty: TyId,
  ) {
    let inner_var = match self.ty_checker.kind(ty) {
      Some(Ty::Task(v)) | Some(Ty::ChannelTx(v)) | Some(Ty::ChannelRx(v)) => *v,
      _ => return,
    };

    let lt_idx = *idx + 1;

    if lt_idx >= end || self.tree.nodes[lt_idx].token != Token::Lt {
      return;
    }

    let arg_idx = lt_idx + 1;

    if arg_idx >= end {
      return;
    }

    let arg_ty = self.resolve_type_token(arg_idx);
    let span = self.tree.spans[*idx];

    self.ty_checker.unify(inner_var, arg_ty, span);

    let gt_idx = arg_idx + 1;

    if gt_idx < end && self.tree.nodes[gt_idx].token == Token::Gt {
      *idx = gt_idx;
    } else {
      *idx = arg_idx;
    }
  }

  /// The type `ty` written or built at node `idx`, or the error
  /// type, with a report, when it nests past the limit. A type
  /// built on an error type starts counting again, so a literal
  /// nested without bound never builds a type that deep.
  fn bounded_ty(&mut self, ty: TyId, idx: usize) -> TyId {
    if !self.ty_checker.is_nested_too_deep(ty) {
      return ty;
    }

    self.report_type_nesting(idx);
    self.ty_checker.error_type()
  }

  /// Report the type at node `idx` as nested too deep. The
  /// prescan reads every declaration once before the main pass
  /// reads it again: only the main pass reports.
  fn report_type_nesting(&mut self, idx: usize) {
    if !self.prescan_only {
      self.report(ErrorKind::TypeNestingTooDeep, self.tree.spans[idx]);
    }
  }

  /// The struct or enum the identifier at `idx` names, as the
  /// type of an enum payload.
  ///
  /// The back end copies a payload by its type: one left as an
  /// inference variable is one word to it, and a struct payload
  /// then stays in the frame that built it.
  ///
  /// `None` for the name of a type parameter (`$T`), which every
  /// construction binds anew, and for a name that is no struct or
  /// enum yet.
  fn enum_payload_named_ty(&mut self, idx: usize) -> Option<TyId> {
    if idx > 0 && self.tree.nodes[idx - 1].token == Token::Dollar {
      return None;
    }

    let Some(NodeValue::Symbol(name)) = self.node_value(idx) else {
      return None;
    };

    let ty = self.ty_checker.resolve_ty_name(name)?;

    matches!(self.ty_checker.kind_of(ty), Ty::Struct(_) | Ty::Enum(_))
      .then_some(ty)
  }

  /// Whether a value of type `ty` holds, inside its own words, a
  /// value of the struct or enum named `target`.
  ///
  /// A struct, a tuple, a fixed array and an enum hold their
  /// parts by value. A `[]T` keeps its elements on the heap, so
  /// the search stops there: a struct may hold a list of itself.
  fn ty_holds_by_value(&mut self, ty: TyId, target: Symbol) -> bool {
    let mut pending = vec![ty];
    let mut seen: Vec<Ty> = Vec::new();

    while let Some(ty) = pending.pop() {
      let kind = self.ty_checker.kind_of(ty);

      if seen.contains(&kind) {
        continue;
      }

      seen.push(kind);

      let table = &self.ty_checker.ty_table;

      match kind {
        Ty::Struct(id) => {
          let Some(struct_ty) = table.struct_ty(id) else {
            continue;
          };

          if struct_ty.name == target {
            return true;
          }

          let fields = table.struct_fields(struct_ty);

          pending.extend(fields.iter().map(|field| field.ty_id));
        }
        Ty::Enum(id) => {
          let Some(enum_ty) = table.enum_ty(id) else {
            continue;
          };

          if enum_ty.name == target {
            return true;
          }

          for variant in table.enum_variants(enum_ty) {
            pending.extend(table.variant_fields(variant));
          }
        }
        Ty::Tuple(id) => {
          if let Some(tuple) = table.tuple(id) {
            pending.extend(table.tuple_elems(tuple));
          }
        }
        Ty::Array(id) => {
          if let Some(array) = table.array(id)
            && array.size.is_some()
          {
            pending.push(array.elem_ty);
          }
        }
        _ => {}
      }
    }

    false
  }

  fn resolve_type_token(&mut self, idx: usize) -> TyId {
    match self.tree.nodes[idx].token {
      Token::IntType => self.ty_checker.int_type(),
      Token::S8Type => self.ty_checker.intern_ty(Ty::Int {
        signed: true,
        width: zo_ty::IntWidth::S8,
      }),
      Token::S16Type => self.ty_checker.intern_ty(Ty::Int {
        signed: true,
        width: zo_ty::IntWidth::S16,
      }),
      Token::S32Type => self.ty_checker.s32_type(),
      Token::S64Type => self.ty_checker.intern_ty(Ty::Int {
        signed: true,
        width: zo_ty::IntWidth::S64,
      }),
      Token::UintType => self.ty_checker.intern_ty(Ty::Int {
        signed: false,
        width: zo_ty::IntWidth::U32,
      }),
      Token::U8Type => self.ty_checker.intern_ty(Ty::Int {
        signed: false,
        width: zo_ty::IntWidth::U8,
      }),
      Token::U16Type => self.ty_checker.intern_ty(Ty::Int {
        signed: false,
        width: zo_ty::IntWidth::U16,
      }),
      Token::U32Type => self.ty_checker.u32_type(),
      Token::U64Type => self.ty_checker.intern_ty(Ty::Int {
        signed: false,
        width: zo_ty::IntWidth::U64,
      }),
      Token::FloatType => self.ty_checker.f64_type(),
      Token::F32Type => self.ty_checker.f32_type(),
      Token::F64Type => self.ty_checker.f64_type(),
      Token::BoolType => self.ty_checker.bool_type(),
      Token::CharType => self.ty_checker.char_type(),
      Token::StrType => self.ty_checker.str_type(),
      Token::BytesType => self.ty_checker.bytes_type(),
      Token::TemplateType => self.ty_checker.template_ty(),
      Token::Ident => {
        if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
          self
            .ty_checker
            .resolve_ty_symbol(sym, self.interner)
            .unwrap_or_else(|| self.ty_checker.unit_type())
        } else {
          self.ty_checker.unit_type()
        }
      }
      Token::SelfUpper => {
        // Resolve Self to the applied type.
        if let Some(type_name) = self.apply_context {
          self
            .ty_checker
            .resolve_ty_name(type_name)
            .unwrap_or_else(|| self.ty_checker.unit_type())
        } else {
          self.ty_checker.unit_type()
        }
      }
      // Generic type parameter: $T.
      // Dollar is followed by Ident(T). Look up in the
      // active type_params mapping.
      Token::Dollar => {
        if idx + 1 < self.tree.nodes.len()
          && self.tree.nodes[idx + 1].token == Token::Ident
        {
          if let Some(NodeValue::Symbol(sym)) = self.node_value(idx + 1) {
            // Find the type param's inference var.
            if let Some((_, ty)) =
              self.type_params.iter().find(|(name, _)| *name == sym)
            {
              *ty
            } else {
              if !self.prescan_only {
                let span = self.tree.spans[idx];

                self.report(ErrorKind::UndefinedTypeParam, span);
              }

              self.ty_checker.fresh_var()
            }
          } else {
            self.ty_checker.fresh_var()
          }
        } else {
          self.ty_checker.fresh_var()
        }
      }
      _ => self.ty_checker.unit_type(),
    }
  }

  /// Resolve a single type appearing in a parameter or
  /// return position of `fun` / `ffi` declarations.
  ///
  /// Dispatches on the leading token:
  ///   - `LBracket`        → array (`[]T`, `[N]T`, multi-dim)
  ///   - `LParen`          → tuple (`(T1, T2, …)`)
  ///   - `FnType`          → function (`Fn(T1, T2) -> R`)
  ///   - `Dollar` + Ident  → generic (`$T`, 2 nodes)
  ///   - `is_ty()` / Ident → single-token builtin /
  ///     user-defined name
  ///
  /// Returns `(TyId, next_idx)` where `next_idx` points
  /// past the last consumed node. `None` for tokens that
  /// don't introduce a type — caller decides whether to
  /// fall through or report an error.
  fn resolve_param_or_return_ty(
    &mut self,
    idx: usize,
    end_idx: usize,
  ) -> Option<(TyId, usize)> {
    if idx >= end_idx {
      return None;
    }

    let tok = self.tree.nodes[idx].token;

    match tok {
      Token::LBracket => self.resolve_array_type(idx, end_idx),
      Token::LParen => Some(self.resolve_tuple_type(idx)),
      Token::FnType => Some(self.resolve_fn_type(idx)),
      Token::Dollar if idx + 1 < end_idx => {
        let ty = self.resolve_type_token(idx);

        Some((ty, idx + 2))
      }
      // `any <Abstract>` — the parser baked the abstract's
      // symbol into the node value during the TypeAnnotation
      // pass. Single tree node, zero lookaheads.
      //
      // Object-safety gate: the abstract's `dyn_safe` flag
      // is set at `execute_abstract` time by tracking
      // `Token::SelfUpper` in non-receiver positions. If
      // the user reaches `any <Abstract>` for an unsafe
      // abstract, raise `E0349` at the annotation span
      // and yield `None` so the param parses as untyped
      // rather than as a broken `Ty::Dyn`.
      Token::Any => {
        if let Some(NodeValue::Symbol(abs_sym)) = self.node_value(idx) {
          let unsafe_dyn = self
            .abstract_defs
            .get(&abs_sym)
            .is_some_and(|d| !d.dyn_safe);

          if unsafe_dyn {
            self.report(ErrorKind::AbstractNotDynSafe, self.tree.spans[idx]);

            return None;
          }

          if let Some(dyn_ty) = self.ty_checker.resolve_dyn_ty(abs_sym) {
            return Some((dyn_ty, idx + 1));
          }
        }
        None
      }
      t if t.is_ty() || t == Token::Ident || t == Token::SelfUpper => {
        let ty = self.resolve_type_token(idx);

        Some((ty, idx + 1))
      }
      _ => None,
    }
  }

  /// Collect a trailing `<T1, T2, …>` generic-args list
  /// after a single-token return type — used by both
  /// `execute_fun` and `execute_ffi` to build the type-
  /// args vector before unifying the return-shape.
  /// Compound return types (`[]T`, tuples, `Fn(…)`) own
  /// their type-args; only single-token names need this
  /// loop.
  fn collect_trailing_generic_args(
    &mut self,
    idx: &mut usize,
    end_idx: usize,
    out: &mut Vec<TyId>,
  ) {
    while *idx < end_idx {
      let tok = self.tree.nodes[*idx].token;

      // `SelfUpper` resolves to the enclosing apply ty
      // via `resolve_type_token`; accepting it here is
      // what keeps `Result<Self, int>` return-arg lists
      // populated.
      if tok.is_ty() || tok == Token::Ident || tok == Token::SelfUpper {
        out.push(self.resolve_type_token(*idx));

        *idx += 1;
      } else if matches!(tok, Token::Lt | Token::Gt | Token::Comma) {
        *idx += 1;
      } else {
        break;
      }
    }
  }

  /// Resolves a `Fn(T1, T2) -> R` type annotation.
  ///
  /// Scans forward from the FnType token to consume the full
  /// pattern: `FnType ( type1 , type2 ) -> return_type`.
  /// Returns `(TyId, skip_to)` where skip_to is the index
  /// past the last consumed node.
  fn resolve_fn_type(&mut self, idx: usize) -> (TyId, usize) {
    self.resolve_nested_type(idx, Self::resolve_fn_type_levels)
  }

  /// Read the tuple or function type at `idx` with `resolve`, one
  /// level deeper than the type it sits in. Past the limit the
  /// type is reported and skipped whole, without another call.
  fn resolve_nested_type(
    &mut self,
    idx: usize,
    resolve: fn(&mut Self, usize) -> (TyId, usize),
  ) -> (TyId, usize) {
    if self.type_syntax_depth >= MAX_TYPE_NESTING {
      self.report_type_nesting(idx);

      return (self.ty_checker.error_type(), self.skip_parenthesized(idx));
    }

    self.type_syntax_depth += 1;

    let (ty, next) = resolve(self, idx);

    self.type_syntax_depth -= 1;

    // The counter bounds the calls. The type may still be deeper
    // than they are: each level can hold a run of arrays.
    (self.bounded_ty(ty, idx), next)
  }

  /// Index of the node after the parenthesized group that opens at
  /// or after `idx`, or the end of the tree when it never closes.
  fn skip_parenthesized(&self, idx: usize) -> usize {
    let mut depth = 0u32;

    for (at, node) in self.tree.nodes.iter().enumerate().skip(idx) {
      match node.token {
        Token::LParen => depth += 1,
        Token::RParen => {
          depth = depth.saturating_sub(1);

          if depth == 0 {
            return at + 1;
          }
        }
        _ => {}
      }
    }

    self.tree.nodes.len()
  }

  /// The levels of [`Self::resolve_fn_type`]: the function type
  /// at `idx` and the types nested in it.
  fn resolve_fn_type_levels(&mut self, idx: usize) -> (TyId, usize) {
    let len = self.tree.nodes.len();
    let mut j = idx + 1;
    let mut param_tys = Vec::new();
    let mut return_ty = self.ty_checker.unit_type();

    // Skip (
    if j < len && self.tree.nodes[j].token == Token::LParen {
      j += 1;
    }

    // Collect param types until )
    while j < len && self.tree.nodes[j].token != Token::RParen {
      let tok = self.tree.nodes[j].token;

      if tok == Token::Comma {
        j += 1;

        continue;
      }

      if tok == Token::FnType {
        // Nested Fn type: Fn(Fn(int) -> int) -> int
        let (nested_ty, skip) = self.resolve_fn_type(j);

        param_tys.push(nested_ty);

        j = skip;

        continue;
      }

      // Generic type parameter: `$T`, `$U`, … inside the
      // Fn signature. Two tokens — `Dollar` then `Ident`.
      // Resolves through the active `self.type_params` map
      // populated by the enclosing `fun foo<$T>` / apply
      // header. Without this arm, `Fn($T) -> bool` parses
      // as `Fn() -> bool` and any closure passed to a
      // method like `.filter(f: Fn($T) -> bool)` mismatches
      // on arity at the call site.
      if tok == Token::Dollar
        && j + 1 < len
        && self.tree.nodes[j + 1].token == Token::Ident
        && let Some(NodeValue::Symbol(sym)) = self.node_value(j + 1)
        && let Some((_, ty)) =
          self.type_params.iter().find(|(name, _)| *name == sym)
      {
        param_tys.push(*ty);
        j += 2;

        continue;
      }

      if tok.is_ty() || tok == Token::Ident {
        param_tys.push(self.resolve_type_token(j));
      }

      j += 1;
    }

    // Skip )
    if j < len && self.tree.nodes[j].token == Token::RParen {
      j += 1;
    }

    // Check for -> return type
    if j < len && self.tree.nodes[j].token == Token::Arrow {
      j += 1;

      if j < len {
        let tok = self.tree.nodes[j].token;

        if tok == Token::FnType {
          // Return type is a Fn type
          let (nested_ty, skip) = self.resolve_fn_type(j);

          return_ty = nested_ty;
          j = skip;
        } else if tok == Token::Dollar
          && j + 1 < len
          && self.tree.nodes[j + 1].token == Token::Ident
          && let Some(NodeValue::Symbol(sym)) = self.node_value(j + 1)
          && let Some((_, ty)) =
            self.type_params.iter().find(|(name, _)| *name == sym)
        {
          // Symmetric with the param-side `$T` arm above.
          // `Fn(int) -> $U` returns the generic param's
          // fresh inference var, which the mono pass binds
          // to a concrete type per call site.
          return_ty = *ty;
          j += 2;
        } else if tok.is_ty() || tok == Token::Ident {
          return_ty = self.resolve_type_token(j);

          j += 1;
        }
      }
    }

    let fun_ty_id = self.ty_checker.ty_table.intern_fun(param_tys, return_ty);
    let ty_id = self.ty_checker.intern_ty(Ty::Fun(fun_ty_id));

    (ty_id, j)
  }

  /// Resolves a `(T1, T2, ...) ` tuple type annotation.
  ///
  /// Scans forward from `(` to consume the full pattern.
  /// Returns `(TyId, skip_to)`.
  fn resolve_tuple_type(&mut self, idx: usize) -> (TyId, usize) {
    self.resolve_nested_type(idx, Self::resolve_tuple_type_levels)
  }

  /// The levels of [`Self::resolve_tuple_type`]: the tuple type
  /// at `idx` and the types nested in it.
  fn resolve_tuple_type_levels(&mut self, idx: usize) -> (TyId, usize) {
    let len = self.tree.nodes.len();
    let mut j = idx + 1; // Skip (
    let mut elem_tys = Vec::new();

    while j < len && self.tree.nodes[j].token != Token::RParen {
      let tok = self.tree.nodes[j].token;

      if tok == Token::Comma {
        j += 1;

        continue;
      }

      if tok == Token::FnType {
        let (nested, skip) = self.resolve_fn_type(j);
        elem_tys.push(nested);

        j = skip;

        continue;
      }

      if tok == Token::LParen {
        // Nested tuple type.
        let (nested, skip) = self.resolve_tuple_type(j);
        elem_tys.push(nested);

        j = skip;

        continue;
      }

      // Accept both keyword types (`int`, `bool`, …) and
      // user-defined idents (struct/enum/alias names).
      // Without the Ident arm, `(Point, Point)` produced an
      // empty-element tuple — `resolve_type_token` already
      // knows how to resolve idents, but `is_ty()` is
      // deliberately keyword-only, so the tuple loop needs
      // its own arm.
      if tok.is_ty() || tok == Token::Ident {
        elem_tys.push(self.resolve_type_token(j));
      } else if tok == Token::Dollar
        && j + 1 < len
        && self.tree.nodes[j + 1].token == Token::Ident
      {
        // Generic element: `($T, $T)`. The alias body for
        // `type Pair<$T> = ($T, $T);` resolves each `$T`
        // through the active `type_params` map; without
        // this arm the Dollar token falls through and
        // both elements collapse to nothing.
        elem_tys.push(self.resolve_type_token(j));
        j += 2;

        continue;
      }

      j += 1;
    }

    // Skip )
    if j < len && self.tree.nodes[j].token == Token::RParen {
      j += 1;
    }

    let tuple_ty_id = self.ty_checker.ty_table.intern_tuple(elem_tys);
    let ty_id = self.ty_checker.intern_ty(Ty::Tuple(tuple_ty_id));

    (ty_id, j)
  }

  /// Partition a closure body's free outer locals into by-value
  /// captures and reactive dependencies. A `mut` in the function's
  /// `reactive_cells` is read through its runtime cell (`Load Local`
  /// → `_zo_state_get*`), so it stays free; every other free outer
  /// local is captured by value. Returns `(captures, reactive_deps)`:
  /// `captures` drives the closure's env box and the bare-vs-box
  /// choice; `reactive_deps` are the cell-backed reads a computed
  /// `{expr}` binding registers as its dependency slots.
  fn identify_captures(
    &self,
    body_start: usize,
    body_end: usize,
    params: &[(Symbol, TyId)],
  ) -> (Vec<(Symbol, TyId, bool)>, Vec<Symbol>) {
    let mut captures = Vec::new();
    let mut reactive_deps = Vec::new();
    let mut seen: HashSet<Symbol> = HashSet::default();

    for idx in body_start..body_end {
      if self.tree.nodes[idx].token != Token::Ident {
        continue;
      }

      if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
        if params.iter().any(|(n, _)| *n == sym) {
          continue;
        }

        // A recursive closure references its own name.
        if self.pending_decl.as_ref().is_some_and(|d| d.name == sym) {
          continue;
        }

        if seen.contains(&sym) {
          continue;
        }

        if let Some(local) = self.lookup_local(sym) {
          let is_mutable = local.mutability == Mutability::Yes;

          seen.insert(sym);

          if is_mutable && self.reactive_cells.contains(&sym) {
            reactive_deps.push(sym);
          } else {
            captures.push((sym, local.ty_id, is_mutable));
          }
        }
      }
    }

    (captures, reactive_deps)
  }

  /// The outer local the node at `idx` assigns or mutates, or `None`.
  /// A method call counts as a write: `recv.m()` may mutate `recv`
  /// through `mut self`, so over-approximating keeps a real mutation
  /// from silently losing its reactive cell.
  fn write_target_at(
    &self,
    idx: usize,
    body_start: usize,
    body_end: usize,
  ) -> Option<Symbol> {
    match self.tree.nodes[idx].token {
      Token::Eq
      | Token::PlusEq
      | Token::MinusEq
      | Token::StarEq
      | Token::SlashEq
      | Token::PercentEq
      | Token::AmpEq
      | Token::PipeEq
      | Token::CaretEq
      | Token::LShiftEq
      | Token::RShiftEq
        if idx > body_start
          && self.tree.nodes[idx - 1].token == Token::Ident =>
      {
        match self.node_value(idx - 1) {
          Some(NodeValue::Symbol(sym)) => Some(sym),
          _ => None,
        }
      }
      Token::Dot
        if idx >= body_start + 2
          && idx + 1 < body_end
          && self.tree.nodes[idx - 2].token == Token::Ident
          && self.tree.nodes[idx - 1].token == Token::Ident
          && self.tree.nodes[idx + 1].token == Token::LParen =>
      {
        match self.node_value(idx - 2) {
          Some(NodeValue::Symbol(sym)) => Some(sym),
          _ => None,
        }
      }
      Token::Eq
      | Token::PlusEq
      | Token::MinusEq
      | Token::StarEq
      | Token::SlashEq
      | Token::PercentEq
        if idx > body_start
          && self.tree.nodes[idx - 1].token == Token::RBracket =>
      {
        let mut depth = 0usize;
        let mut probe = idx - 1;

        let root = loop {
          match self.tree.nodes[probe].token {
            Token::RBracket => depth += 1,
            Token::LBracket => {
              depth -= 1;

              if depth == 0 {
                break (probe > body_start
                  && self.tree.nodes[probe - 1].token == Token::Ident)
                  .then(|| self.node_value(probe - 1))
                  .flatten();
              }
            }
            _ => {}
          }

          if probe == body_start {
            break None;
          }

          probe -= 1;
        };

        match root {
          Some(NodeValue::Symbol(sym)) => Some(sym),
          _ => None,
        }
      }
      Token::Eq
      | Token::PlusEq
      | Token::MinusEq
      | Token::StarEq
      | Token::SlashEq
      | Token::PercentEq
        if idx > body_start && self.tree.nodes[idx - 1].token == Token::Dot =>
      {
        self.assign_target_root(idx - 1, body_start)
      }
      Token::Dot
        if idx >= body_start + 2
          && self.tree.nodes[idx - 1].token == Token::Ident
          && self.tree.nodes[idx - 2].token == Token::Ident =>
      {
        let is_mutator = matches!(
          self.node_value(idx - 1),
          Some(NodeValue::Symbol(method))
            if matches!(self.interner.get(method), "push" | "pop" | "remove")
        );

        if is_mutator {
          match self.node_value(idx - 2) {
            Some(NodeValue::Symbol(sym)) => Some(sym),
            _ => None,
          }
        } else {
          None
        }
      }
      _ => None,
    }
  }

  /// Walk an assignment target's postorder subtree — ending at
  /// `end_idx`, the node just before the `=` — back to its root
  /// binding, stepping over `.field` accesses and `[index]` bracket
  /// pairs. `p.field`, `arr[i]`, and `arr[i].field` all resolve to
  /// their base ident; `None` for a non-ident base (`f()[i].x`).
  fn assign_target_root(
    &self,
    end_idx: usize,
    body_start: usize,
  ) -> Option<Symbol> {
    let mut probe = end_idx;

    loop {
      match self.tree.nodes[probe].token {
        Token::Ident => {
          return match self.node_value(probe) {
            Some(NodeValue::Symbol(sym)) => Some(sym),
            _ => None,
          };
        }
        // `recv.field` — the field ident sits at `probe - 1`, so the
        // receiver's last node is at `probe - 2`.
        Token::Dot => {
          if probe < body_start + 2 {
            return None;
          }

          probe -= 2;
        }
        // `recv[index]` — skip the matching bracket pair; the
        // receiver's last node sits just before the `[`.
        Token::RBracket => {
          let mut depth = 0usize;

          loop {
            match self.tree.nodes[probe].token {
              Token::RBracket => depth += 1,
              Token::LBracket => {
                depth -= 1;

                if depth == 0 {
                  break;
                }
              }
              _ => {}
            }

            if probe == body_start {
              return None;
            }

            probe -= 1;
          }

          if probe == body_start {
            return None;
          }

          probe -= 1;
        }
        _ => return None,
      }
    }
  }

  /// The outer locals a closure in this function body writes. A
  /// handler runs after `main` returns, so a `mut` it writes must
  /// outlive the stack frame in a runtime cell; a `mut` no closure
  /// writes is fixed from creation, so a by-value capture is correct.
  /// `spawn` subtrees are excluded — a task captures by value, never
  /// through reactive state. Runs at function entry before any local
  /// is declared, so it collects raw symbols; the `mut` filter applies
  /// at capture time (`identify_captures`) and where `state_vars`
  /// ships, both of which have the locals in scope.
  fn collect_reactive_cells(
    &self,
    body_start: usize,
    body_end: usize,
  ) -> HashSet<Symbol> {
    let mut cells: HashSet<Symbol> = HashSet::default();
    let mut closures: Vec<usize> = Vec::new();
    let mut idx = body_start;

    // An event handler runs AFTER its closure was created, so a `mut`
    // it merely READS must resolve to the live cell too — a by-value
    // capture would freeze the stale creation-time value (and a
    // `float` capture crashes: the reactive dispatcher invokes the
    // handler with no env, so the capture load dereferences garbage).
    // Scoped to template functions so ordinary `map` / callback
    // closures keep by-value capture; `spawn` bodies are skipped
    // below and snapshot by value regardless.
    let has_template = (body_start..body_end)
      .any(|i| self.tree.nodes[i].token == Token::TemplateAssign);

    while idx < body_end {
      while closures.last().is_some_and(|&end| idx >= end) {
        closures.pop();
      }

      let node = self.tree.nodes[idx];

      match node.token {
        Token::Spawn => {
          idx = (node.child_start + node.child_count()) as usize;

          continue;
        }
        Token::Fn => {
          closures.push((node.child_start + node.child_count()) as usize);
          idx += 1;

          continue;
        }
        _ => {}
      }

      if !closures.is_empty() {
        if let Some(sym) = self.write_target_at(idx, body_start, body_end) {
          cells.insert(sym);
        } else if has_template
          && node.token == Token::Ident
          && let Some(NodeValue::Symbol(sym)) = self.node_value(idx)
        {
          // Over-collects (fn names, fields, closure params); the
          // `state_vars` filter keeps only mutable outer locals and
          // `identify_captures` skips params, so the noise is inert.
          cells.insert(sym);
        }
      }

      idx += 1;
    }

    cells
  }

  /// Executes a closure expression: `fn(params) { body }`
  /// or `fn(params) => expr`.
  ///
  /// Closures are anonymous functions with by-copy capture.
  /// Captures become prepended parameters in the generated
  /// FunDef. The closure value is pushed onto the stack.
  /// Install a synthetic `Fn(param_ty) -> ?fresh` annotation
  /// through `pending_decl` so `execute_closure`'s
  /// param-propagation block (line 5897 area) types an
  /// otherwise-unannotated user param. Returns the previous
  /// `pending_decl` (typically the outer let-binding's),
  /// which the caller restores once propagation has run.
  ///
  /// Used by `@input`/`@change` event-handler closures
  /// (param `e: Event`) and by `arr.map(fn(t) => …)`
  /// (param `t: T` from the receiver array's element type).
  fn install_synthetic_fn_pending_decl(
    &mut self,
    name: &str,
    param_ty: TyId,
    span: Span,
  ) -> Option<PendingDecl> {
    let fresh_ret = self.ty_checker.fresh_var();
    let fun_ty_id = self
      .ty_checker
      .ty_table
      .intern_fun(vec![param_ty], fresh_ret);
    let ann_ty = self.ty_checker.intern_ty(Ty::Fun(fun_ty_id));
    let saved = self.pending_decl.take();

    self.pending_decl = Some(PendingDecl {
      name: self.interner.intern(name),
      is_mutable: false,
      is_constant: false,
      pubness: Pubness::No,
      annotated_ty: Some(ann_ty),
      span,
      init_start_idx: self.sir.instructions.len(),
      tuple_pattern: None,
    });

    saved
  }

  fn execute_closure(&mut self, start_idx: usize, end_idx: usize) {
    // -- 1. Parse parameters ---------------------------------

    let mut params: Vec<(Symbol, TyId)> = Vec::new();
    let mut return_ty = self.ty_checker.unit_type();
    let mut idx = start_idx + 1; // Skip Fn token.

    // Skip LParen.
    if idx < end_idx && self.tree.nodes[idx].token == Token::LParen {
      idx += 1;

      while idx < end_idx {
        match self.tree.nodes[idx].token {
          Token::RParen => {
            idx += 1;

            break;
          }
          Token::Ident => {
            if let Some(NodeValue::Symbol(pname)) = self.node_value(idx) {
              idx += 1;

              // Skip optional colon between name and type.
              if idx < end_idx && self.tree.nodes[idx].token == Token::Colon {
                idx += 1;
              }

              // Typed param: `x: int`, `x: Shape`, or untyped: `x`
              let pty = if idx < end_idx
                && (self.tree.nodes[idx].token.is_ty()
                  || self.tree.nodes[idx].token == Token::Ident
                  || self.tree.nodes[idx].token == Token::LBracket
                  || self.tree.nodes[idx].token == Token::SelfUpper)
              {
                let ty = self.resolve_type_token(idx);

                idx += 1;

                ty
              } else {
                self.ty_checker.fresh_var()
              };

              params.push((pname, pty));

              // Skip comma.
              if idx < end_idx && self.tree.nodes[idx].token == Token::Comma {
                idx += 1;
              }
            } else {
              idx += 1;
            }
          }
          _ => idx += 1,
        }
      }
    }

    // Check for return type annotation.
    while idx < end_idx {
      match self.tree.nodes[idx].token {
        Token::Arrow => {
          if idx + 1 < end_idx {
            idx += 1;

            if self.tree.nodes[idx].token == Token::FnType {
              let (ty, skip) = self.resolve_fn_type(idx);

              return_ty = ty;
              idx = skip;
            } else if self.tree.nodes[idx].token == Token::LBracket {
              if let Some((ty, next)) = self.resolve_array_type(idx, end_idx) {
                return_ty = ty;
                idx = next;
              }
            } else {
              return_ty = self.resolve_type_token(idx);
              idx += 1;
            }
          }

          break;
        }
        Token::LBrace | Token::FatArrow => break,
        _ => idx += 1,
      }
    }

    // -- 1b. Propagate types from declaration annotation ------
    // If the enclosing decl has a Fn annotation, unify its
    // param/return types with the closure's inferred ones
    // before executing the body — lets `fn(x)` resolve via
    // `Fn(int) -> int`. For `arr.map(fn(t) => ...)` there's
    // no Fn-typed decl in scope (outer let is `[]U`), so
    // synthesize one off `dot_method_recv_ty`'s element type
    // for this propagation step only. Restored just below.
    //
    // Hot-path discipline: gate the synthesis behind the
    // cheap `Token::Dot` check at `start_idx - 2` BEFORE
    // touching any HashMap or interner — every closure runs
    // through this code path, not just `.map`'s.
    let saved_pending_for_map = if start_idx >= 2
      && self.tree.nodes[start_idx - 2].token == Token::Dot
      && let Some(&(recv_ty, _)) = self.dot_method_recv_ty.get(&(start_idx - 2))
      && let Ty::Array(aid) = self.ty_checker.kind_of(recv_ty)
      && let Some(at) = self.ty_checker.ty_table.array(aid)
    {
      let elem_ty = at.elem_ty;
      let span = self.tree.spans[start_idx];

      Some(self.install_synthetic_fn_pending_decl(
        "__map_closure_arg",
        elem_ty,
        span,
      ))
    } else {
      None
    };

    if let Some(ref decl) = self.pending_decl
      && let Some(ann_ty) = decl.annotated_ty
    {
      let ann = self.ty_checker.resolve_ty(ann_ty);

      if let Ty::Fun(fun_ty_id) = ann
        && let Some(fun_ty) = self.ty_checker.ty_table.fun(&fun_ty_id).copied()
      {
        let ann_params = self.ty_checker.ty_table.fun_params(&fun_ty).to_vec();

        // Unify each param type pairwise.
        for (i, (_, pty)) in params.iter_mut().enumerate() {
          if let Some(&ann_pty) = ann_params.get(i) {
            let span = self.tree.spans[start_idx];

            if let Some(unified) = self.ty_checker.unify(*pty, ann_pty, span) {
              *pty = unified;
            }
          }
        }

        // Propagate return type if closure has none.
        if return_ty == self.ty_checker.unit_type()
          && fun_ty.return_ty != self.ty_checker.unit_type()
        {
          return_ty = fun_ty.return_ty;
        }
      }
    }

    // Restore the outer pending_decl now that the .map
    // synthetic has done its job (param-type propagation
    // above). Leaving it in place would make the outer
    // let's finalize see the wrong shape.
    if let Some(orig) = saved_pending_for_map {
      self.pending_decl = orig;
    }

    // -- 2. Determine body range -----------------------------

    let (body_start_idx, body_end_idx) =
      if idx < end_idx && self.tree.nodes[idx].token == Token::FatArrow {
        // Inline form: fn(x) => expr. A body that opens a
        // template (`fn(t) => <li>{t}</li>`) parses behind a
        // synthetic `TemplateFragmentStart`, identical to a
        // `::=` binding's shape — force the return type to
        // `</>` so capture/store unifications agree with how
        // the template-fragment executor emits the result.
        if self
          .tree
          .nodes
          .get(idx + 1)
          .is_some_and(|n| n.token == Token::TemplateFragmentStart)
        {
          return_ty = self.ty_checker.template_ty();
        }

        // Exclude trailing Semicolon — it belongs to the
        // enclosing declaration, not the closure body.
        let end = if end_idx > 0
          && self
            .tree
            .nodes
            .get(end_idx - 1)
            .is_some_and(|n| n.token == Token::Semicolon)
        {
          end_idx - 1
        } else {
          end_idx
        };

        (idx + 1, end)
      } else if idx < end_idx && self.tree.nodes[idx].token == Token::LBrace {
        // Block form: fn(x) { body }
        // Find matching RBrace within children.
        let brace_start = idx;
        let brace_header = self.tree.nodes[brace_start];

        let brace_children_end =
          (brace_header.child_start + brace_header.child_count()) as usize;

        // Body is the block's children.
        // RBrace is at end_idx - 1 (sibling after block).
        (brace_start + 1, brace_children_end)
      } else {
        // Malformed closure.
        self.skip_until = end_idx;
        return;
      };

    // -- 3. Capture analysis ---------------------------------

    let (captures, _reactive_deps) =
      self.identify_captures(body_start_idx, body_end_idx, &params);

    // -- 4. Build combined params: user params + env (env-last) --
    //
    // Captures are NOT params. A capturing closure takes the user
    // params plus one synthetic env pointer (the box
    // `{ code_ptr, cap_0, … }`); a non-capturing one stays a bare
    // pointer. Env-LAST keeps the codegen prologue positional.

    let capture_count = captures.len() as u32;
    let mut combined_params = params.clone();

    if capture_count > 0 {
      let env_sym = self.interner.intern("__closure_env__");

      combined_params.push((env_sym, self.ty_checker.int_type()));
    }

    // -- 5. Generate unique closure name ---------------------

    let closure_name = self
      .interner
      .intern(&format!("__closure_{}", self.closure_counter));

    self.closure_counter += 1;

    // -- 6. Save outer state ---------------------------------

    let outer_value_stack = std::mem::take(&mut self.value_stack);
    let outer_ty_stack = std::mem::take(&mut self.ty_stack);
    let outer_sir_values = std::mem::take(&mut self.sir_values);
    let outer_function = self.current_function.take();

    // -- 7. Emit FunDef into temporary SIR -------------------
    // Closure instructions are buffered and flushed after the
    // enclosing function's Return. This prevents DCE from
    // treating nested FunDefs as function boundaries.

    let mut closure_sir = Sir::new();
    closure_sir.next_value_id = self.sir.next_value_id;
    // Carry the label counter so the closure's `Insn::Label` ids stay
    // globally unique — codegen resolves every branch fixup against
    // one flat label map, so two closures restarting at `L0` would
    // make the first's `jmp L0` bind to the second's epilogue.
    closure_sir.next_label_id = self.sir.next_label_id;

    let outer_sir = std::mem::replace(&mut self.sir, closure_sir);

    let body_start = 1u32; // Body starts right after FunDef.
    let fundef_idx = 0;

    self.sir.emit(Insn::FunDef {
      name: closure_name,
      params: combined_params.clone(),
      return_ty,
      body_start,
      kind: FunctionKind::Closure { capture_count },
      pubness: Pubness::No,
      self_kind: SelfKind::None,
      link_name: None,
      owning_pack: None,
      span: Span::ZERO,
      is_test: false,
    });

    // Register for call resolution.
    self.push_fun(FunDef {
      name: closure_name,
      params: combined_params.clone(),
      return_ty,
      body_start,
      kind: FunctionKind::Closure { capture_count },
      pubness: Pubness::No,
      type_params: Vec::new(),
      type_param_bounds: Vec::new(),
      bare_fn_param_mask: 0,
      return_type_args: Vec::new(),
      self_kind: SelfKind::None,
      owning_pack: None,
      span: Span::ZERO,
      is_test: false,
    });

    // Update pre-registered letrec local (if any) so
    // recursive calls inside the closure body can
    // resolve via resolve_closure_call.
    if let Some(decl) = &self.pending_decl {
      let decl_name = decl.name;

      if let Some(pos) = self.lookup_local_idx(decl_name).map(|i| i as usize) {
        let cv = self.values.store_closure(ClosureValue {
          fun_name: closure_name,
          captures: Vec::new(),
        });

        self.locals[pos].value_id = cv;
      }
    }

    // Save pending_decl so the closure body's semicolons
    // don't consume the outer imu declaration.
    let outer_pending_decl = self.pending_decl.take();

    // -- 8. Set function context + scope ---------------------

    self.current_function = Some(FunCtx {
      name: closure_name,
      return_ty,
      fundef_idx,
      has_explicit_return: false,
      has_return_type_annotation: return_ty != self.ty_checker.unit_type(),
      return_ty_span: Span::ZERO,
      name_span: Span::ZERO,
      pending_return: false,
      scope_depth: self.scope_stack.len(),
      locals_base: self.locals.len(),
    });

    // Executing the body here only lowers it to SIR — the closure runs
    // at its call site, not now. A write to a *free* outer mutable
    // (`count -= 1` in an event handler that no longer captures `count`)
    // would otherwise overwrite that local's compile-time value with the
    // emitted `BinOp` result, blanking a later `{count}` text bake.
    // Snapshot the enclosing mutables (the only Store targets) and
    // restore them after the body, keeping lowering side-effect-free on
    // the outer scope. A captured var is shadowed by its param local, so
    // its outer copy never moves either way.
    let outer_mut_values: Vec<(usize, ValueId)> = self
      .locals
      .iter()
      .enumerate()
      .filter(|(_, local)| local.mutability == Mutability::Yes)
      .map(|(idx, local)| (idx, local.value_id))
      .collect();

    // Param scope.
    self.push_scope();

    for (i, (pname, pty)) in combined_params.iter().enumerate() {
      let value_id = self.values.store_runtime(i as u32);

      self.push_local(Local {
        name: *pname,
        ty_id: *pty,
        value_id,
        pubness: Pubness::No,
        mutability: Mutability::No,
        sir_value: None,
        local_kind: LocalKind::Parameter,
        auto_drop: AutoDrop::No,
        owning_pack: None,
        span: Span::ZERO,
      });

      if let Some(frame) = self.scope_stack.last_mut() {
        frame.count += 1;
      }
    }

    // Bring each captured name into scope and mark it a capture:
    // a reference in the body lowers to `Load Capture(i)`, which
    // reads `[env + 8 + 8*i]`. Saved/restored so a nested closure
    // sees only its own captures. A captured `mut` stays mutable —
    // its env copy is mutated locally (by-value capture).
    let saved_captures = std::mem::take(&mut self.active_closure_captures);

    for (i, (cname, cty, is_mut)) in captures.iter().enumerate() {
      let dst = ValueId(self.sir.next_value_id);

      self.sir.next_value_id += 1;

      let cap_sir = self.sir.emit(Insn::Load {
        dst,
        src: LoadSource::Capture(i as u32),
        ty_id: *cty,
      });
      let value_id = self.values.store_runtime(cap_sir.0);

      self.push_local(Local {
        name: *cname,
        ty_id: *cty,
        value_id,
        pubness: Pubness::No,
        mutability: if *is_mut {
          Mutability::Yes
        } else {
          Mutability::No
        },
        sir_value: Some(cap_sir),
        local_kind: LocalKind::Variable,
        auto_drop: AutoDrop::No,
        owning_pack: None,
        span: Span::ZERO,
      });

      self.active_closure_captures.insert(*cname, i as u32);

      if let Some(frame) = self.scope_stack.last_mut() {
        frame.count += 1;
      }
    }

    // Body scope (maintains scope_depth invariant).
    self.push_scope();

    // -- 9. Execute body nodes -------------------------------

    let saved_skip = self.skip_until;

    self.skip_until = 0;

    for i in body_start_idx..body_end_idx {
      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);
    }

    // -- 9b. Finalize pending operations ----------------------
    // Inline closures (`fn() => expr`) have no Semicolon to
    // trigger compound assignment finalization. Do it here
    // so `fn() => count += 1` emits the BinOp + Store.

    self.apply_deferred_binop();

    // Compound/regular assignments are statements — they
    // don't produce a return value. Track whether one was
    // finalized so the implicit return emits unit. Array and
    // field assignments (`todos[0] = x`, `p.x = y`) finalize
    // here too — without it the store never emits and the RHS
    // leaks as the closure's implicit return.
    let had_compound =
      self.pending_compound.is_some() || self.pending_compound_field.is_some();
    let had_assign = self.pending_assign.is_some()
      || self.pending_array_assign.is_some()
      || self.pending_field_assign.is_some();

    self.finalize_pending_compound();
    self.finalize_pending_assign();
    self.finalize_pending_array_assign();
    self.finalize_pending_field_assign();

    // -- 10. Emit implicit return ----------------------------

    let has_explicit = self
      .current_function
      .as_ref()
      .is_some_and(|c| c.has_explicit_return);

    if !has_explicit {
      // Assignments are statements — return unit, not
      // the assignment result.
      let return_value = if had_compound || had_assign {
        None
      } else {
        self.sir_values.last().copied().filter(|v| v.0 != u32::MAX)
      };

      let return_ty_actual = if had_compound || had_assign {
        return_ty
      } else {
        self.ty_stack.last().copied().unwrap_or(return_ty)
      };

      self.emit_return_drops();

      self.sir.emit(Insn::Return {
        value: return_value,
        ty_id: return_ty_actual,
      });

      // Inline `=> expr` closures default `return_ty` to
      // `unit` and never get an annotation update — but the
      // body's expression is the real return. Promote here
      // so downstream consumers (notably `.map` lowering,
      // which reads `func.return_ty` to size `[]U`) see the
      // concrete type. Backed by `fun_by_name` so the
      // FunDef record we just pushed at line 6051 is
      // updated in place.
      if !had_compound
        && !had_assign
        && return_ty_actual != return_ty
        && let Some(idx) = self.fun_by_name.get(closure_name)
        && let Some(fd) = self.fun_at_mut(idx)
      {
        fd.return_ty = return_ty_actual;
        return_ty = return_ty_actual;
      }
    }

    // -- 11. Tear down ---------------------------------------

    self.active_closure_captures = saved_captures;

    self.pop_scope(); // Body scope.
    self.pop_scope(); // Param scope.

    // Discard any compile-time value the deferred body's lowering wrote
    // to an enclosing mutable (see the snapshot above) — its real write
    // happens at runtime, not here.
    for (idx, value_id) in &outer_mut_values {
      if let Some(local) = self.locals.get_mut(*idx) {
        local.value_id = *value_id;
      }
    }

    // Move closure SIR to deferred buffer + restore outer SIR.
    let closure_sir = std::mem::replace(&mut self.sir, outer_sir);

    self.sir.next_value_id = closure_sir.next_value_id;
    self.sir.next_label_id = closure_sir.next_label_id;
    self.deferred_closures.extend(closure_sir.instructions);
    self
      .deferred_closure_node_idxs
      .extend(closure_sir.node_idxs);

    self.current_function = outer_function;
    self.skip_until = saved_skip;
    self.pending_decl = outer_pending_decl;

    // Restore outer stacks.
    self.value_stack = outer_value_stack;
    self.ty_stack = outer_ty_stack;
    self.sir_values = outer_sir_values;

    // -- 12. Push closure value onto outer stack -------------

    // Build Ty::Fun for the user-visible params (not captures).
    let user_param_tys = params.iter().map(|(_, ty)| *ty).collect::<Vec<_>>();

    let fun_ty_id = self
      .ty_checker
      .ty_table
      .intern_fun(user_param_tys, return_ty);

    let closure_ty = self.ty_checker.intern_ty(Ty::Fun(fun_ty_id));

    // By-copy semantics: each capture holds the value its
    // variable has when the closure is created.
    let capture_infos = captures
      .iter()
      .map(|(name, _, is_mutable)| CaptureInfo {
        name: *name,
        sir_value: self.emit_capture_source(*name),
        is_mutable: *is_mutable,
      })
      .collect::<Vec<_>>();

    let is_capturing = !capture_infos.is_empty();

    // Snapshot before `capture_infos` is moved into the `ClosureValue`.
    let capture_sirs: Vec<ValueId> =
      capture_infos.iter().map(|c| c.sir_value).collect();

    let closure_val = self.values.store_closure(ClosureValue {
      fun_name: closure_name,
      captures: capture_infos,
    });

    // A capturing closure is a first-class boxed value (tagged
    // pointer to `{ code_ptr, cap_0, … }`); a non-capturing one
    // stays a bare code pointer.
    let closure_sir = if is_capturing {
      self.emit_make_closure(closure_name, capture_sirs)
    } else {
      self.emit_fn_addr(closure_name)
    };

    self.value_stack.push(closure_val);
    self.ty_stack.push(closure_ty);
    self.sir_values.push(closure_sir);

    // Skip past the closure tokens in the main loop,
    // but not the trailing Semicolon — it belongs to the
    // enclosing `imu`/`mut` declaration.
    let skip_end = if end_idx > 0
      && self
        .tree
        .nodes
        .get(end_idx - 1)
        .is_some_and(|n| n.token == Token::Semicolon)
    {
      end_idx - 1
    } else {
      end_idx
    };

    self.skip_until = skip_end;
  }

  /// The SIR value a closure copies into its environment for the
  /// captured variable `name`, read in the enclosing function.
  ///
  /// A parameter has no cached SIR value, and the cached value of a
  /// `mut` local is the last store in source order, which a branch
  /// or a loop may not have run. Both are loaded at the point the
  /// closure is created. An immutable local reuses its definition.
  fn emit_capture_source(&mut self, name: Symbol) -> ValueId {
    let Some(local) = self.lookup_local(name) else {
      return ValueId(u32::MAX);
    };

    let ty_id = local.ty_id;
    let is_param = local.local_kind == LocalKind::Parameter;
    let is_mut = local.mutability == Mutability::Yes;
    let cached = local.sir_value;

    let src =
      if let Some(&capture_idx) = self.active_closure_captures.get(&name) {
        if !is_mut {
          return cached.unwrap_or(ValueId(u32::MAX));
        }

        LoadSource::Capture(capture_idx)
      } else if is_param {
        let Some(param_idx) = self.current_function.as_ref().and_then(|ctx| {
          self
            .find_fun(ctx.name)
            .and_then(|f| f.params.iter().position(|(n, _)| *n == name))
        }) else {
          return ValueId(u32::MAX);
        };

        LoadSource::Param(param_idx as u32)
      } else if is_mut && self.current_function.is_some() {
        LoadSource::Local(name)
      } else {
        return cached.unwrap_or(ValueId(u32::MAX));
      };

    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    self.sir.emit(Insn::Load { dst, src, ty_id })
  }

  /// Finds the span of the return type token after `->`.
  fn find_return_type_span(&self, start: usize, end: usize) -> Option<Span> {
    let mut found_arrow = false;

    for i in start..end {
      let tok = self.tree.nodes[i].token;

      if tok == Token::Arrow {
        found_arrow = true;
      } else if found_arrow && (tok.is_ty() || tok == Token::Ident) {
        return Some(self.tree.spans[i]);
      }
    }

    None
  }

  /// Source span of an item's introducer keyword (`fun` /
  /// `ffi` / `struct` / …) at parse-tree index `start_idx`.
  /// The three `execute_*` entry points carry this span into
  /// the emitted `FunDef` so DCE, unused-fn warnings, and
  /// rationale notes anchor at the user's declaration.
  #[inline]
  fn introducer_span(&self, start_idx: usize) -> Span {
    self.tree.span(start_idx as u32)
  }

  /// Returns the abstract-bound list for each entry in
  /// `self.type_params`, in the same order. Empty inner vec
  /// when a `$T` has no bound. Used at every FunDef-build
  /// site to populate `type_param_bounds` parallel to the
  /// `type_params: Vec<TyId>` field.
  fn collect_type_param_bounds(&self) -> Vec<Vec<Symbol>> {
    self
      .type_params
      .iter()
      .map(|(name, _)| {
        self.type_constraints.get(name).cloned().unwrap_or_default()
      })
      .collect()
  }

  fn execute_fun(&mut self, start_idx: usize, _end_idx: usize) {
    // Parse the function signature and set it as pending
    // The actual FunDef will be emitted when we hit LBrace

    let fun_span = self.introducer_span(start_idx);

    // Reset the implicit-mono counter so each function's
    // synthetic `$__T<n>` names start at 0. Cross-function
    // uniqueness is provided by the
    // `<pack>__<fn>__$__T<n>` prefix below.
    self.implicit_param_counter = 0;

    let name = self
      .tree
      .nodes
      .get(start_idx + 1)
      .filter(|node| matches!(node.token, Token::Ident))
      .and_then(|_| self.node_value(start_idx + 1))
      .and_then(|val| match val {
        NodeValue::Symbol(sym) => Some(sym),
        _ => None,
      });

    if name.is_none() {
      return;
    }

    // Remember the name identifier's span (the primary caret
    // for a missing return) and clear any stale return-type
    // span from an outer function.
    self.pending_fn_name_span = self.tree.spans[start_idx + 1];
    self.pending_fn_return_ty_span = Span::ZERO;

    // Mangle name in apply / pack context:
    //   `apply Type { fun m }`         → `Type::m`
    //   `pack p { fun h }`             → `p::h`
    //   `pack p { pack q { fun h } }`  → `p::q::h`
    //   `apply T { fun m }` inside a pack → `p::T::m`
    //
    // A nested function — one declared inside another
    // function's body, so `current_function` is already set —
    // is a local helper, not a method or pack member. Call
    // sites reference it by its bare name, so mangling it to
    // `Type::inner` would make a sibling's `inner()` fail to
    // resolve (`has_fun` keys on the bare symbol → E0301).
    // Keep nested functions bare in every context, matching
    // how they already behave at top level.
    let raw_name = name.unwrap();

    self.checker.check_binding_name(
      self.interner.get(raw_name),
      self.pending_fn_name_span,
      self.current_file_id,
    );

    let is_nested = self.current_function.is_some();
    let name = if !is_nested
      && (self.apply_context.is_some() || !self.pack_context.is_empty())
    {
      let mut parts: Vec<String> = self
        .pack_context
        .iter()
        .map(|(s, _)| self.interner.get(*s).to_owned())
        .collect();

      if let Some(type_name) = self.apply_context {
        parts.push(self.interner.get(type_name).to_owned());
      }

      parts.push(self.interner.get(raw_name).to_owned());

      self.interner.intern(&parts.join("::"))
    } else {
      raw_name
    };

    // Parse parameters: (name, type, mutability).
    let mut params: Vec<(Symbol, TyId, Mutability)> = Vec::new();
    // Receiver mode, set when the `self` param is seen below.
    let mut self_kind = SelfKind::None;
    let mut return_ty = self.ty_checker.unit_type();
    let mut return_type_args: Vec<TyId> = Vec::new();
    let mut idx = start_idx + 2; // Skip Fun and name

    // Parse optional type parameters: <$T, $A>.
    // Creates fresh inference vars for each.
    // Preserve apply-level type params so $T from
    // `apply Pair<$T>` is available inside methods.
    let outer_type_params = std::mem::take(&mut self.type_params);

    if idx < _end_idx && self.tree.nodes[idx].token == Token::LAngle {
      idx += 1; // skip <

      while idx < _end_idx {
        let tok = self.tree.nodes[idx].token;

        if tok == Token::RAngle {
          idx += 1;

          break;
        }

        if tok == Token::Dollar && idx + 1 < _end_idx {
          idx += 1; // skip $

          if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
            let var = self.ty_checker.fresh_var();

            self.type_params.push((sym, var));

            self.checker.check_type_name(
              self.interner.get(sym),
              self.tree.spans[idx],
              self.current_file_id,
            );

            // Parse bound(s): `$T: Abstract` or
            // `$T: Eq + Show + Ord`. Loops `+`-separated
            // idents so multi-bound is accepted by the same
            // path as single-bound — the call-site check
            // requires every listed abstract to have an
            // `apply <Abstract> for <ConcreteType>` impl.
            if idx + 2 < _end_idx
              && self.tree.nodes[idx + 1].token == Token::Colon
              && self.tree.nodes[idx + 2].token == Token::Ident
            {
              let mut bounds: Vec<Symbol> = Vec::new();
              let mut probe = idx + 2;

              loop {
                if probe >= _end_idx
                  || self.tree.nodes[probe].token != Token::Ident
                {
                  break;
                }

                if let Some(NodeValue::Symbol(abs)) = self.node_value(probe) {
                  bounds.push(abs);
                }

                // Continue only if `+ Ident` follows.
                if probe + 2 < _end_idx
                  && self.tree.nodes[probe + 1].token == Token::Plus
                  && self.tree.nodes[probe + 2].token == Token::Ident
                {
                  probe += 2;
                } else {
                  break;
                }
              }

              if !bounds.is_empty() {
                self.type_constraints.insert(sym, bounds);
              }

              idx = probe; // resume at the last consumed Ident.
            }
          }
        }

        idx += 1;
      }
    }

    // Remember whether THIS function declared its own
    // `$T` — distinct from apply-level / outer-scope leaks
    // (e.g. a generic struct earlier in the source pushes
    // its `$T` onto `self.type_params` and `main`'s outer
    // scope still sees them). Only a function that owns
    // type parameters counts as "generic" for the
    // body-skip check below.
    let fn_had_type_params = !self.type_params.is_empty();

    // Re-introduce apply-level params (`$T` from
    // `apply Foo<$T> { ... }`) so method bodies can
    // reference them alongside any method-level
    // parameters (`fun map<$U>(...)`). Apply-level
    // entries come FIRST so the resulting `func.type_params`
    // is ordered `[apply_$T, method_$U]` — the mono
    // pipeline reads them positionally and the
    // receiver's concrete element type lands at index 0
    // (the apply-level `$T`).
    //
    // `outer_type_params` is cloned (not moved) so the
    // outer-pass / main-pass exit paths below can restore
    // `self.type_params` to JUST the apply-level set —
    // sibling methods within the same apply block must
    // see the same `$T` we entered with, not the merged
    // `[$T, $U]` from a prior method.
    let mut merged = outer_type_params.clone();

    merged.extend(std::mem::take(&mut self.type_params));
    self.type_params = merged;

    // Skip past LParen
    if idx < _end_idx && self.tree.nodes[idx].token == Token::LParen {
      idx += 1;

      // Parse parameters until we hit RParen
      while idx < _end_idx {
        // Receiver/param modifier: `mut`, `imu`, or `own`.
        // `mut` writes; `imu` reads (the default); `own`
        // consumes — meaningful only on `self` (A1).
        let modifier = self.tree.nodes[idx].token;
        let is_modifier =
          matches!(modifier, Token::Mut | Token::Imu | Token::Own);

        if is_modifier {
          idx += 1;
        }

        let is_mut = modifier == Token::Mut;
        let token = self.tree.nodes[idx].token;

        match token {
          Token::RParen => {
            idx += 1;

            break;
          }
          Token::SelfLower => {
            // `self` param in apply context — type is
            // the applied type. `resolve_ty_symbol`
            // (not `resolve_ty_name`) so primitive applies
            // (`apply char { fun … (self) … }`) resolve
            // `self: char` via the interner-string table;
            // structs/enums fall through to `resolve_ty_name`
            // internally.
            if let Some(type_name) = self.apply_context {
              let self_sym = zo_interner::Symbol::SELF_LOWER;
              let self_ty = self
                .resolve_apply_self_ty(type_name)
                .unwrap_or_else(|| self.ty_checker.unit_type());

              self_kind = match modifier {
                Token::Own => SelfKind::Consume,
                Token::Mut => SelfKind::Write,
                _ => SelfKind::Read,
              };

              // `own self` is owned by the callee, so its
              // body may mutate it (builder patterns); `mut
              // self` is a write-borrow. Both bind mutably.
              let mutability = if matches!(modifier, Token::Mut | Token::Own) {
                Mutability::Yes
              } else {
                Mutability::No
              };

              params.push((self_sym, self_ty, mutability));
            }

            idx += 1;

            if idx < _end_idx && self.tree.nodes[idx].token == Token::Comma {
              idx += 1;
            }
          }
          Token::Ident => {
            // Get parameter name
            if let Some(NodeValue::Symbol(param_name)) = self.node_value(idx) {
              self.checker.check_binding_name(
                self.interner.get(param_name),
                self.tree.spans[idx],
                self.current_file_id,
              );

              idx += 1;

              // Next should be the type (no colon token).
              // For `$T`, skip Dollar + Ident (2 tokens).
              // For `[]type`, skip LBracket + RBracket + type.
              if idx < _end_idx
                && let Some((mut param_ty, mut next)) =
                  self.resolve_param_or_return_ty(idx, _end_idx)
              {
                // Concurrency built-ins (`Tx<T>`, `Rx<T>`,
                // `Task<T>`) — for these single-token types,
                // pin the inference var to the `<ArgTy>`
                // tokens that follow. `bind_concurrency_generic`
                // walks past `<` / arg / `>` when matched and
                // is a no-op for non-concurrency types. Only
                // single-token types can carry this trailing
                // generic — compound shapes (`[]T`, tuples,
                // `Fn(…)`) own their type-args.
                let single_token = next == idx + 1;

                if single_token {
                  let mut probe = idx;

                  self.bind_concurrency_generic(&mut probe, _end_idx, param_ty);

                  if probe > idx {
                    // `<ArgTy>` consumed; probe sits on `>`.
                    next = probe + 1;
                  } else if next + 1 < _end_idx
                    && self.tree.nodes[next + 1].token == Token::Lt
                    && matches!(
                      self.tree.nodes[next].token,
                      t if t.is_ty()
                        || t == Token::Ident
                        || t == Token::SelfUpper
                    )
                  {
                    // Single-arg generic parameter type. The
                    // postfix tree lays it out as `base arg
                    // Lt Gt`, so `next` is the type arg and
                    // the trailing `Lt` marks it — a
                    // non-generic param has no such marker, so
                    // a following parameter's name is never
                    // mistaken for an arg.
                    //
                    // Route by the base's kind: a generic
                    // struct (`Vec<Point>`) records its
                    // element in `local_struct_type_args`
                    // (read by collection methods, so
                    // `xs.get(i)` types as `Option<Point>`); a
                    // generic enum (`Option<str>`) records its
                    // payload in `var_return_type_args` (read
                    // by `match`).
                    let arg_ty = self.resolve_type_token(next);

                    if matches!(
                      self.ty_checker.kind_of(param_ty),
                      Ty::Struct(_)
                    ) {
                      let elem = self.ty_checker.resolve_id(arg_ty);

                      self
                        .local_struct_type_args
                        .insert(param_name.as_u32(), vec![elem]);
                    } else {
                      let ty = self.ty_checker.resolve_ty(arg_ty);

                      self
                        .var_return_type_args
                        .insert(param_name.as_u32(), vec![ty]);
                    }

                    next += 1;
                  }
                }

                // Implicit-mono lowering: when the param's
                // type resolved to an abstract
                // (`item: Eq`), mint a synthetic
                // `<pack>__<fn>__$__T<n>` type-parameter,
                // record the abstract as its bound, replace
                // the param's TyId with the fresh inference
                // var. Each `item: Eq` position gets its
                // own `$__T` (matches Rust's `impl Eq`
                // semantics — distinct concrete types
                // accepted across positions). The pack +
                // fn prefix guarantees cross-module
                // uniqueness in the session-shared
                // interner.
                if let Ty::Abstract(abs_sym) = self.ty_checker.kind_of(param_ty)
                {
                  let n = self.implicit_param_counter;
                  self.implicit_param_counter += 1;

                  let pack_str = self
                    .top_pack
                    .map(|p| self.interner.get(p).to_owned())
                    .unwrap_or_else(|| "_".to_string());
                  let fn_str = self.interner.get(name).to_owned();
                  let synth_name = self
                    .interner
                    .intern(&format!("{pack_str}__{fn_str}__$__T{n}"));

                  let fresh = self.ty_checker.fresh_var();

                  self.type_params.push((synth_name, fresh));
                  self.type_constraints.insert(synth_name, vec![abs_sym]);

                  param_ty = fresh;
                }

                let mutability = if is_mut {
                  Mutability::Yes
                } else {
                  Mutability::No
                };

                params.push((param_name, param_ty, mutability));

                idx = next;

                // Skip comma if present
                if idx < _end_idx && self.tree.nodes[idx].token == Token::Comma
                {
                  idx += 1;
                }
              }
            } else {
              idx += 1;
            }
          }
          _ => idx += 1,
        }
      }
    }

    // Look for return type
    while idx < _end_idx {
      match self.tree.nodes[idx].token {
        Token::Arrow => {
          if idx + 1 < _end_idx {
            idx += 1;

            if let Some((ty, next)) =
              self.resolve_param_or_return_ty(idx, _end_idx)
            {
              return_ty = ty;
              // Remember the return-type annotation's span —
              // the secondary caret for a missing return.
              self.pending_fn_return_ty_span = self.tree.spans[idx];
              // Compound types (`[]T`, `(T1, T2)`, `Fn(…)`)
              // own their type-args; only single-token names
              // can carry a trailing `<…>` generic-args list.
              let single_token = next == idx + 1;

              idx = next;

              if single_token {
                // `-> Result<str, int>` etc.
                self.collect_trailing_generic_args(
                  &mut idx,
                  _end_idx,
                  &mut return_type_args,
                );
              }
            }
          }

          break;
        }
        Token::LBrace => break,
        Token::Colon => {
          // `:` after `)` is wrong — user meant `->`.
          let span = self.tree.spans[idx];

          self.report(ErrorKind::ExpectedArrow, span);

          // Recover: treat as `->` so codegen proceeds.
          if idx + 1 < _end_idx {
            idx += 1;
            return_ty = self.resolve_type_token(idx);
          }

          break;
        }
        _ => idx += 1,
      }
    }

    // Skip signature tokens in the main loop — they've
    // been consumed above.  The LBrace must still be
    // processed (it triggers function body entry).
    let lbrace_idx = (start_idx + 1.._end_idx)
      .find(|&i| self.tree.nodes[i].token == Token::LBrace)
      .unwrap_or(_end_idx);

    self.skip_until = lbrace_idx;

    // Set the function as pending — processed when we hit
    // LBrace. Methods inside `apply Abstract for Type` are
    // forced public regardless of the lexical `pub`
    // keyword: an abstract impl IS its public contract,
    // and the method symbols ride the cross-module export
    // channel so the importing module's `==` / `Show`
    // dispatcher can link against them. Mirrors Rust /
    // C# / Java visibility rules — you can't satisfy a
    // public abstract with a private method.
    let pubness = if self.is_pub(start_idx) || self.apply_abstract_for.is_some()
    {
      Pubness::Yes
    } else {
      Pubness::No
    };

    let is_test = self.is_test(start_idx);

    if is_test {
      if !params.is_empty() {
        self.report(
          ErrorKind::TestFnMustBeParameterless,
          self.tree.span(start_idx as u32),
        );
      }

      let unit_type = self.ty_checker.unit_type();

      if return_ty != unit_type {
        self.report(
          ErrorKind::TestFnMustReturnUnit,
          self.tree.span(start_idx as u32),
        );
      }
    }

    // Track if user explicitly wrote `-> Type`.
    let unit_ty = self.ty_checker.unit_type();
    self.pending_fn_has_return_annotation = return_ty != unit_ty;

    // FunDef stores (name, ty) — strip mutability.
    let sir_params =
      params.iter().map(|(n, t, _)| (*n, *t)).collect::<Vec<_>>();

    // Signature-only pre-scan path. Registers the FunDef so
    // forward references (mutual recursion, out-of-order
    // calls) resolve correctly during the main pass, then
    // returns before any body-level state is touched. The
    // main pass replays `execute_fun` for the same node and
    // `push_or_replace_fun` upserts the entry with real
    // `body_start`. Diagnostics (e.g. `main() must return
    // unit`) are left to the main pass so they fire exactly
    // once.
    if self.prescan_only {
      self.push_or_replace_fun(FunDef {
        name,
        params: sir_params,
        return_ty,
        body_start: 0,
        kind: FunctionKind::UserDefined,
        pubness,
        type_params: self.type_params.iter().map(|(_, ty)| *ty).collect(),
        type_param_bounds: self.collect_type_param_bounds(),
        bare_fn_param_mask: 0,
        return_type_args: return_type_args
          .iter()
          .map(|t| self.ty_checker.resolve_ty(*t))
          .collect(),
        self_kind,
        owning_pack: self.top_pack,
        span: fun_span,
        is_test,
      });

      // Drop any type_params minted during this signature
      // parse — the real main-pass `execute_fun` will re-mint
      // them. Leaving them in would leak `$T` into unrelated
      // top-level items processed by the prescan walker.
      if fn_had_type_params {
        self.type_params.clear();
      }

      return;
    }

    // main() must return unit — no other return type.
    if self.interner.get(name) == "main" && return_ty != unit_ty {
      // Point the span at the return type token (after ->).
      let span = self
        .find_return_type_span(start_idx, _end_idx)
        .unwrap_or(self.tree.spans[start_idx]);

      self.report(ErrorKind::InvalidReturnType, span);

      return_ty = unit_ty;
    }

    let is_generic_outer_pass =
      fn_had_type_params && self.mono_name_override.is_none();

    // Compute the tree-index boundary that sits one past
    // this function's matching `}` — i.e. the first index
    // the main loop should resume at after skipping the
    // whole function. The caller's `children_end` is the
    // end of the Fun node's child span and on some parser
    // paths that span reaches far beyond the function's
    // own block (e.g. top-level siblings share a child
    // range), so we explicitly walk from the body's
    // `LBrace` with a depth counter to find the matching
    // `RBrace`. This boundary is used both for the
    // generic-outer-pass skip AND as the tree range
    // recorded for the re-execution pass.
    let end_of_block = {
      let lbrace_idx = (start_idx + 1.._end_idx)
        .find(|&i| self.tree.nodes[i].token == Token::LBrace);

      if let Some(lb) = lbrace_idx {
        let mut depth = 1i32;
        let mut j = lb + 1;

        while j < self.tree.nodes.len() && depth > 0 {
          match self.tree.nodes[j].token {
            Token::LBrace => depth += 1,
            Token::RBrace => depth -= 1,
            _ => {}
          }

          if depth == 0 {
            break;
          }

          j += 1;
        }

        // `j` is the matching RBrace; advance past it so
        // the main loop resumes at the next sibling.
        j + 1
      } else {
        _end_idx
      }
    };

    // Record the tree range of every user function so the
    // instantiation pass can re-execute the body per
    // substitution — generic-type mono needs this for `$T`
    // resolution, closure-param mono needs it for binding
    // Fn-typed params to concrete closures. Keyed by the
    // resolved (apply-mangled) name; skipped when the
    // re-execution pass itself is running (mono override
    // points at the mangled symbol for the instantiation
    // we're emitting).
    if self.mono_name_override.is_none() {
      let range = (start_idx as u32, end_of_block as u32);

      self.generic_tree_ranges.insert(name, range);

      // PLAN_CROSS_MODULE_GENERICS phase 1: alongside the
      // tree-range entry an importer would never see (it's
      // an index into THIS executor's tree), keep an
      // ExportedGenericBody snapshot the importer can splice
      // into its own tree.
      //
      // Gate on:
      //   1. `pub` — non-pub generics can't be called across
      //      the module boundary anyway, and stripping them
      //      keeps the cross-module wire smaller.
      //   2. enclosing apply block carries declared type
      //      params (`apply_type_params[apply_context]`
      //      non-empty). Bare `self.type_params.is_empty()`
      //      misfires on `apply []int { fun sum }` because
      //      the parser leaks the previous block's `$T` into
      //      `self.type_params` — testing the apply-level
      //      param list instead picks out exactly the
      //      methods whose body actually references a `$T`
      //      that needs cross-module substitution.
      let apply_has_type_params = self
        .apply_context
        .and_then(|ctx| self.apply_type_params.get(&ctx))
        .is_some_and(|v| !v.is_empty());

      if pubness == Pubness::Yes && apply_has_type_params {
        let range_start = start_idx as u32;
        let range_end = end_of_block as u32;

        if let Some(slice) = self.export_tree_slice(range_start, range_end) {
          let type_params: Vec<Symbol> =
            self.type_params.iter().map(|(sym, _)| *sym).collect();

          // The apply context drives `apply_type_params`
          // lookups at re-exec. Free generics (no
          // `apply <T> { ... }` wrapper) record the
          // function symbol itself — re-exec still finds
          // `type_params` via the FunDef path.
          let apply_context_sym = self.apply_context.unwrap_or(name);

          self.recorded_generic_bodies.push(ExportedGenericBody {
            name,
            slice,
            type_params,
            apply_context: apply_context_sym,
          });
        }
      }
    }

    // Skip body execution for a generic's outer pass. The
    // generic has no callers by its original name — every
    // call site routes through a mangled instantiation — so
    // emitting the generic body's SIR is redundant. Register
    // the FunDef in `self.funs` so call resolution can
    // enumerate `type_params` to build substitutions, then
    // skip past the closing `}` so the outer loop never
    // enters the body. The re-execution pass replays the
    // tree range per instantiation to produce the real
    // concrete bodies.
    if is_generic_outer_pass {
      self.push_or_replace_fun(FunDef {
        name,
        params: sir_params,
        return_ty,
        body_start: 0,
        kind: FunctionKind::UserDefined,
        pubness,
        type_params: self.type_params.iter().map(|(_, ty)| *ty).collect(),
        type_param_bounds: self.collect_type_param_bounds(),
        bare_fn_param_mask: 0,
        return_type_args: return_type_args
          .iter()
          .map(|t| self.ty_checker.resolve_ty(*t))
          .collect(),
        self_kind,
        owning_pack: self.top_pack,
        span: fun_span,
        is_test,
      });

      // Restore outer type_params scope (signature parse
      // mutated it; the generic's type_params are scoped
      // to each re-execution, not to the outer pass).
      // Restore the apply-level slice so sibling methods
      // in the same `apply Foo<$T> { ... }` block still
      // see `$T` — a plain `.clear()` would wipe it and
      // break the next method's signature resolution.
      self.type_params = outer_type_params;
      self.skip_until = end_of_block;

      return;
    }

    // When the instantiation pass re-executes a generic, it
    // sets `mono_name_override` before replaying the Fun
    // node; use that instead of the tree's literal name so
    // the emitted FunDef carries the mangled symbol
    // (e.g. `are_equal__Point`).
    let name = self.mono_name_override.take().unwrap_or(name);

    self.pending_function = Some(FunDef {
      name,
      params: sir_params,
      return_ty,
      body_start: 0,
      kind: FunctionKind::UserDefined,
      pubness,
      type_params: self.type_params.iter().map(|(_, ty)| *ty).collect(),
      type_param_bounds: self.collect_type_param_bounds(),
      bare_fn_param_mask: 0,
      return_type_args: return_type_args
        .iter()
        .map(|t| self.ty_checker.resolve_ty(*t))
        .collect(),
      self_kind,
      owning_pack: self.top_pack,
      span: fun_span,
      is_test,
    });

    // Push a scope for the function parameters
    self.push_scope();

    // Add parameters as local variables.
    for (i, (param_name, param_ty, mutability)) in params.iter().enumerate() {
      let value_id = self.values.store_runtime(i as u32);

      self.push_local(Local {
        name: *param_name,
        ty_id: *param_ty,
        value_id,
        pubness: Pubness::No,
        mutability: *mutability,
        sir_value: None,
        local_kind: LocalKind::Parameter,
        auto_drop: AutoDrop::No,
        owning_pack: None,
        span: Span::ZERO,
      });

      if let Some(frame) = self.scope_stack.last_mut() {
        frame.count += 1;
      }
    }
  }

  /// Begin a variable declaration (Imu/Val/Mut).
  ///
  /// Instead of processing children immediately, we defer to
  /// [`finalize_pending_decl`] at the Semicolon. This lets
  /// the main loop process children (especially the init
  /// expression) so the init value is on the stacks.
  fn begin_decl(
    &mut self,
    idx: usize,
    header: &NodeHeader,
    is_mutable: bool,
    is_constant: bool,
  ) {
    let children_end = (header.child_start + header.child_count()) as usize;

    // Check if this is a template assignment.
    let has_template = ((idx + 1)..children_end)
      .any(|i| matches!(self.tree.nodes[i].token, Token::TemplateAssign));

    if has_template {
      // Template declarations still use the old path.
      if is_mutable {
        self.execute_mut(idx, children_end);
      } else {
        self.execute_imu(idx, children_end);
      }
      self.skip_until = children_end;
      return;
    }

    // Destructuring patterns: tuple `imu (a, b, c) := …`,
    // struct `imu { x, y, z } := …`, or array
    // `imu [a, b, c] := …`. The pattern names are bound to
    // the rhs's matching elements at finalize time — tuple
    // by index, struct by field name (resolved from the
    // rhs's struct type), array by ordered index. The
    // walk skips past the closing delimiter and any
    // `=` / `:=` so the main loop only sees the rhs
    // init expression.
    let is_pattern = !is_constant
      && idx + 1 < children_end
      && matches!(
        self.tree.nodes[idx + 1].token,
        Token::LParen | Token::LBrace | Token::LBracket
      );

    if is_pattern {
      let opener = self.tree.nodes[idx + 1].token;
      let closer = match opener {
        Token::LParen => Token::RParen,
        Token::LBrace => Token::RBrace,
        Token::LBracket => Token::RBracket,
        _ => Token::RParen, // unreachable per `is_pattern`
      };

      let mut names: Vec<Symbol> = Vec::new();
      let mut i = idx + 2;

      while i < children_end {
        let tok = self.tree.nodes[i].token;

        if tok == closer {
          i += 1;
          break;
        }

        if tok == Token::Ident
          && let Some(NodeValue::Symbol(sym)) = self.node_value(i)
        {
          // A struct pattern's names reference the struct's
          // fields (already checked at the declaration), so
          // warning here would report the same field twice.
          // Tuple/array patterns mint fresh bindings — check.
          if opener != Token::LBrace {
            self.checker.check_binding_name(
              self.interner.get(sym),
              self.tree.spans[i],
              self.current_file_id,
            );
          }

          names.push(sym);
        }

        i += 1;
      }

      // Optional type annotation: `imu (a, b): (T1, T2) = …`
      // or `imu { x, y }: Point = …`. Resolved for
      // checking but not currently unified with the rhs;
      // pattern destructuring infers types from the rhs.
      let mut annotated_ty: Option<TyId> = None;

      if i < children_end && self.tree.nodes[i].token == Token::Colon {
        i += 1;

        if let Some((ty, next)) =
          self.resolve_param_or_return_ty(i, children_end)
        {
          annotated_ty = Some(ty);
          i = next;
        }
      }

      if i < children_end
        && matches!(self.tree.nodes[i].token, Token::Eq | Token::ColonEq)
      {
        // `=` requires a type annotation (`: T =`).
        // Without one, use `:=` for inference. Mirrors
        // the same rule on the single-ident path so all
        // three pattern forms (tuple / struct / array)
        // stay consistent with `imu name = …`.
        if self.tree.nodes[i].token == Token::Eq && annotated_ty.is_none() {
          let span = self.tree.spans[i];

          self.report(ErrorKind::ExpectedTypeAnnotation, span);
        }

        i += 1;
      }

      let pubness = if self.is_pub(idx) {
        Pubness::Yes
      } else {
        Pubness::No
      };

      self.pending_decl = Some(PendingDecl {
        name: Symbol(0),
        is_mutable,
        is_constant: false,
        pubness,
        annotated_ty,
        span: self.tree.spans[idx],
        init_start_idx: self.sir.instructions.len(),
        tuple_pattern: Some(names),
      });

      self.expected_ty_stack.push(None);
      self.skip_until = i;

      return;
    }

    // Extract variable name from tree (first Ident child).
    let name = self
      .tree
      .nodes
      .get(idx + 1)
      .filter(|n| matches!(n.token, Token::Ident))
      .and_then(|_| self.node_value(idx + 1))
      .and_then(|val| match val {
        NodeValue::Symbol(sym) => Some(sym),
        _ => None,
      });

    if let Some(name) = name {
      if is_constant {
        self.checker.check_constant_name(
          self.interner.get(name),
          self.tree.spans[idx + 1],
          self.current_file_id,
        );
      } else {
        self.checker.check_binding_name(
          self.interner.get(name),
          self.tree.spans[idx + 1],
          self.current_file_id,
        );
      }

      let pubness = if self.is_pub(idx) {
        Pubness::Yes
      } else {
        Pubness::No
      };

      // Parse optional type annotation between name
      // and = / :=. Scan: Ident, [Colon, Type], Eq.
      let mut annotated_ty = None;
      let mut skip_to = idx + 2; // skip Imu + name

      let mut has_colon = false;

      let mut i = idx + 2;

      while i < children_end {
        let tok = self.tree.nodes[i].token;

        if tok == Token::Colon {
          has_colon = true;
        }

        if tok == Token::ColonEq {
          // val forbids `:=` — requires explicit type.
          if is_constant {
            let span = self.tree.spans[i];

            self.report(ErrorKind::ValRequiresTypeAnnotation, span);

            self.skip_until = children_end;

            return;
          }

          skip_to = i + 1;

          break;
        }

        if tok == Token::Eq {
          // `=` requires a type annotation (`: Type =`).
          // Without `:`, use `:=` for inference.
          if !has_colon && annotated_ty.is_none() {
            let span = self.tree.spans[i];

            self.report(ErrorKind::ExpectedTypeAnnotation, span);
          }

          skip_to = i + 1;

          break;
        }

        // Tuple type annotation: (int, float, str).
        if tok == Token::LParen && annotated_ty.is_none() {
          let (ty_id, skip) = self.resolve_tuple_type(i);
          annotated_ty = Some(ty_id);
          i = skip;

          continue;
        }

        // Array type annotation: []type, [N]type, [N][M]type.
        if tok == Token::LBracket
          && annotated_ty.is_none()
          && let Some((ty, next)) = self.resolve_array_type(i, children_end)
        {
          annotated_ty = Some(ty);
          i = next;
          skip_to = i;
          continue;
        }

        // Function type annotation: Fn(T1, T2) -> R.
        if tok == Token::FnType && annotated_ty.is_none() {
          let (ty_id, skip) = self.resolve_fn_type(i);
          annotated_ty = Some(ty_id);
          i = skip;

          continue;
        }

        // Type token after the colon.
        if tok.is_ty() && annotated_ty.is_none() {
          annotated_ty = Some(self.resolve_type_token(i));
        }

        // `any <Abstract>` — the parser emitted a single
        // `Token::Any` node carrying the abstract's
        // symbol as its value (parser-side bake; zero
        // executor-side lookahead). Lower to `Ty::Dyn(_)`
        // when the symbol resolves to a registered
        // abstract; otherwise the bake was invalid and
        // we silently leave `annotated_ty` unset so the
        // generic error path catches it.
        if tok == Token::Any
          && annotated_ty.is_none()
          && let Some(NodeValue::Symbol(abs_sym)) = self.node_value(i)
        {
          annotated_ty = self.ty_checker.resolve_dyn_ty(abs_sym);
        }

        // Struct / enum / concurrency-builtin name as
        // type annotation. `resolve_ty_symbol` covers
        // built-in aliases (`int`, `str`) AND the
        // concurrency builtins (`Task<T>`, `Tx<T>`,
        // `Rx<T>`); the latter carry a fresh inference
        // variable that `bind_concurrency_generic`
        // pins to the `<ArgTy>` immediately following.
        if tok == Token::Ident
          && annotated_ty.is_none()
          && let Some(NodeValue::Symbol(sym)) = self.node_value(i)
        {
          let resolved = self.ty_checker.resolve_ty_symbol(sym, self.interner);

          if let Some(base) = resolved {
            let mut cursor = i;

            self.bind_concurrency_generic(&mut cursor, children_end, base);

            // For multi-generic-arg structs (`HashMap<K, V>`,
            // `Vec<T>`, `HashSet<K>`), the parse tree
            // linearizes the type-name's children in
            // postorder — so the args (`IntType`, etc.)
            // can appear *before* the `Lt` marker, not
            // strictly between `Lt` and `Gt`. Walk the
            // window between cursor and `children_end`
            // looking for any `Lt`/`Gt` pair and collect
            // every type-resolvable token in that range.
            // Codegen for `HashMap::new` / `Vec::new` /
            // `HashSet::new` reads this stash to derive
            // `key_kind` / element-size / value-size at
            // call emit time — the type system itself
            // uses one `TyId` per struct definition (no
            // per-instance ids), so this side-channel
            // carries the args.
            let mut lt_pos: Option<usize> = None;
            let mut gt_pos: Option<usize> = None;

            for (j, node) in self.tree.nodes_in((cursor + 1)..children_end) {
              let t = node.token;

              if t == Token::Lt && lt_pos.is_none() {
                lt_pos = Some(j);
              } else if t == Token::Gt && lt_pos.is_some() {
                gt_pos = Some(j);
                break;
              } else if t == Token::Colon
                || t == Token::Eq
                || t == Token::Semicolon
              {
                break;
              }
            }

            let mut gargs: Vec<TyId> = Vec::new();

            if let (Some(lt), Some(gt)) = (lt_pos, gt_pos) {
              let scan_lo = cursor + 1;
              let scan_hi = gt;
              let mut j = scan_lo;

              while j < scan_hi {
                let t = self.tree.nodes[j].token;

                if t == Token::Lt || t == Token::Gt || t == Token::Comma {
                  j += 1;

                  continue;
                }

                // Tuple type-arg: `HashMap<(int, int), V>`.
                // The single-token parser below would
                // unwrap the tuple into its element types
                // and surface a wrong arg count to
                // `collection_new_type_args`.
                if t == Token::LParen {
                  let (ty, next) = self.resolve_tuple_type(j);

                  gargs.push(ty);
                  j = next;

                  continue;
                }

                let is_ident_ty = t == Token::Ident && {
                  if let Some(NodeValue::Symbol(sym)) = self.node_value(j) {
                    self
                      .ty_checker
                      .resolve_ty_symbol(sym, self.interner)
                      .is_some()
                  } else {
                    false
                  }
                };

                if t.is_ty() || is_ident_ty {
                  gargs.push(self.resolve_type_token(j));
                }

                j += 1;
              }

              cursor = gt;
              let _ = lt;
            }

            i = cursor;

            // Generic type alias: substitute the alias body's
            // params with the concrete `<...>` args (or fresh
            // vars when the use site omits them). Returning
            // the raw `base` would leak the alias's shared
            // inference vars into the caller and a second
            // `Pair<str>` after `Pair<int>` would unify
            // `int` against `str`.
            let final_ty = if let Some((params, body)) =
              self.generic_aliases.get(&sym).cloned()
            {
              let mut subst: rustc_hash::FxHashMap<zo_ty::InferVarId, TyId> =
                rustc_hash::FxHashMap::default();

              for (idx_p, p) in params.iter().enumerate() {
                if let Ty::Infer(v) = self.ty_checker.kind_of(*p) {
                  let target = if idx_p < gargs.len() {
                    gargs[idx_p]
                  } else {
                    self.ty_checker.fresh_var()
                  };

                  subst.insert(v, target);
                }
              }

              self.ty_checker.substitute_ty(&body, &subst)
            } else {
              base
            };

            if !gargs.is_empty() {
              self.decl_annotation_args.insert(name.as_u32(), gargs);
            }

            annotated_ty = Some(final_ty);
          }
        }

        skip_to = i + 1;
        i += 1;
      }

      self.pending_decl = Some(PendingDecl {
        name,
        is_mutable,
        is_constant,
        pubness,
        annotated_ty,
        span: self.tree.spans[idx],
        init_start_idx: self.sir.instructions.len(),
        tuple_pattern: None,
      });

      // Steer literal widths in the init expression to the
      // declared type. A `None` annotation still pushes so the
      // paired pop in `finalize_pending_decl` stays balanced;
      // `peek_expected_int_ty` returns `None` for a `None`
      // frame and literals fall back to the default.
      self.expected_ty_stack.push(annotated_ty);

      // Pre-register for recursive closures (letrec).
      // If the init expression is a closure, the body
      // may reference the variable by name. Register a
      // placeholder local so lookup_local succeeds
      // during closure body execution.
      let has_closure =
        (skip_to..children_end).any(|i| self.tree.nodes[i].token == Token::Fn);

      if has_closure {
        let placeholder = self.values.store_runtime(u32::MAX);

        let ty = self.ty_checker.fresh_var();

        self.push_local(Local {
          name,
          ty_id: ty,
          value_id: placeholder,
          pubness,
          mutability: if is_mutable {
            Mutability::Yes
          } else {
            Mutability::No
          },
          sir_value: Some(ValueId(u32::MAX)),
          local_kind: LocalKind::Variable,
          auto_drop: AutoDrop::No,
          owning_pack: None,
          span: self.tree.spans[idx],
        });

        if let Some(frame) = self.scope_stack.last_mut() {
          frame.count += 1;
        }
      }

      self.skip_until = skip_to;
    }
  }

  /// Finalize a pending array element assignment (arr[i] = value;).
  fn finalize_pending_array_assign(&mut self) {
    let (array_sir, index_sir, array_name, span) =
      match self.pending_array_assign.take() {
        Some(a) => a,
        None => return,
      };

    // Pop the RHS value.
    if let (Some(_value), Some(value_ty)) =
      (self.value_stack.pop(), self.ty_stack.pop())
    {
      let value_sir = self.sir_values.pop();

      // Check mutability.
      let is_mutable = self
        .locals
        .iter()
        .rev()
        .find(|l| l.name == array_name)
        .is_some_and(|l| l.mutability == Mutability::Yes);

      if !is_mutable {
        self.report(ErrorKind::ImmutableVariable, span);

        return;
      }

      if let Some(sv) = value_sir {
        self.sir.emit(Insn::ArrayStore {
          array: array_sir,
          index: index_sir,
          value: sv,
          ty_id: value_ty,
          owner: Some(array_name),
        });
      }
    }
  }

  /// Walk a field-access LHS (`a.b.c`) back to its root
  /// variable, so a field assignment checks the root's
  /// mutability rather than an intermediate field.
  ///
  /// @note — `dot_idx` is the outermost `Dot`. In postorder
  /// a receiver subtree ends two tokens back, so a nested
  /// receiver is itself a `Dot` we follow inward until the
  /// leftmost leaf (`Ident` or `self`).
  fn field_assign_root(&self, dot_idx: usize) -> Option<Symbol> {
    let mut probe = dot_idx;

    loop {
      if probe < 2 {
        return None;
      }

      let recv_idx = probe - 2;

      match self.tree.nodes[recv_idx].token {
        Token::Dot => probe = recv_idx,
        Token::SelfLower => return Some(Symbol::SELF_LOWER),
        Token::Ident => {
          return match self.node_value(recv_idx) {
            // `t.field = …` in a list-item handler: `t` is the firing
            // row (`todos[zo_event_row()]`), so the mutable root for
            // the write is the list, not the non-local item param.
            Some(NodeValue::Symbol(sym)) => match self.list_item_self {
              Some((item, items)) if sym == item => Some(items),
              _ => Some(sym),
            },
            _ => None,
          };
        }
        _ => return None,
      }
    }
  }

  /// Finalize a pending struct field assignment
  /// (`p.field = value;`). Mirrors `finalize_pending_array_
  /// assign` but emits `Insn::FieldStore` instead.
  fn finalize_pending_field_assign(&mut self) {
    let (recv_sir, field_idx, field_ty, recv_name, span) =
      match self.pending_field_assign.take() {
        Some(f) => f,
        None => return,
      };

    if let (Some(_value), Some(value_ty)) =
      (self.value_stack.pop(), self.ty_stack.pop())
    {
      let value_sir = self.sir_values.pop();

      let is_mutable = self
        .locals
        .iter()
        .rev()
        .find(|l| l.name == recv_name)
        .is_some_and(|l| l.mutability == Mutability::Yes);

      if !is_mutable {
        self.report(ErrorKind::ImmutableVariable, span);

        return;
      }

      let Some(value_sir) = value_sir else {
        return;
      };

      // A literal takes the field's type and an `f32` widens, as
      // at a declaration.
      let value_ty = if self.narrow_literal(value_sir, value_ty, field_ty) {
        field_ty
      } else {
        value_ty
      };

      let (value_sir, value_ty) =
        self.try_widen_f32_to_f64(value_sir, value_ty, field_ty);

      // The value has to be of the field's type. The backend copies
      // a struct value into the field word by word, so anything
      // else would be read as the address of a struct. A field
      // typed by a type variable is left alone: the variable is
      // shared by every instantiation of the struct.
      let field_is_plain = matches!(
        self.ty_checker.kind_of(field_ty),
        Ty::Int { .. }
          | Ty::Float(_)
          | Ty::Bool
          | Ty::Char
          | Ty::Str
          | Ty::Bytes
          | Ty::Struct(_)
          | Ty::Enum(_)
      );

      if field_is_plain
        && self.ty_checker.unify(field_ty, value_ty, span).is_none()
      {
        return;
      }

      // The store carries the type of the value: for a generic
      // field that is the concrete type, which tells the backend
      // whether it is a struct to copy.
      self.sir.emit(Insn::FieldStore {
        base: recv_sir,
        index: field_idx,
        value: value_sir,
        ty_id: self.ty_checker.resolve_id(value_ty),
      });
    }
  }

  /// Finalize a pending variable declaration.
  ///
  /// Finalize a pending assignment (x = expr;).
  fn finalize_pending_assign(&mut self) {
    let (name, span) = match self.pending_assign.take() {
      Some(ns) => ns,
      None => return,
    };

    if let (Some(value), Some(value_ty)) =
      (self.value_stack.pop(), self.ty_stack.pop())
    {
      let value_sir = self.sir_values.pop();

      if let Some(local) = self
        .lookup_local_idx(name)
        .and_then(|i| self.locals.get_mut(i as usize))
      {
        if local.mutability != Mutability::Yes {
          self.report(ErrorKind::ImmutableVariable, span);

          return;
        }

        if let Some(unified_ty) =
          self.ty_checker.unify(local.ty_id, value_ty, span)
        {
          local.value_id = value;
          local.sir_value = value_sir;

          if let Some(sv) = value_sir {
            self.sir.emit(Insn::Store {
              name,
              value: sv,
              ty_id: unified_ty,
            });
          }
        }
      }
    }
  }

  /// Constant-fold a string slice expression `s[lo..hi]`
  /// (or `s[lo..=hi]`). Runtime slicing is not supported in
  /// v1 — `str` has no view layout and no heap allocator, so
  /// a runtime slice cannot be materialized. Both bounds and
  /// the receiver must be compile-time constants.
  ///
  /// Called from the `Token::RBracket` handler when the node
  /// immediately preceding the bracket is `DotDot` /
  /// `DotDotEq`. Expects three entries on the stacks:
  /// `[receiver_str, lo_int, hi_int]` (in push order). Pops
  /// all three, validates, and pushes a fresh
  /// `Insn::ConstString` with the sliced bytes.
  fn execute_str_slice_const(&mut self, r_bracket_idx: usize, _depth: usize) {
    let span = self.tree.spans[r_bracket_idx];
    let inclusive = r_bracket_idx > 0
      && self.tree.nodes[r_bracket_idx - 1].token == Token::DotDotEq;

    let Some((hi_vid, _hi_ty, hi_sir)) = self.pop_stack_triple() else {
      self.report(ErrorKind::StrSliceRequiresConstBounds, span);

      return;
    };

    let Some((lo_vid, _lo_ty, lo_sir)) = self.pop_stack_triple() else {
      self.report(ErrorKind::StrSliceRequiresConstBounds, span);

      return;
    };

    let Some((_recv_vid, _recv_ty, recv_sir)) = self.pop_stack_triple() else {
      self.report(ErrorKind::StrSliceRequiresStr, span);

      return;
    };

    // Compile-time fold path: receiver is a known
    // literal AND both bounds are constant ints. Folds
    // to a `ConstString` with the sliced bytes; no
    // runtime allocation needed.
    //
    // Everything else (variable bounds, variable
    // receiver, ident referring to a non-literal
    // local) emits a runtime `Insn::StrSlice` that
    // calls `_zo_str_slice` at execution time.
    let recv_sym = self.resolve_const_str_sym(recv_sir);
    let lo_const = self.value_as_const_int(lo_vid);
    let hi_raw_const = self.value_as_const_int(hi_vid);

    let str_ty = self.ty_checker.str_type();

    if let (Some(recv_sym), Some(lo), Some(hi_raw)) =
      (recv_sym, lo_const, hi_raw_const)
    {
      let hi = if inclusive {
        hi_raw.saturating_add(1)
      } else {
        hi_raw
      };

      if lo > hi {
        self.report(ErrorKind::StrSliceInvalidRange, span);

        return;
      }

      let src = self.interner.get(recv_sym).to_owned();
      let src_bytes = src.as_bytes();

      if (hi as usize) > src_bytes.len() {
        self.report(ErrorKind::StrSliceOutOfBounds, span);

        return;
      }

      let slice_bytes = &src_bytes[lo as usize..hi as usize];
      let slice_str = match std::str::from_utf8(slice_bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => {
          self.report(ErrorKind::StrSliceOutOfBounds, span);

          return;
        }
      };

      let slice_sym = self.interner.intern(&slice_str);
      let dst = ValueId(self.sir.next_value_id);

      self.sir.next_value_id += 1;

      let sir_value = self.sir.emit(Insn::ConstString {
        dst,
        symbol: slice_sym,
        ty_id: str_ty,
      });

      let value_id = self.values.store_string(slice_sym);

      self.value_stack.push(value_id);
      self.ty_stack.push(str_ty);
      self.sir_values.push(sir_value);

      return;
    }

    // Runtime path. If `..=` inclusive semantics are
    // wanted, the executor needs an extra `+1` on the
    // hi operand before the call — for now, fall back
    // to half-open `..` only. A future pass can emit a
    // `BinOp Add(hi, 1)` before the StrSlice when
    // `inclusive` is true.
    if inclusive {
      self.report(ErrorKind::StrSliceRequiresConstBounds, span);

      return;
    }

    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let sir_value = self.sir.emit(Insn::StrSlice {
      dst,
      src: recv_sir,
      lo: lo_sir,
      hi: hi_sir,
      ty_id: str_ty,
    });

    let value_id = self.values.store_runtime(0);

    self.value_stack.push(value_id);
    self.ty_stack.push(str_ty);
    self.sir_values.push(sir_value);
  }

  /// Trace a SIR `ValueId` back to its compile-time string
  /// symbol, if it was lowered from a `Value::String` local
  /// via `Insn::Load { src: Local(..), .. }` or emitted
  /// directly as `Insn::ConstString`.
  ///
  /// Used by `execute_str_slice_const` — an Ident reference
  /// to a `str` local pushes a fresh runtime `ValueId` onto
  /// the value stack, but the SIR `Load` preserves the link
  /// to the source local. A chained slice
  /// (`s[0..10][2..5]`) hits the `ConstString` path directly.
  fn resolve_const_str_sym(&self, sir_vid: ValueId) -> Option<Symbol> {
    for insn in &self.sir.instructions {
      match insn {
        Insn::ConstString { dst, symbol, .. } if *dst == sir_vid => {
          return Some(*symbol);
        }
        Insn::Load {
          dst,
          src: LoadSource::Local(sym),
          ..
        } if *dst == sir_vid => {
          let local = self.lookup_local(*sym)?;
          let lvi = local.value_id.0 as usize;

          if lvi < self.values.kinds.len()
            && matches!(self.values.kinds[lvi], Value::String)
          {
            let si = self.values.indices[lvi] as usize;

            return Some(self.values.strings[si]);
          }

          return None;
        }
        _ => {}
      }
    }

    None
  }

  /// Resolves a `ValueId` to its compile-time integer value
  /// when the associated `Value` is a `Value::Int`. Used by
  /// compile-time-only paths that need constant bounds
  /// (e.g. `execute_str_slice_const`).
  fn value_as_const_int(&self, vid: ValueId) -> Option<u64> {
    let vi = vid.0 as usize;

    if vi < self.values.kinds.len()
      && matches!(self.values.kinds[vi], Value::Int)
    {
      let ii = self.values.indices[vi] as usize;

      Some(self.values.ints[ii])
    } else {
      None
    }
  }

  /// Narrow a default-typed integer literal's SIR `ConstInt`
  /// type to `target_ty`.
  ///
  /// Integer literals are parsed with the default integer type
  /// (`int` = s32). When used in a context that expects a
  /// different concrete integer type — a type annotation like
  /// `imu x: uint = 10` or a comparison like `check@eq(x, 10)`
  /// where `x: u64` — the literal's `ConstInt.ty_id` is
  /// rewritten to `target_ty` so unification succeeds. This
  /// matches Rust's polymorphic integer literal behavior while
  /// keeping all type flow explicit and local.
  ///
  /// Returns `true` when the rewrite happened.
  ///
  /// Scope: direct literals only. Expressions like `10 + 5`
  /// produce a `BinOp` whose result is s32; retyping those is
  /// a broader change (polymorphic literal propagation) and is
  /// not attempted here.
  fn narrow_int_literal(
    &mut self,
    sir_val: ValueId,
    src_ty: TyId,
    target_ty: TyId,
  ) -> bool {
    let default_int_ty = self.ty_checker.int_type();

    if src_ty != default_int_ty || target_ty == default_int_ty {
      return false;
    }

    if !matches!(self.ty_checker.kind_of(target_ty), Ty::Int { .. }) {
      return false;
    }

    if let Some(index) = self.sir.definition(sir_val)
      && let Insn::ConstInt {
        ty_id: cty, value, ..
      } = &mut self.sir.instructions[index]
    {
      let value = *value;

      *cty = target_ty;

      if !self.int_fits_ty(value, target_ty) {
        self.doubtful_int_consts.push(sir_val);
      }

      return true;
    }

    false
  }

  /// Float counterpart to [`narrow_int_literal`]. Rewrites
  /// a default-typed `ConstFloat` (f64) in place when the
  /// caller's context wants a non-default float (`f32` or
  /// arch-float), rounding the value to single precision for
  /// `f32` so the literal holds exactly what the same number
  /// narrowed at run time would.
  ///
  /// No-op in every other case — source not default float,
  /// target not float, target also default — so calling it
  /// alongside `narrow_int_literal` is safe.
  fn narrow_float_literal(
    &mut self,
    sir_val: ValueId,
    src_ty: TyId,
    target_ty: TyId,
  ) -> bool {
    let default_float_ty = self.ty_checker.f64_type();

    if src_ty != default_float_ty || target_ty == default_float_ty {
      return false;
    }

    let target_width = match self.ty_checker.kind_of(target_ty) {
      Ty::Float(width) => width,
      _ => return false,
    };

    if let Some(index) = self.sir.definition(sir_val)
      && let Insn::ConstFloat {
        ty_id: cty, value, ..
      } = &mut self.sir.instructions[index]
    {
      *cty = target_ty;

      if matches!(target_width, FloatWidth::F32) {
        *value = Self::round_to_single(*value);
      }

      return true;
    }

    false
  }

  /// Wrapper that runs both numeric narrows; whichever one
  /// applies (or neither) fires. Simplifies every binop /
  /// decl / check@ site that historically only called the
  /// int version.
  fn narrow_literal(
    &mut self,
    sir_val: ValueId,
    src_ty: TyId,
    target_ty: TyId,
  ) -> bool {
    self.narrow_int_literal(sir_val, src_ty, target_ty)
      || self.narrow_float_literal(sir_val, src_ty, target_ty)
  }

  /// Emit `Insn::Cast` to widen a float SSA value from
  /// `src_ty` to `dst_ty` and return the new (sir_value,
  /// ty). When `src_ty == dst_ty` (or either side isn't
  /// a float) this is a no-op and returns the inputs
  /// unchanged. Narrowing (F64 → F32) is rejected at
  /// the caller — implicit narrowing is lossy and the
  /// user spells it as `expr as f32`.
  fn emit_float_widen(
    &mut self,
    sir_val: ValueId,
    src_ty: TyId,
    dst_ty: TyId,
  ) -> (ValueId, TyId) {
    if src_ty == dst_ty {
      return (sir_val, src_ty);
    }

    // Float types are interned by width, so `src_ty !=
    // dst_ty` already implies different widths once we
    // confirm both are floats. No second width check
    // needed.
    if !matches!(
      (
        self.ty_checker.kind_of(src_ty),
        self.ty_checker.kind_of(dst_ty)
      ),
      (Ty::Float(_), Ty::Float(_))
    ) {
      return (sir_val, src_ty);
    }

    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let new_sir = self.sir.emit(Insn::Cast {
      dst,
      src: sir_val,
      from_ty: src_ty,
      to_ty: dst_ty,
    });

    (new_sir, dst_ty)
  }

  /// If `src_ty` is F32 and `dst_ty` is F64, emit a
  /// widening `Insn::Cast` and return the new SSA value
  /// with the F64 type.
  ///
  /// Any other combination (matching widths, non-float,
  /// or F64 to F32) leaves the inputs alone. Shared by
  /// the binop, decl, and call-arg sites — each used to
  /// spell this triangle inline.
  fn try_widen_f32_to_f64(
    &mut self,
    sir_val: ValueId,
    src_ty: TyId,
    dst_ty: TyId,
  ) -> (ValueId, TyId) {
    if matches!(
      (
        self.ty_checker.kind_of(src_ty),
        self.ty_checker.kind_of(dst_ty)
      ),
      (Ty::Float(FloatWidth::F32), Ty::Float(FloatWidth::F64))
    ) {
      self.emit_float_widen(sir_val, src_ty, dst_ty)
    } else {
      (sir_val, src_ty)
    }
  }

  /// "Usual arithmetic conversions" for a binop with
  /// mixed-width float operands. Widens the F32 side to
  /// F64; the other direction requires an explicit cast.
  /// Returns the inputs unchanged when the widths already
  /// agree or when neither side is a float. Mixed
  /// int/float still goes through the unify error path,
  /// matching Rust's strict numeric typing.
  ///
  /// Gated on a width-mismatch so `f32 + f32` and `f64 +
  /// f64` short-circuit without emitting spurious widen
  /// casts that would push both sides up to F64.
  fn widen_mixed_float_binop(
    &mut self,
    lhs_ty: TyId,
    lhs_sir: ValueId,
    rhs_ty: TyId,
    rhs_sir: ValueId,
  ) -> (TyId, ValueId, TyId, ValueId) {
    if !matches!(
      (self.ty_checker.kind_of(lhs_ty), self.ty_checker.kind_of(rhs_ty)),
      (Ty::Float(l), Ty::Float(r)) if l != r
    ) {
      return (lhs_ty, lhs_sir, rhs_ty, rhs_sir);
    }

    let f64_ty = self.ty_checker.f64_type();
    let (lhs_sir, lhs_ty) = self.try_widen_f32_to_f64(lhs_sir, lhs_ty, f64_ty);
    let (rhs_sir, rhs_ty) = self.try_widen_f32_to_f64(rhs_sir, rhs_ty, f64_ty);

    (lhs_ty, lhs_sir, rhs_ty, rhs_sir)
  }

  /// Walk the init expression's emitted SIR insns and
  /// rewrite the `Insn::ArrayLiteral` whose `dst` matches
  /// `sir_val` to use `new_ty`. Bounded by the
  /// `init_start_idx` snapshot taken in `begin_decl` —
  /// always covers the whole init expression, so a deeply
  /// nested literal can't slip past the scan and silently
  /// re-introduce the realloc-on-stack UB.
  fn rewrite_array_literal_ty(
    &mut self,
    init_start_idx: usize,
    sir_val: ValueId,
    new_ty: TyId,
  ) {
    for insn in self.sir.instructions[init_start_idx..].iter_mut().rev() {
      if let Insn::ArrayLiteral { dst, ty_id, .. } = insn
        && *dst == sir_val
      {
        *ty_id = new_ty;

        return;
      }
    }
  }

  /// Called at Semicolon after the init expression has been
  /// evaluated and its value is on the stacks.
  /// Finalize an `imu (a, b, …) := expr` tuple-destructuring
  /// declaration. The init expression's tuple value is on
  /// the stacks; for each pattern name, emit a TupleIndex
  /// to extract the matching element and bind a new local.
  fn finalize_tuple_pattern_decl(
    &mut self,
    decl: &PendingDecl,
    names: &[Symbol],
  ) {
    let (init_value, init_ty) =
      match (self.value_stack.pop(), self.ty_stack.pop()) {
        (Some(v), Some(t)) => (v, t),
        _ => return,
      };

    let sir_init = self.sir_values.pop();

    // Resolve the (index, type) for each pattern name.
    // Tuple patterns map name[i] → (i, tup.elems[i]);
    // struct patterns map name → (field.position, field.ty)
    // by looking up the field by name on the struct type.
    let kind = self.ty_checker.kind_of(init_ty);

    let mut is_array_pattern = false;

    let bindings: Vec<(u32, TyId)> = match kind {
      Ty::Tuple(tid) => {
        let elems = self
          .ty_checker
          .ty_table
          .tuple(tid)
          .map(|tup| self.ty_checker.ty_table.tuple_elems(tup).to_vec())
          .unwrap_or_default();

        if names.len() != elems.len() {
          self.report(ErrorKind::TypeMismatch, decl.span);

          return;
        }

        elems
          .into_iter()
          .enumerate()
          .map(|(i, t)| (i as u32, t))
          .collect()
      }
      Ty::Array(aid) => {
        // `imu [a, b, c] := arr;`. For `[N]T` the binding
        // count must match N; for `[]T` we trust the user
        // (arity check would need a runtime guard). Each
        // pattern slot reads the same `elem_ty` via
        // `Insn::ArrayIndex`.
        is_array_pattern = true;

        let arr = match self.ty_checker.ty_table.array(aid).copied() {
          Some(a) => a,
          None => {
            self.report(ErrorKind::TypeMismatch, decl.span);

            return;
          }
        };

        if let Some(n) = arr.size
          && names.len() != n as usize
        {
          self.report(ErrorKind::ArraySizeMismatch, decl.span);

          return;
        }

        names
          .iter()
          .enumerate()
          .map(|(i, _)| (i as u32, arr.elem_ty))
          .collect()
      }
      Ty::Struct(sid) => {
        let st = match self.ty_checker.ty_table.struct_ty(sid) {
          Some(s) => *s,
          None => {
            self.report(ErrorKind::TypeMismatch, decl.span);

            return;
          }
        };

        let fields = self.ty_checker.ty_table.struct_fields(&st).to_vec();
        let mut out = Vec::with_capacity(names.len());

        for &name in names {
          let resolved =
            fields.iter().enumerate().find(|(_, f)| f.name == name);

          match resolved {
            Some((i, f)) => out.push((i as u32, f.ty_id)),
            None => {
              self.report(ErrorKind::TypeMismatch, decl.span);

              return;
            }
          }
        }

        out
      }
      _ => {
        self.report(ErrorKind::TypeMismatch, decl.span);

        return;
      }
    };

    for (n, &name) in names.iter().enumerate() {
      let (field_idx, elem_ty) = bindings[n];
      let elem_value = self.values.store_runtime(u32::MAX);
      let elem_sir = sir_init.map(|recv_sir| {
        let dst = ValueId(self.sir.next_value_id);

        self.sir.next_value_id += 1;

        if is_array_pattern {
          // Array patterns need a runtime ValueId index, not
          // a u32 like tuple/struct, so synthesize a
          // `ConstInt` for the position and feed it to
          // `ArrayIndex`. Header offset (`+16`) is added by
          // codegen.
          let int_ty = self.ty_checker.int_type();
          let idx_dst = ValueId(self.sir.next_value_id);

          self.sir.next_value_id += 1;

          self.sir.emit(Insn::ConstInt {
            dst: idx_dst,
            value: field_idx as u64,
            ty_id: int_ty,
          });

          self.sir.emit(Insn::ArrayIndex {
            dst,
            array: recv_sir,
            index: idx_dst,
            ty_id: elem_ty,
            owner: None,
          });
        } else {
          self.sir.emit(Insn::TupleIndex {
            dst,
            tuple: recv_sir,
            index: field_idx,
            ty_id: elem_ty,
          });
        }

        dst
      });

      self.sir.emit(Insn::VarDef {
        name,
        ty_id: elem_ty,
        init: elem_sir,
        mutability: if decl.is_mutable {
          Mutability::Yes
        } else {
          Mutability::No
        },
        pubness: decl.pubness,
      });

      if let Some(value_sir) = elem_sir {
        self.sir.emit(Insn::Store {
          name,
          value: value_sir,
          ty_id: elem_ty,
        });
      }

      self.push_local(Local {
        name,
        ty_id: elem_ty,
        value_id: elem_value,
        pubness: decl.pubness,
        mutability: if decl.is_mutable {
          Mutability::Yes
        } else {
          Mutability::No
        },
        sir_value: elem_sir,
        local_kind: LocalKind::Variable,
        auto_drop: AutoDrop::Yes,
        owning_pack: None,
        span: decl.span,
      });

      if let Some(frame) = self.scope_stack.last_mut() {
        frame.count += 1;
      }
    }

    let _ = init_value;
  }

  fn finalize_pending_decl(&mut self) {
    let decl = match self.pending_decl.take() {
      Some(d) => d,
      None => return,
    };

    // Matching pop for the push in `begin_decl`. Only runs
    // when we actually consumed a `PendingDecl`, keeping the
    // stack balanced across error / no-init paths.
    self.expected_ty_stack.pop();

    if let Some(names) = decl.tuple_pattern.as_ref() {
      self.finalize_tuple_pattern_decl(&decl, names);

      return;
    }

    if let (Some(init_value), Some(mut init_ty)) =
      (self.value_stack.pop(), self.ty_stack.pop())
    {
      let mut sir_init = self.sir_values.pop();

      // Narrow a default-typed numeric literal (int or
      // float) to the declaration's annotation.
      if let (Some(ann_ty), Some(sv)) = (decl.annotated_ty, sir_init)
        && self.narrow_literal(sv, init_ty, ann_ty)
      {
        init_ty = ann_ty;
      }

      // Implicit F32 → F64 widening at assignment. After
      // literal narrowing, if the RHS is still F32 and the
      // annotation is F64, emit an `Insn::Cast` so the
      // local lands with the annotated width. The other
      // direction (F64 → F32) is lossy; user spells it as
      // `expr as f32`. Without this, mixed-width
      // assignments fall through to `unify` and report
      // E0304.
      if let (Some(ann_ty), Some(sv)) = (decl.annotated_ty, sir_init) {
        let (new_sir, new_ty) = self.try_widen_f32_to_f64(sv, init_ty, ann_ty);

        sir_init = Some(new_sir);
        init_ty = new_ty;
      }

      // Unify annotated type with init type. For enum values,
      // the annotation `Option<int>` can't be fully parsed yet
      // (generic type annotations are a follow-up), so skip
      // unification when the init type is an enum and the
      // annotation refers to a non-enum type. The init type is
      // the ground truth in that case.
      let ty_id = if let Some(ann_ty) = decl.annotated_ty {
        let init_is_enum = self.enum_defs.iter().any(|e| e.2 == init_ty);

        if init_is_enum {
          init_ty
        } else {
          self
            .ty_checker
            .unify(ann_ty, init_ty, decl.span)
            .unwrap_or(init_ty)
        }
      } else {
        init_ty
      };

      // Array-literal coercion: when a `[N]T` literal is
      // bound to a `[]T` annotation, the literal's SIR
      // `ty_id` is the inferred static type but the binding
      // is dynamic. Codegen must see the unified type on
      // the literal so it picks the heap-allocate path
      // (otherwise a later `push` realloc's a stack
      // pointer — UB on macOS). Element compat is already
      // enforced by the surrounding `unify`; here we only
      // care that BOTH sides are arrays.
      if let (Some(ann_ty), Some(sv)) = (decl.annotated_ty, sir_init)
        && ann_ty != init_ty
        && matches!(self.ty_checker.kind_of(ann_ty), Ty::Array(_))
        && matches!(self.ty_checker.kind_of(init_ty), Ty::Array(_))
      {
        self.rewrite_array_literal_ty(decl.init_start_idx, sv, ann_ty);
      }

      if decl.is_constant {
        // --- val path: compile-time constant ---
        // Validate: init must be a compile-time value.
        let vi = init_value.0 as usize;

        let is_const = vi < self.values.kinds.len()
          && matches!(
            self.values.kinds[vi],
            Value::Int
              | Value::Float
              | Value::Bool
              | Value::String
              | Value::Char
          );

        if !is_const {
          self.report(ErrorKind::ValRequiresConstantInit, decl.span);

          return;
        }

        let constant_local = Local {
          name: decl.name,
          ty_id,
          value_id: init_value,
          pubness: decl.pubness,
          mutability: Mutability::No,
          sir_value: sir_init,
          local_kind: LocalKind::Constant,
          auto_drop: AutoDrop::No,
          owning_pack: self.top_pack,
          span: decl.span,
        };

        if self.current_function.is_none() {
          // Emit ConstDef (not VarDef) so the export
          // collector sees the val without shifting FFI
          // instruction indices. Keep the preceding
          // ConstInt/Float/etc — the export collector
          // scans it to extract the literal value.
          self.sir.emit(Insn::ConstDef {
            name: decl.name,
            ty_id,
            value: sir_init.unwrap_or(ValueId(u32::MAX)),
            pubness: decl.pubness,
          });

          let gc_idx = self.global_constants.len();
          self.global_constants.push(constant_local);
          self
            .global_constant_index
            .entry(constant_local.name)
            .or_insert(gc_idx);

          if let Some(pack) = self.top_pack {
            self
              .pack_constants
              .insert((pack, constant_local.name), gc_idx);
          }
        } else {
          // Function-local val — emit ConstDef as
          // metadata and push to locals for inline
          // re-emission.
          self.sir.emit(Insn::ConstDef {
            name: decl.name,
            ty_id,
            value: sir_init.unwrap_or(ValueId(u32::MAX)),
            pubness: decl.pubness,
          });

          self.push_local(constant_local);

          if let Some(frame) = self.scope_stack.last_mut() {
            frame.count += 1;
          }
        }

        return;
      }

      // --- imu/mut path ---
      let mutability = if decl.is_mutable {
        Mutability::Yes
      } else {
        Mutability::No
      };

      let _sir_value = self.sir.emit(Insn::VarDef {
        name: decl.name,
        ty_id,
        init: sir_init,
        mutability,
        pubness: decl.pubness,
      });

      // Update pre-registered local (letrec) or push new.
      if let Some(local) = self
        .lookup_local_idx(decl.name)
        .and_then(|i| self.locals.get_mut(i as usize))
      {
        local.ty_id = ty_id;
        local.value_id = init_value;
        local.sir_value = sir_init;
      } else {
        self.push_local(Local {
          name: decl.name,
          ty_id,
          value_id: init_value,
          pubness: decl.pubness,
          mutability,
          sir_value: sir_init,
          local_kind: LocalKind::Variable,
          auto_drop: AutoDrop::Yes,
          owning_pack: None,
          span: decl.span,
        });

        if let Some(frame) = self.scope_stack.last_mut() {
          frame.count += 1;
        }
      }

      // Record a generic struct binding's type arguments
      // (`Vec<V2>` → `[V2]`) under the bound name so apply-
      // method dispatch can substitute the receiver's `$T` —
      // construction-via-literal records it directly, but a
      // `Vec::new()` init doesn't.
      if let Some(generic_args) =
        self.decl_annotation_args.get(&decl.name.as_u32()).cloned()
        && !generic_args.is_empty()
      {
        let resolved: Vec<TyId> = generic_args
          .iter()
          .map(|t| self.ty_checker.resolve_id(*t))
          .collect();

        if resolved
          .iter()
          .any(|t| !matches!(self.ty_checker.kind_of(*t), Ty::Infer(_)))
        {
          self
            .local_struct_type_args
            .insert(decl.name.as_u32(), resolved);
        }
      }

      // Emit initial Store so the value is on the stack
      // frame. Load instructions will read from this
      // slot.
      if self.current_function.is_some()
        && let Some(sv) = sir_init
      {
        self.sir.emit(Insn::Store {
          name: decl.name,
          value: sv,
          ty_id,
        });
      }
    }
  }

  /// Executes immutable declaration (legacy path for
  /// template assignments).
  fn execute_imu(&mut self, start_idx: usize, end_idx: usize) {
    // Check if this is a template assignment by looking for TemplateAssign in
    // children
    let has_template = (start_idx + 1..end_idx).any(|idx| {
      self
        .tree
        .nodes
        .get(idx)
        .map(|n| n.token == Token::TemplateAssign)
        .unwrap_or(false)
    });

    if has_template {
      // Template assignment: imu view: </> ::= <>...
      // Store variable name, then execute children
      // starting from the TemplateAssign token onward.
      // Skip the declaration header (ident, colon, type)
      // to avoid treating the variable name as a
      // reference.
      let tpl_name = self.get_var_name(start_idx, end_idx);

      if let Some(name) = tpl_name {
        self.checker.check_binding_name(
          self.interner.get(name),
          self.tree.spans[start_idx + 1],
          self.current_file_id,
        );

        self.pending_var_name = Some(name);
      }

      // Find TemplateAssign (::=) and execute only that.
      // It internally finds and runs the fragment.
      // Don't iterate other children — the fragment
      // handles all tag/text tokens internally.
      let tpl_assign = ((start_idx + 1)..end_idx)
        .find(|&i| self.tree.nodes[i].token == Token::TemplateAssign);

      if let Some(ta_idx) = tpl_assign {
        let node = self.tree.nodes[ta_idx];
        self.execute_node(&node, ta_idx);
      }

      return;
    }

    // Pop the init value from stack
    if let (Some(init_value), Some(init_ty)) =
      (self.value_stack.pop(), self.ty_stack.pop())
    {
      let sir_init = self.sir_values.pop();

      // Look back in the tree to find the variable name
      // The Ident should be the first child after Imu
      let name = self
        .tree
        .nodes
        .get(start_idx + 1)
        .filter(|node| {
          start_idx + 1 < end_idx && matches!(node.token, Token::Ident)
        })
        .and_then(|_| self.node_value(start_idx + 1))
        .and_then(|val| match val {
          NodeValue::Symbol(sym) => Some(sym),
          _ => None,
        });

      if let Some(name) = name {
        let pubness = if self.is_pub(start_idx) {
          Pubness::Yes
        } else {
          Pubness::No
        };

        let sir_value = self.sir.emit(Insn::VarDef {
          name,
          ty_id: init_ty,
          init: sir_init,
          mutability: Mutability::No,
          pubness,
        });

        self.push_local(Local {
          name,
          ty_id: init_ty,
          value_id: init_value,
          pubness,
          mutability: Mutability::No,
          sir_value: sir_init,
          local_kind: LocalKind::Variable,
          auto_drop: AutoDrop::Yes,
          owning_pack: None,
          span: self.tree.spans[start_idx],
        });

        if let Some(frame) = self.scope_stack.last_mut() {
          frame.count += 1;
        }

        // Don't push anything back - declarations don't produce values
        // Just track the SIR value for completeness
        self.sir_values.push(sir_value);
      }
    }
  }

  /// Executes mutable declaration.
  fn execute_mut(&mut self, _start_idx: usize, _end_idx: usize) {
    // Same as imu but with mutability flag set
    // Pop the init value from stack
    if let (Some(init_value), Some(init_ty)) =
      (self.value_stack.pop(), self.ty_stack.pop())
    {
      let sir_init = self.sir_values.pop();

      // Look back in the tree to find the variable name
      // The Ident should be the first child after Mut
      let name = self
        .tree
        .nodes
        .get(_start_idx + 1)
        .filter(|node| {
          _start_idx + 1 < _end_idx && matches!(node.token, Token::Ident)
        })
        .and_then(|_| self.node_value(_start_idx + 1))
        .and_then(|val| match val {
          NodeValue::Symbol(sym) => Some(sym),
          _ => None,
        });

      if let Some(name) = name {
        let pubness = if self.is_pub(_start_idx) {
          Pubness::Yes
        } else {
          Pubness::No
        };

        let sir_value = self.sir.emit(Insn::VarDef {
          name,
          ty_id: init_ty,
          init: sir_init,
          mutability: Mutability::Yes,
          pubness,
        });

        self.push_local(Local {
          name,
          ty_id: init_ty,
          value_id: init_value,
          mutability: Mutability::Yes,
          pubness,
          sir_value: sir_init,
          local_kind: LocalKind::Variable,
          auto_drop: AutoDrop::Yes,
          owning_pack: None,
          span: self.tree.spans[_start_idx],
        });

        if let Some(frame) = self.scope_stack.last_mut() {
          frame.count += 1;
        }

        // Don't push anything back - declarations don't produce values
        self.sir_values.push(sir_value);
      }
    }
  }

  /// Executes an `ffi` declaration — an intrinsic function
  /// with no body. Emits `FunDef { is_intrinsic: true }`.
  fn execute_ffi(&mut self, start_idx: usize, end_idx: usize) {
    let fun_span = self.introducer_span(start_idx);

    // Parse signature: ffi name(params) -> return_ty;
    let name = self
      .tree
      .nodes
      .get(start_idx + 1)
      .filter(|n| n.token == Token::Ident)
      .and_then(|_| self.node_value(start_idx + 1))
      .and_then(|v| match v {
        NodeValue::Symbol(s) => Some(s),
        _ => None,
      });

    if name.is_none() {
      self.skip_until = end_idx;

      return;
    }

    let name = name.unwrap();
    let mut params = Vec::new();
    let mut return_ty = self.ty_checker.unit_type();
    let mut idx = start_idx + 2;

    // Parse optional type parameters: <$T>. FFI signatures
    // do NOT inherit outer apply-level params — an FFI is
    // a module-level extern, even if textually adjacent to
    // (or interleaved with) an apply block. The outer
    // params get saved and restored unconditionally so the
    // FFI's own type-param scan starts clean. Without this
    // isolation, calls to bare-name FFIs from inside apply-
    // method bodies get mangled with the apply's `<$K,$V>`
    // and dispatch to nonexistent functions.
    let outer_type_params = std::mem::take(&mut self.type_params);
    let mut ffi_type_params: Vec<(Symbol, TyId)> = Vec::new();

    if idx < end_idx && self.tree.nodes[idx].token == Token::LAngle {
      idx += 1;

      while idx < end_idx {
        let tok = self.tree.nodes[idx].token;

        if tok == Token::RAngle {
          idx += 1;
          break;
        }

        if tok == Token::Dollar && idx + 1 < end_idx {
          idx += 1;

          if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
            let var = self.ty_checker.fresh_var();

            ffi_type_params.push((sym, var));
          }
        }

        idx += 1;
      }
    }

    self.type_params = ffi_type_params;

    // Parse parameters.
    if idx < end_idx && self.tree.nodes[idx].token == Token::LParen {
      idx += 1;

      while idx < end_idx {
        match &self.tree.nodes[idx].token {
          Token::RParen => {
            idx += 1;
            break;
          }
          Token::Ident => {
            if let Some(NodeValue::Symbol(param_name)) = self.node_value(idx) {
              idx += 1;

              if idx < end_idx
                && let Some((param_ty, next)) =
                  self.resolve_param_or_return_ty(idx, end_idx)
              {
                params.push((param_name, param_ty));
                idx = next;

                if idx < end_idx && self.tree.nodes[idx].token == Token::Comma {
                  idx += 1;
                }
              }
            } else {
              idx += 1;
            }
          }
          _ => idx += 1,
        }
      }
    }

    // Parse return type, including generic type arguments
    // like `Result<str, int>`.
    let mut type_args: Vec<TyId> = Vec::new();

    while idx < end_idx {
      match self.tree.nodes[idx].token {
        Token::Arrow => {
          if idx + 1 < end_idx {
            idx += 1;

            if let Some((ty, next)) =
              self.resolve_param_or_return_ty(idx, end_idx)
            {
              return_ty = ty;
              // Only single-token names can carry a
              // trailing `<…>` generic-args list — compound
              // shapes (`[]T`, tuples, `Fn(…)`) own their
              // arguments.
              let single_token = next == idx + 1;

              idx = next;

              if single_token {
                self.collect_trailing_generic_args(
                  &mut idx,
                  end_idx,
                  &mut type_args,
                );
              }
            }
          }

          break;
        }
        Token::Semicolon => break,
        _ => idx += 1,
      }
    }

    // Each ext function returning a parameterized type
    // (e.g. Result<str,int> vs Result<int,int>) must get
    // its own independent return type. Using a fresh
    // inference variable prevents multiple ext signatures
    // from fighting over shared type-parameter bindings.
    if !type_args.is_empty() {
      return_ty = self.ty_checker.fresh_var();
    }

    let pubness = if self.is_pub(start_idx) {
      Pubness::Yes
    } else {
      Pubness::No
    };

    // Drain any `%% link_name = "X".` attributes parked
    // by the parser ahead of this FFI declaration. Other
    // attribute names are silently ignored — their
    // consumers land when each one is wired.
    let link_name = self.take_pending_attribute("link_name");

    self.sir.emit(Insn::FunDef {
      name,
      params: params.clone(),
      return_ty,
      body_start: 0,
      kind: FunctionKind::Intrinsic,
      pubness,
      self_kind: SelfKind::None,
      link_name,
      owning_pack: self.top_pack,
      span: fun_span,
      is_test: false,
    });

    // Register as known function.
    self.push_fun(FunDef {
      name,
      params,
      return_ty,
      body_start: 0,
      kind: FunctionKind::Intrinsic,
      pubness,
      type_params: self.type_params.iter().map(|(_, ty)| *ty).collect(),
      type_param_bounds: self.collect_type_param_bounds(),
      bare_fn_param_mask: 0,
      return_type_args: type_args
        .iter()
        .map(|t| self.ty_checker.resolve_ty(*t))
        .collect(),
      self_kind: SelfKind::None,
      owning_pack: self.top_pack,
      span: fun_span,
      is_test: false,
    });

    self.pending_attributes.clear();

    // Restore the outer scope's type params (apply block
    // or other) so subsequent declarations see what they
    // expect. FFI scoping is local to its own signature.
    self.type_params = outer_type_params;

    // Skip all children — no body to process.
    self.skip_until = end_idx;
  }

  /// Executes an enum declaration.
  ///
  /// Parses: `enum Name { V1, V2(Type), V3 = N, ... }`
  /// Emits `Insn::EnumDef` and registers the enum type.
  fn execute_enum(&mut self, start_idx: usize, end_idx: usize) {
    // Parse name.
    let name = self
      .tree
      .nodes
      .get(start_idx + 1)
      .filter(|n| n.token == Token::Ident)
      .and_then(|_| self.node_value(start_idx + 1))
      .and_then(|v| match v {
        NodeValue::Symbol(s) => Some(s),
        _ => None,
      });

    let name = match name {
      Some(n) => n,
      None => {
        self.skip_until = end_idx;
        return;
      }
    };

    self.checker.check_type_name(
      self.interner.get(name),
      self.tree.spans[start_idx + 1],
      self.current_file_id,
    );

    let pubness = if self.is_pub(start_idx) {
      Pubness::Yes
    } else {
      Pubness::No
    };

    // Parse variants inside { ... }.
    // Tree children: Ident(name), LBrace, [variant tokens], RBrace
    let mut variants: Vec<(Symbol, u32, Vec<TyId>)> = Vec::new();
    let mut disc: u32 = 0;
    let mut idx = start_idx + 2;

    // Skip to LBrace.
    while idx < end_idx && self.tree.nodes[idx].token != Token::LBrace {
      idx += 1;
    }

    if idx < end_idx {
      idx += 1; // skip LBrace
    }

    // Parse variants.
    while idx < end_idx {
      match self.tree.nodes[idx].token {
        Token::RBrace => break,
        Token::Comma => idx += 1,

        Token::Ident => {
          let vname = self.node_value(idx).and_then(|v| match v {
            NodeValue::Symbol(s) => Some(s),
            _ => None,
          });

          if let Some(vname) = vname {
            idx += 1;
            let mut fields = Vec::new();

            // Check for tuple payload: Variant(Type, ...)
            if idx < end_idx && self.tree.nodes[idx].token == Token::LParen {
              idx += 1; // skip (

              // The arguments of a generic payload type
              // (`Maybe<Inner>`) belong to that one payload:
              // counting each as a payload would declare words no
              // construct writes. The tree puts `<` after its
              // first argument, so that argument has been read
              // as a payload by the time `<` shows up, and a
              // nested `>>` may come before the `<` it closes:
              // the depth is signed and only zero is "outside".
              let mut payload_start = fields.len();
              let mut argument_depth = 0i32;
              // Node of each payload, parallel to `fields`.
              let mut payload_nodes: Vec<usize> = Vec::new();

              while idx < end_idx {
                match self.tree.nodes[idx].token {
                  Token::RParen => {
                    idx += 1;
                    break;
                  }
                  Token::Comma => {
                    if argument_depth == 0 {
                      payload_start = fields.len();
                    }

                    idx += 1;
                  }
                  Token::Lt | Token::LAngle => {
                    fields.truncate(payload_start + 1);
                    payload_nodes.truncate(payload_start + 1);
                    argument_depth += 1;
                    idx += 1;
                  }
                  Token::Gt | Token::RAngle => {
                    argument_depth -= 1;
                    idx += 1;
                  }
                  Token::RShift => {
                    argument_depth -= 2;
                    idx += 1;
                  }
                  _ if argument_depth != 0 => idx += 1,
                  _ if self.tree.nodes[idx].token.is_ty() => {
                    let ty = self.resolve_type_token(idx);

                    fields.push(ty);
                    payload_nodes.push(idx);
                    idx += 1;
                  }
                  Token::Ident => {
                    let ty = self
                      .enum_payload_named_ty(idx)
                      .unwrap_or_else(|| self.ty_checker.fresh_var());

                    fields.push(ty);
                    payload_nodes.push(idx);
                    idx += 1;
                  }
                  _ => idx += 1,
                }
              }

              // A payload that holds this enum by value, itself
              // or through a struct that holds it back, would
              // need infinite size: v1 enums have no heap
              // indirection (Box / `&`). The check waits for the
              // whole list, so that a type argument read as a
              // payload and then dropped is not mistaken for one.
              for (field, &node) in fields.iter_mut().zip(&payload_nodes) {
                let names_itself = matches!(
                  self.node_value(node),
                  Some(NodeValue::Symbol(payload)) if payload == name
                ) && self.tree.nodes[node].token
                  == Token::Ident;

                if !names_itself && !self.ty_holds_by_value(*field, name) {
                  continue;
                }

                if !self.prescan_only {
                  self.report(ErrorKind::InfiniteType, self.tree.spans[node]);
                }

                *field = self.ty_checker.fresh_var();
              }
            }

            // Check for explicit discriminant: V = N
            if idx < end_idx && self.tree.nodes[idx].token == Token::Eq {
              idx += 1; // skip =

              if idx < end_idx {
                if let Some(NodeValue::Literal(lit)) = self.node_value(idx) {
                  disc = self.int_literal_as_u32(lit, idx);
                }

                idx += 1;
              }
            }

            variants.push((vname, disc, fields));
            disc += 1;
          } else {
            idx += 1;
          }
        }
        _ => idx += 1,
      }
    }

    // Intern enum type.
    let enum_ty_id = self.ty_checker.ty_table.intern_enum(name, &variants);
    let ty_id = self.ty_checker.intern_ty(Ty::Enum(enum_ty_id));

    if !self.type_params.is_empty() {
      let params: Vec<TyId> =
        self.type_params.iter().map(|(_, ty)| *ty).collect();

      self.enum_generic_params.insert(enum_ty_id.0, params);
    }

    if self.prescan_only {
      self.push_enum_def((name, enum_ty_id, ty_id));
      self.skip_until = end_idx;
      return;
    }

    self.sir.emit(Insn::EnumDef {
      name,
      ty_id,
      variants: variants.clone(),
      pubness,
    });

    // Register for variant construction lookup.
    self.push_enum_def((name, enum_ty_id, ty_id));

    // `%% serialize.` / `%% deserialize.` derive — synth
    // `to_json` / `from_json` for the enum just like for
    // structs. Externally-tagged wire shape:
    //   unit variant       → {"VariantName": null}
    //   single-payload     → {"VariantName": payload_json}
    let want_serialize = self.has_pending_attribute("serialize");
    let want_deserialize = self.has_pending_attribute("deserialize");

    let fun_span = self.introducer_span(start_idx);

    // Synthesized derive methods are always `pub` so DCE
    // doesn't strip them when the enum itself is private —
    // the user wrote `%% serialize, deserialize.` which is
    // an explicit ask for the methods to exist.
    let synth_pubness = Pubness::Yes;
    if want_serialize {
      self.synthesize_enum_to_json(
        name,
        ty_id,
        &variants,
        fun_span,
        synth_pubness,
      );
    }

    if want_deserialize {
      self.synthesize_enum_from_json(
        name,
        ty_id,
        &variants,
        fun_span,
        synth_pubness,
      );
    }

    self.skip_until = end_idx;
  }

  /// The name of the function that returns the declared default of
  /// the field `field` of the struct `struct_name`.
  fn field_default_fn(&mut self, struct_name: Symbol, field: Symbol) -> Symbol {
    let name = format!(
      "{}::__default_{}",
      self.interner.get(struct_name),
      self.interner.get(field),
    );

    self.interner.intern(&name)
  }

  /// Emit a call to the default of the field `field` of the struct
  /// `struct_name` and return its value, or `None` when the field
  /// declares no default. A call, not the constant: the struct may
  /// come from another module, which exports the function but not
  /// the expression.
  fn emit_field_default(
    &mut self,
    struct_name: Symbol,
    field: Symbol,
    field_ty: TyId,
  ) -> Option<ValueId> {
    let name = self.field_default_fn(struct_name, field);

    if !self.has_fun(name) {
      return None;
    }

    let dst = self.next_sir_value();

    Some(self.sir.emit(Insn::Call {
      dst,
      name,
      callee_pack: self.callee_pack_of(name),
      args: Vec::new(),
      ty_id: field_ty,
    }))
  }

  /// Register the function that returns a field's default, with
  /// its body at `body_start`.
  fn declare_field_default(
    &mut self,
    defaults: &StructDefaults,
    default: FieldDefault,
  ) {
    let name = self.field_default_fn(defaults.struct_name, default.field);

    self.push_or_replace_fun(FunDef {
      name,
      params: vec![],
      return_ty: default.ty_id,
      body_start: default.body_start,
      kind: FunctionKind::UserDefined,
      pubness: defaults.pubness,
      type_params: vec![],
      type_param_bounds: Vec::new(),
      bare_fn_param_mask: 0,
      return_type_args: vec![],
      self_kind: SelfKind::None,
      owning_pack: self.top_pack,
      span: defaults.fun_span,
      is_test: false,
    });
  }

  /// Emit the function that returns the default of the field
  /// `field`, and register it.
  fn emit_field_default_fn(
    &mut self,
    defaults: &StructDefaults,
    field: Symbol,
    default: DefaultNode,
  ) {
    let name = self.field_default_fn(defaults.struct_name, field);
    let body_start = (self.sir.instructions.len() + 1) as u32;

    self.sir.emit(Insn::FunDef {
      name,
      params: vec![],
      return_ty: default.ty_id,
      body_start,
      kind: FunctionKind::UserDefined,
      pubness: defaults.pubness,
      self_kind: SelfKind::None,
      link_name: None,
      owning_pack: self.top_pack,
      span: defaults.fun_span,
      is_test: false,
    });

    let value = self.emit_default_const(default);

    self.sir.emit(Insn::Return {
      value: Some(value),
      ty_id: default.ty_id,
    });

    self.declare_field_default(
      defaults,
      FieldDefault {
        field,
        ty_id: default.ty_id,
        body_start,
      },
    );
  }

  /// Read the default expression that starts at `idx`, inside a
  /// struct declaration that ends at `end_idx`. Returns the default
  /// and the index of the node after the expression.
  ///
  /// A default is a literal, a number with or without a minus
  /// sign. Anything else is reported: the declaration keeps one
  /// node of the expression, so `Inner { … }` or `1 + 2` would
  /// quietly become that first node.
  fn field_default_at(
    &mut self,
    idx: usize,
    end_idx: usize,
    ty_id: TyId,
  ) -> (Option<DefaultNode>, usize) {
    if idx >= end_idx {
      return (None, idx);
    }

    let token = self.tree.nodes[idx].token;
    let mut next = idx + 1;

    // The tree is postorder: the sign of `-1` follows its `1`.
    let negated =
      next < end_idx && self.tree.nodes[next].token == Token::UnaryMinus;

    if negated {
      next += 1;
    }

    let is_literal = match token {
      Token::Int | Token::Float => true,
      Token::True | Token::False | Token::String => !negated,
      _ => false,
    };

    let ends_here = next >= end_idx
      || matches!(self.tree.nodes[next].token, Token::Comma | Token::RBrace);

    if is_literal && ends_here {
      let default = DefaultNode {
        token,
        node_idx: idx,
        ty_id,
        negated,
      };

      return (Some(default), next);
    }

    self.report(ErrorKind::UnsupportedFieldDefault, self.tree.spans[idx]);

    // Skip the rest of the expression, to the `,` or `}` that ends
    // the field at this nesting level.
    let mut depth = 0i32;

    while next < end_idx {
      match self.tree.nodes[next].token {
        Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
        Token::RParen | Token::RBracket => depth -= 1,
        Token::RBrace if depth > 0 => depth -= 1,
        Token::Comma | Token::RBrace if depth == 0 => break,
        _ => {}
      }

      next += 1;
    }

    (None, next)
  }

  /// Emit the constant a field's default denotes.
  fn emit_default_const(&mut self, default: DefaultNode) -> ValueId {
    let DefaultNode {
      token,
      node_idx,
      ty_id,
      negated,
    } = default;

    let dst = self.next_sir_value();

    match token {
      Token::Int => {
        let value = match self.node_value(node_idx) {
          Some(NodeValue::Literal(lit)) => {
            self.literals.int_literals[lit as usize]
          }
          _ => 0,
        };

        // A signed constant is held sign-extended to 64 bits.
        let value = if negated {
          (value as i64).wrapping_neg() as u64
        } else {
          value
        };

        self.sir.emit(Insn::ConstInt { dst, value, ty_id })
      }
      Token::Float => {
        let value = match self.node_value(node_idx) {
          Some(NodeValue::Literal(lit)) => {
            self.literals.float_literals[lit as usize]
          }
          _ => 0.0,
        };

        let value = if negated { -value } else { value };
        let value = self.float_literal_value(value, ty_id);

        self.sir.emit(Insn::ConstFloat { dst, value, ty_id })
      }
      Token::True => self.sir.emit(Insn::ConstBool {
        dst,
        value: true,
        ty_id,
      }),
      Token::False => self.sir.emit(Insn::ConstBool {
        dst,
        value: false,
        ty_id,
      }),
      Token::String => {
        let symbol = match self.node_value(node_idx) {
          Some(NodeValue::Literal(lit)) => {
            self.literals.identifiers[lit as usize]
          }
          Some(NodeValue::Symbol(sym)) => sym,
          _ => self.interner.intern(""),
        };

        self.sir.emit(Insn::ConstString { dst, symbol, ty_id })
      }
      _ => self.sir.emit(Insn::ConstInt {
        dst,
        value: 0,
        ty_id,
      }),
    }
  }

  /// Tries to handle `LBrace` as struct construction.
  /// Returns true if it was a struct construct, false
  /// if it should be handled as a normal scope block.
  fn try_struct_construct(&mut self, brace_idx: usize) -> bool {
    // Don't intercept function body braces.
    if self.pending_function.is_some() {
      return false;
    }

    if brace_idx < 1 {
      return false;
    }

    // Previous token must be an ident or Self matching
    // a struct.
    let prev = brace_idx - 1;
    let prev_tok = self.tree.nodes[prev].token;

    let struct_name = match prev_tok {
      Token::Ident => match self.node_value(prev) {
        Some(NodeValue::Symbol(s)) => s,
        _ => return false,
      },
      Token::SelfUpper => match self.apply_context {
        Some(s) => s,
        None => return false,
      },
      _ => return false,
    };

    let entry = self
      .ty_checker
      .ty_table
      .struct_intern_lookup(struct_name)
      .copied();

    let sty_id = match entry {
      Some(id) => id,
      None => return false,
    };

    let struct_ty = match self.ty_checker.ty_table.struct_ty(sty_id) {
      Some(st) => *st,
      None => return false,
    };

    let ty_id = self.ty_checker.intern_ty(Ty::Struct(sty_id));
    let field_defs_shared =
      self.ty_checker.ty_table.struct_fields(&struct_ty).to_vec();

    // Per-instance monomorphization: clone each field's type
    // through fresh inference vars in place of the struct's
    // generic parameters. Without this, the first Box2 { a:
    // 1, b: 2 } binds the shared `$B` var to `int` globally;
    // the next Box2 { a: 1, b: "hi" } unifies `int` with
    // `str` and reports E0575. With this, every construction
    // operates on its own copy of the field types.
    //
    // `generics_with_fresh` carries the (orig var, fresh
    // TyId) pairing past the field-defs build so the
    // post-unification stash step can resolve fresh vars
    // back to concrete types and store them under
    // `pending_decl.name` for apply-method dispatch.
    let mut generics_with_fresh: Vec<(TyId, TyId)> = Vec::new();

    let field_defs: Vec<zo_ty::StructField> = if let Some(generics) =
      self.struct_generic_params.get(&sty_id.0).cloned()
      && !generics.is_empty()
    {
      let mut subs: rustc_hash::FxHashMap<zo_ty::InferVarId, TyId> =
        rustc_hash::FxHashMap::default();

      for orig in &generics {
        if let Ty::Infer(v) = self.ty_checker.kind_of(*orig) {
          let fresh = self.ty_checker.fresh_var();

          subs.insert(v, fresh);
          generics_with_fresh.push((*orig, fresh));
        }
      }

      field_defs_shared
        .iter()
        .map(|f| {
          let new_ty = self.ty_checker.substitute_ty(&f.ty_id, &subs);

          zo_ty::StructField {
            name: f.name,
            ty_id: new_ty,
            has_default: f.has_default,
          }
        })
        .collect()
    } else {
      field_defs_shared
    };

    // Find matching RBrace.
    let header = self.tree.nodes[brace_idx];
    let children_end = (header.child_start + header.child_count()) as usize;

    // Process field assignments: name: expr, ...
    // Execute children between { and } to evaluate
    // field value expressions.
    let mut field_values = vec![None; field_defs.len()];
    let mut idx = brace_idx + 1;

    while idx < children_end {
      match self.tree.nodes[idx].token {
        Token::RBrace => break,
        Token::Comma => idx += 1,

        Token::Ident => {
          let fname = self.node_value(idx).and_then(|v| match v {
            NodeValue::Symbol(s) => Some(s),
            _ => None,
          });

          if let Some(fname) = fname {
            self.checker.check_binding_name(
              self.interner.get(fname),
              self.tree.spans[idx],
              self.current_file_id,
            );

            // Find field index. A name the struct does not declare
            // is reported here: its value would be dropped, and the
            // field it was meant for reported missing with no hint.
            let field_idx = field_defs.iter().position(|f| f.name == fname);

            if field_idx.is_none() {
              self.report(ErrorKind::InvalidFieldAccess, self.tree.spans[idx]);
            }

            idx += 1;

            // Check for shorthand: `{ lo, hi }` where
            // field name = variable name (no `=`).
            if idx < children_end && self.tree.nodes[idx].token == Token::Eq {
              idx += 1; // skip `=`

              // Execute value expression nodes until the
              // next field separator. Track delimiter depth
              // so nested calls / aggregate inits with their
              // own commas (e.g. `f(1.0, 2.0)`,
              // `[a, b]`, `{ x = 1, y = 2 }`) traverse in full
              // — without this, the walker exits at the first
              // inner comma, leaving the inner call's
              // `CallCtx` + `expected_ty_stack` entry leaked
              // (the matching RParen never executes
              // `end_call_ctx`). The leak then poisons literal
              // coercion in subsequent code, surfacing as
              // phantom `TypeMismatch` errors at unrelated
              // spans (often across preload pack boundaries).
              let expr_start = idx;
              let mut depth: i32 = 0;

              while idx < children_end {
                let tok = self.tree.nodes[idx].token;

                if depth == 0 && matches!(tok, Token::Comma | Token::RBrace) {
                  break;
                }

                // Update depth BEFORE the `skip_until` skip
                // below, so a nested literal's closing `}`
                // (skipped after its `{` was executed) still
                // decrements depth. Otherwise depth stays
                // positive and the comma after a non-last
                // nested field is missed — trailing fields then
                // leak out as undefined variables.
                match tok {
                  Token::LParen | Token::LBracket | Token::LBrace => {
                    depth += 1;
                  }
                  Token::RParen | Token::RBracket | Token::RBrace => {
                    depth -= 1;
                  }
                  _ => {}
                }

                // Handlers may consume more than one node and
                // advance `skip_until` past tokens already
                // resolved semantically (e.g. the variant ident
                // after `Color::` in `execute_enum_access`).
                // Honor it before re-executing those nodes.
                if idx < self.skip_until {
                  idx += 1;

                  continue;
                }

                let node = self.tree.nodes[idx];
                self.execute_node(&node, idx);
                idx += 1;
              }

              if idx > expr_start
                && let Some(sir_val) = self.sir_values.pop()
              {
                self.value_stack.pop();
                let val_ty =
                  self.ty_stack.pop().unwrap_or(self.ty_checker.unit_type());

                if let Some(fi) = field_idx {
                  // Unify value type with field type. A literal
                  // takes the field's type first, as it takes
                  // the type of an annotated declaration.
                  let field_ty = field_defs[fi].ty_id;
                  let span = self.tree.spans[expr_start];

                  let val_ty = if self.narrow_literal(sir_val, val_ty, field_ty)
                  {
                    field_ty
                  } else {
                    val_ty
                  };

                  self.ty_checker.unify(field_ty, val_ty, span);

                  field_values[fi] = Some(sir_val);
                }
              }
            } else if idx >= children_end
              || matches!(
                self.tree.nodes[idx].token,
                Token::Comma | Token::RBrace
              )
            {
              // Shorthand: `{ lo, hi }` — field name IS the value.
              if let Some(local) =
                self.lookup_local(fname).map(|l| (l.ty_id, l.sir_value))
              {
                let (var_ty, sir_value) = local;

                let sir_val = match sir_value {
                  Some(sv) => sv,
                  None => {
                    let dst = ValueId(self.sir.next_value_id);
                    self.sir.next_value_id += 1;

                    self.sir.emit(Insn::Load {
                      dst,
                      src: LoadSource::Local(fname),
                      ty_id: var_ty,
                    })
                  }
                };

                if let Some(fi) = field_idx {
                  field_values[fi] = Some(sir_val);
                }
              }
            } else {
              self.report(ErrorKind::ExpectedAssignment, self.tree.spans[idx]);

              while idx < children_end
                && !matches!(
                  self.tree.nodes[idx].token,
                  Token::Comma | Token::RBrace
                )
              {
                idx += 1;
              }
            }
          } else {
            idx += 1;
          }
        }
        _ => idx += 1,
      }
    }

    // A field the literal leaves out takes its declared default.
    // Without one the literal is refused: the field would hold
    // whatever the stack held before, and a nested struct field
    // would point anywhere.
    let mut reported_missing = false;

    let fields = field_values
      .into_iter()
      .zip(&field_defs)
      .map(|(value, field)| {
        if let Some(value) = value {
          return value;
        }

        // Only a field that declares a default has the function
        // looked up: its name is built and interned on each use.
        if field.has_default
          && let Some(default) =
            self.emit_field_default(struct_name, field.name, field.ty_id)
        {
          return default;
        }

        if !reported_missing {
          reported_missing = true;

          self.report(ErrorKind::MissingStructField, self.tree.spans[prev]);
        }

        ValueId(u32::MAX)
      })
      .collect::<Vec<_>>();

    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let sv = self.sir.emit(Insn::StructConstruct {
      dst,
      struct_name,
      fields,
      ty_id,
    });

    // If this construction is being bound to a `pending_decl`
    // (the common `imu p := Box2 { ... }` shape), stash the
    // per-instance concrete field types so the Dot field-
    // access path can look them up later. Without this,
    // field access falls back to the struct's shared
    // declaration types — which still hold the original
    // generic `Ty::Infer(_)` vars.
    if let Some(ref decl) = self.pending_decl {
      let resolved: Vec<TyId> = field_defs
        .iter()
        .map(|f| {
          let r = self.ty_checker.resolve_id(f.ty_id);

          if matches!(self.ty_checker.kind_of(r), Ty::Infer(_)) {
            f.ty_id
          } else {
            r
          }
        })
        .collect();

      if resolved
        .iter()
        .any(|t| !matches!(self.ty_checker.kind_of(*t), Ty::Infer(_)))
      {
        self
          .local_struct_field_tys
          .insert(decl.name.as_u32(), resolved);
      }

      // Resolve each fresh per-instance generic var to
      // its concrete type and stash under the bound
      // local's name. Apply-method dispatch
      // (`execute_dot_method_call`) reads this to drive
      // monomorphization — `b1.get()` reads
      // `local_struct_type_args[b1]` to substitute the
      // method's `$T` against the receiver's args.
      if !generics_with_fresh.is_empty() {
        let type_args: Vec<TyId> = generics_with_fresh
          .iter()
          .map(|(_, fresh)| self.ty_checker.resolve_id(*fresh))
          .collect();

        if type_args
          .iter()
          .any(|t| !matches!(self.ty_checker.kind_of(*t), Ty::Infer(_)))
        {
          self
            .local_struct_type_args
            .insert(decl.name.as_u32(), type_args);
        }
      }
    }

    let rid = self.values.store_runtime(0);

    self.value_stack.push(rid);
    self.ty_stack.push(ty_id);
    self.sir_values.push(sv);

    // Skip past the struct construct block. Brace-balance
    // counted so a nested struct literal (`Outer { n =
    // Inner { a = 2 } }`) doesn't short-circuit on the
    // inner `}` — that left the outer struct's tail
    // tokens (`, }, ;`) inside the enclosing scope's
    // execution loop, closing the function body early
    // and turning the next statement into an "Invalid
    // top-level item".
    let mut skip = brace_idx + 1;
    let mut depth = 1i32;

    while skip < self.tree.nodes.len() {
      match self.tree.nodes[skip].token {
        Token::LBrace => depth += 1,
        Token::RBrace => {
          depth -= 1;

          if depth == 0 {
            skip += 1;
            break;
          }
        }
        _ => {}
      }

      skip += 1;
    }

    self.skip_until = skip;

    true
  }

  /// Executes a struct declaration.
  ///
  /// Parses: `struct Name { field: Type, ... }`
  /// Emits `Insn::StructDef` and registers the struct type.
  /// Executes `type Foo = int;` — registers a type alias.
  fn execute_type_alias(&mut self, start_idx: usize, end_idx: usize) {
    // Extract alias name (first Ident child).
    let name = self
      .tree
      .nodes
      .get(start_idx + 1)
      .filter(|n| n.token == Token::Ident)
      .and_then(|_| self.node_value(start_idx + 1))
      .and_then(|v| match v {
        NodeValue::Symbol(s) => Some(s),
        _ => None,
      });

    let name = match name {
      Some(n) => n,
      None => return,
    };

    self.checker.check_type_name(
      self.interner.get(name),
      self.tree.spans[start_idx + 1],
      self.current_file_id,
    );

    // Save the outer generic-param scope before scanning
    // for `<$T, ...>`. Each `$T` mints a fresh inference
    // var so the body resolution sees `$T` as that var
    // rather than as an undefined name. Restored below.
    let outer_type_params = std::mem::take(&mut self.type_params);
    let mut idx = start_idx + 2;

    if idx < end_idx && self.tree.nodes[idx].token == Token::LAngle {
      idx += 1;

      while idx < end_idx {
        let tok = self.tree.nodes[idx].token;

        if tok == Token::RAngle {
          idx += 1;
          break;
        }

        if tok == Token::Dollar && idx + 1 < end_idx {
          idx += 1;

          if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
            let var = self.ty_checker.fresh_var();

            self.type_params.push((sym, var));
          }
        }

        idx += 1;
      }
    }

    while idx < end_idx && self.tree.nodes[idx].token != Token::Eq {
      idx += 1;
    }

    if idx < end_idx && self.tree.nodes[idx].token == Token::Eq {
      idx += 1;
    }

    // Resolve the body using the unified type-resolver so
    // `$T`, `($T, $T)`, `[]$T`, `Fn($T) -> $T`, and plain
    // names all work the same way.
    let body_ty = self
      .resolve_param_or_return_ty(idx, end_idx)
      .map(|(t, _)| t)
      .unwrap_or_else(|| self.ty_checker.unit_type());

    let param_tys: Vec<TyId> =
      self.type_params.iter().map(|(_, t)| *t).collect();

    self.type_params = outer_type_params;

    self.ty_checker.define_ty_alias(name, body_ty);

    if !param_tys.is_empty() {
      self.generic_aliases.insert(name, (param_tys, body_ty));
    }
  }

  /// Executes `group type Foo = int and Bar = float;`.
  fn execute_group_type(&mut self, start_idx: usize, end_idx: usize) {
    let mut idx = start_idx + 1;

    while idx < end_idx {
      let tok = self.tree.nodes[idx].token;

      if tok == Token::Semicolon {
        break;
      }

      // Each `type` sub-node is a full alias.
      if tok == Token::Type {
        let header = self.tree.nodes[idx];
        let child_end = (header.child_start + header.child_count()) as usize;

        self.execute_type_alias(idx, child_end);

        idx = child_end;

        continue;
      }

      // `and` separator — skip.
      if tok == Token::And {
        idx += 1;

        continue;
      }

      idx += 1;
    }
  }

  fn execute_struct(&mut self, start_idx: usize, end_idx: usize) {
    let fun_span = self.introducer_span(start_idx);

    let name = self
      .tree
      .nodes
      .get(start_idx + 1)
      .filter(|n| n.token == Token::Ident)
      .and_then(|_| self.node_value(start_idx + 1))
      .and_then(|v| match v {
        NodeValue::Symbol(s) => Some(s),
        _ => None,
      });

    let name = match name {
      Some(n) => n,
      None => {
        self.skip_until = end_idx;
        return;
      }
    };

    self.checker.check_type_name(
      self.interner.get(name),
      self.tree.spans[start_idx + 1],
      self.current_file_id,
    );

    let pubness = if self.is_pub(start_idx) {
      Pubness::Yes
    } else {
      Pubness::No
    };

    // Parse optional type parameters: <$T, $A>.
    self.type_params.clear();

    let mut idx = start_idx + 2;

    if idx < end_idx && self.tree.nodes[idx].token == Token::LAngle {
      idx += 1; // skip <

      while idx < end_idx {
        let tok = self.tree.nodes[idx].token;

        if tok == Token::RAngle {
          idx += 1;
          break;
        }

        if tok == Token::Dollar && idx + 1 < end_idx {
          idx += 1;

          if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
            let var = self.ty_checker.fresh_var();

            self.type_params.push((sym, var));
          }
        }

        idx += 1;
      }
    }

    // Skip to LBrace.
    while idx < end_idx && self.tree.nodes[idx].token != Token::LBrace {
      idx += 1;
    }

    if idx < end_idx {
      idx += 1; // skip LBrace
    }

    // Parse fields: name: Type, name: Type = default, ...
    let mut fields: Vec<(Symbol, TyId, bool)> = Vec::new();
    // Default value tree indices: (token, node_index, field_ty).
    let mut default_nodes: Vec<Option<DefaultNode>> = Vec::new();
    // Per-field source spans, parallel to `fields` — the
    // `%% serialize, deserialize.` synth reads these to
    // anchor `DeriveUnsupportedField` diagnostics at the
    // field declaration the user actually wrote.
    let mut field_spans: Vec<Span> = Vec::new();

    while idx < end_idx {
      match self.tree.nodes[idx].token {
        Token::RBrace => break,
        Token::Comma => idx += 1,
        Token::Pub => idx += 1,

        Token::Ident => {
          let field_span = self.tree.spans[idx];
          let fname = self.node_value(idx).and_then(|v| match v {
            NodeValue::Symbol(s) => Some(s),
            _ => None,
          });

          if let Some(fname) = fname {
            self.checker.check_binding_name(
              self.interner.get(fname),
              field_span,
              self.current_file_id,
            );

            idx += 1;

            // Skip colon between name and type.
            if idx < end_idx && self.tree.nodes[idx].token == Token::Colon {
              idx += 1;
            }

            // Field type — delegate to the shared resolver
            // so every shape param/return positions accept
            // (`$T`, primitives, user idents, `[]T`,
            // tuples, `Fn(...)`) works here too. Returning
            // a fresh inference var stays the bail-out for
            // unrecognized shapes.
            let fty = if let Some((ty, next)) =
              self.resolve_param_or_return_ty(idx, end_idx)
            {
              idx = next;
              ty
            } else {
              self.ty_checker.fresh_var()
            };

            // Check for default value: = expr
            let has_default =
              idx < end_idx && self.tree.nodes[idx].token == Token::Eq;

            let default = if has_default {
              idx += 1; // skip =

              let (default, next) = self.field_default_at(idx, end_idx, fty);

              idx = next;
              default
            } else {
              None
            };

            // A default the compiler cannot use is no default: a
            // literal that leaves the field out is then refused.
            let has_default = default.is_some();

            default_nodes.push(default);
            fields.push((fname, fty, has_default));
            field_spans.push(field_span);
          } else {
            idx += 1;
          }
        }
        other if other.is_reserved_word() && !other.is_ty() => {
          // A non-type reserved keyword in field-name position
          // (e.g. `struct S { state: int }`). Without this the
          // field was silently dropped, leaving the struct
          // short a member. Type keywords are excluded — they
          // appear legitimately in a field's type, including as
          // generic arguments (`HashMap<str, str>`), which the
          // field-type resolver may leave for this loop to skip.
          // Skip past `: Type` so the type isn't misreported.
          self.report(ErrorKind::ReservedKeyword, self.tree.spans[idx]);

          idx += 1;

          while idx < end_idx
            && !matches!(
              self.tree.nodes[idx].token,
              Token::Comma | Token::RBrace
            )
          {
            idx += 1;
          }
        }
        _ => idx += 1,
      }
    }

    // Intern struct type.
    let struct_ty_id = self.ty_checker.ty_table.intern_struct(name, &fields);
    let ty_id = self.ty_checker.intern_ty(Ty::Struct(struct_ty_id));

    // A field that holds this struct by value, itself or through
    // other types, gives the struct no finite size.
    if !self.prescan_only {
      for (field, span) in fields.iter().zip(&field_spans) {
        if self.ty_holds_by_value(field.1, name) {
          self.report(ErrorKind::InfiniteType, *span);
        }
      }
    }

    if !self.type_params.is_empty() {
      let params: Vec<TyId> =
        self.type_params.iter().map(|(_, ty)| *ty).collect();

      // The prescan may have declared this struct already. Its
      // stored fields name the type variables of that first
      // pass, so those are the ones to keep.
      self
        .struct_generic_params
        .entry(struct_ty_id.0)
        .or_insert(params);
    }

    // A literal above this declaration may leave a defaulted field
    // out, so the default functions are known from the prescan on.
    // The main pass replaces these records with the emitted ones.
    let defaults = StructDefaults {
      struct_name: name,
      fun_span,
      pubness,
    };

    if self.prescan_only {
      for (field, default) in fields.iter().zip(&default_nodes) {
        if default.is_some() {
          self.declare_field_default(
            &defaults,
            FieldDefault {
              field: field.0,
              ty_id: field.1,
              body_start: 0,
            },
          );
        }
      }

      self.skip_until = end_idx;
      return;
    }

    for (field, default) in fields.iter().zip(&default_nodes) {
      if let Some(default) = default {
        self.emit_field_default_fn(&defaults, field.0, *default);
      }
    }

    self.sir.emit(Insn::StructDef {
      name,
      ty_id,
      fields: fields.clone(),
      pubness,
    });

    // `%% serialize.` / `%% deserialize.` derive — synth
    // `to_json` / `from_json` methods so user code doesn't
    // hand-write the JSON glue. Consumed here so the
    // attribute doesn't leak to the next item.
    let want_serialize = self.has_pending_attribute("serialize");
    let want_deserialize = self.has_pending_attribute("deserialize");

    if want_serialize {
      self.synthesize_to_json(
        name,
        ty_id,
        &fields,
        &field_spans,
        fun_span,
        pubness,
      );
    }

    if want_deserialize {
      self.synthesize_from_json(
        name,
        ty_id,
        &fields,
        &field_spans,
        fun_span,
        pubness,
      );
    }

    // Auto-generate `Type::default()` if all fields have
    // default values. Emits a synthetic FunDef that constructs
    // the struct with the default literals.
    let all_have_defaults =
      !fields.is_empty() && default_nodes.iter().all(|d| d.is_some());

    if all_have_defaults {
      let fn_name_str = format!("{}::default", self.interner.get(name));
      let fn_name = self.interner.intern(&fn_name_str);

      let body_start = (self.sir.instructions.len() + 1) as u32;

      self.sir.emit(Insn::FunDef {
        name: fn_name,
        params: vec![],
        return_ty: ty_id,
        body_start,
        kind: FunctionKind::UserDefined,
        pubness,
        self_kind: SelfKind::None,
        link_name: None,
        owning_pack: self.top_pack,
        span: fun_span,
        is_test: false,
      });

      // Emit default value constants.
      let mut field_sirs = Vec::with_capacity(fields.len());

      for default in default_nodes.iter().flatten() {
        field_sirs.push(self.emit_default_const(*default));
      }

      // Emit StructConstruct + Return.
      let construct_dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      let construct_sv = self.sir.emit(Insn::StructConstruct {
        dst: construct_dst,
        struct_name: name,
        fields: field_sirs,
        ty_id,
      });

      self.sir.emit(Insn::Return {
        value: Some(construct_sv),
        ty_id,
      });

      // Register the synthetic function.
      self.push_fun(FunDef {
        name: fn_name,
        params: vec![],
        return_ty: ty_id,
        body_start,
        kind: FunctionKind::UserDefined,
        pubness,
        type_params: vec![],
        type_param_bounds: Vec::new(),
        bare_fn_param_mask: 0,
        return_type_args: vec![],
        self_kind: SelfKind::None,
        owning_pack: self.top_pack,
        span: fun_span,
        is_test: false,
      });
    }

    self.skip_until = end_idx;
  }

  /// Discover the Json struct's TyId so synthesized
  /// derive methods can refer to it. `None` when
  /// `core::json` isn't imported — derive then becomes a
  /// no-op (user's call site reports `Undefined`).
  /// Desugar `/pattern/flags` to the same SIR a hand-written
  /// `Regex::new("pattern", "flags")` would produce. Missing
  /// `Regex` in scope (no `load core::regex`) reports
  /// `UndefinedVariable` at the literal's span.
  fn emit_regex_lit_call(&mut self, idx: usize, lit_idx: u32) {
    let (pat_sym, flag_sym) = self.literals.regex_literals[lit_idx as usize];

    let Some(regex_sym) = self.interner.symbol("Regex") else {
      self.report(ErrorKind::UndefinedVariable, self.tree.spans[idx]);
      return;
    };
    let Some(regex_struct_id) = self
      .ty_checker
      .ty_table
      .struct_intern_lookup(regex_sym)
      .copied()
    else {
      self.report(ErrorKind::UndefinedVariable, self.tree.spans[idx]);
      return;
    };
    let regex_ty_id = self.ty_checker.intern_ty(Ty::Struct(regex_struct_id));
    let str_ty = self.ty_checker.str_type();

    let pat_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ConstString {
      dst: pat_v,
      symbol: pat_sym,
      ty_id: str_ty,
    });

    let flag_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ConstString {
      dst: flag_v,
      symbol: flag_sym,
      ty_id: str_ty,
    });

    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let callee_name = self.interner.intern("Regex::new");
    let callee_pack = self.callee_pack_of(callee_name);
    let sir_value = self.sir.emit(Insn::Call {
      dst,
      name: callee_name,
      callee_pack,
      args: vec![pat_v, flag_v],
      ty_id: regex_ty_id,
    });

    let value_id = self.values.store_runtime(0);

    self.value_stack.push(value_id);
    self.ty_stack.push(regex_ty_id);
    self.sir_values.push(sir_value);

    self.annotations.push(Annotation {
      node_idx: idx,
      ty_id: regex_ty_id,
    });
  }

  fn json_derive_ctx(&mut self) -> Option<DeriveCtx> {
    let json_sym = self.interner.symbol("Json")?;
    let json_struct_id = self
      .ty_checker
      .ty_table
      .struct_intern_lookup(json_sym)
      .copied()?;
    let json_ty_id = self.ty_checker.intern_ty(Ty::Struct(json_struct_id));

    Some(DeriveCtx {
      json_sym,
      json_ty_id,
      str_ty: self.ty_checker.str_type(),
      int_ty: self.ty_checker.int_type(),
      bool_ty: self.ty_checker.bool_type(),
    })
  }

  /// Pick the interned method name that converts a
  /// field's value to / from a Json. Direction is encoded
  /// by `prefix` (`"from"` for serialize-side, `"as"` for
  /// the deserialize accessor) and `nested_method` (the
  /// recursive call when the field is itself a struct).
  /// `None` means the type is unsupported — the caller
  /// reports `DeriveUnsupportedField` and skips the field.
  /// Returns the `Symbol` directly so the synthesizer
  /// doesn't have to `intern` a `String` it just built.
  fn derive_field_call(
    &mut self,
    field_ty: TyId,
    json_sym: Symbol,
    prefix: &str,
    nested_method: &str,
  ) -> Option<Symbol> {
    let raw = match self.ty_checker.resolve_ty(field_ty) {
      Ty::Int { .. } => format!("Json::{prefix}_int"),
      Ty::Float(_) => format!("Json::{prefix}_f64"),
      Ty::Bool => format!("Json::{prefix}_bool"),
      // Serialize spells str/bytes as `from_string`;
      // deserialize spells them `as_str`. Both round-trip
      // through the same JSON wire shape (a string node)
      // — direction picks the suffix.
      Ty::Str | Ty::Bytes => {
        if prefix == "from" {
          "Json::from_string".to_owned()
        } else {
          "Json::as_str".to_owned()
        }
      }
      Ty::Struct(sid) => {
        let nested_name =
          self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)?;

        // A field of type `Json` would recurse forever —
        // skip and let the user flatten manually.
        if nested_name == json_sym {
          return None;
        }

        format!("{}::{nested_method}", self.interner.get(nested_name))
      }
      _ => return None,
    };

    Some(self.interner.intern(&raw))
  }

  /// VarDef + Store pair — the canonical "bind `value` to
  /// a fresh local slot" emission that synthesized bodies
  /// use everywhere. The VarDef declares the binding;
  /// the Store actually writes the value into the slot so
  /// subsequent `Load(Local)` reads pull the real value.
  fn emit_synth_local(&mut self, name: Symbol, ty_id: TyId, value: ValueId) {
    self.emit_synth_local_with_mutability(name, ty_id, value, Mutability::No);
  }

  /// Same as `emit_synth_local` but pins the binding's
  /// mutability. Synths that *re-assign* the same slot
  /// (e.g. `from_json` writing each candidate variant
  /// into `__derive_result`) must mark the slot mutable so
  /// the codegen routes every Store through the variable's
  /// stack offset; an immutable binding pins the SSA value
  /// at the first store, leaving subsequent assignments
  /// invisible to the loader.
  fn emit_synth_local_with_mutability(
    &mut self,
    name: Symbol,
    ty_id: TyId,
    value: ValueId,
    mutability: Mutability,
  ) {
    self.sir.emit(Insn::VarDef {
      name,
      ty_id,
      init: Some(value),
      mutability,
      pubness: Pubness::No,
    });

    self.sir.emit(Insn::Store { name, value, ty_id });
  }

  /// FunDef envelope + Return + push_fun, shared by every
  /// synthesized function (struct / enum derives, the
  /// auto-`default()`, etc.). Body closure builds the
  /// SIR for the body and returns the ValueId that the
  /// function returns; the helper wraps the boilerplate.
  /// Synthesized bodies always return `Some(ret_v)` —
  /// none of them produce unit today.
  fn with_synth_fun(
    &mut self,
    fn_name: Symbol,
    params: Vec<(Symbol, TyId)>,
    return_ty: TyId,
    pubness: Pubness,
    span: Span,
    build_body: impl FnOnce(&mut Self) -> ValueId,
  ) {
    let body_start = (self.sir.instructions.len() + 1) as u32;

    self.sir.emit(Insn::FunDef {
      name: fn_name,
      params: params.clone(),
      return_ty,
      body_start,
      kind: FunctionKind::UserDefined,
      pubness,
      self_kind: SelfKind::None,
      link_name: None,
      owning_pack: self.top_pack,
      span,
      is_test: false,
    });

    let ret_v = build_body(self);

    self.sir.emit(Insn::Return {
      value: Some(ret_v),
      ty_id: return_ty,
    });

    self.push_fun(FunDef {
      name: fn_name,
      params,
      return_ty,
      body_start,
      kind: FunctionKind::UserDefined,
      pubness,
      type_params: vec![],
      type_param_bounds: Vec::new(),
      bare_fn_param_mask: 0,
      return_type_args: vec![],
      self_kind: SelfKind::None,
      owning_pack: self.top_pack,
      span,
      is_test: false,
    });
  }

  /// Emit the body that produces a `Json` value for one
  /// struct field — primitive / nested-struct via the
  /// builder call, `[]T` via a counted loop pushing onto
  /// a fresh `Json::array()`. Returns the ValueId holding
  /// the resulting Json, or `None` if the field type is
  /// unsupported.
  fn emit_to_json_field_value(
    &mut self,
    field_idx: usize,
    field_name: Symbol,
    field_ty: TyId,
    struct_ty_id: TyId,
    ctx: &DeriveCtx,
  ) -> Option<ValueId> {
    let DeriveCtx {
      json_sym,
      json_ty_id,
      ..
    } = *ctx;
    let resolved = self.ty_checker.resolve_ty(field_ty);

    // Reload self + grab the field value (used by both
    // the scalar and array paths).
    let self_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: self_v,
      src: LoadSource::Param(0),
      ty_id: struct_ty_id,
    });

    let field_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::TupleIndex {
      dst: field_v,
      tuple: self_v,
      index: field_idx as u32,
      ty_id: field_ty,
    });

    match resolved {
      Ty::Array(arr_id) => {
        let elem_ty =
          self.ty_checker.ty_table.array(arr_id).map(|a| a.elem_ty)?;
        let elem_builder =
          self.derive_field_call(elem_ty, json_sym, "from", "to_json")?;

        Some(self.emit_to_json_array(
          field_name,
          field_v,
          field_ty,
          elem_ty,
          elem_builder,
          ctx,
        ))
      }
      _ => {
        let builder =
          self.derive_field_call(field_ty, json_sym, "from", "to_json")?;

        let json_v = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Call {
          dst: json_v,
          name: builder,
          callee_pack: self.callee_pack_of(builder),
          args: vec![field_v],
          ty_id: json_ty_id,
        });

        Some(json_v)
      }
    }
  }

  /// Emit a counted loop that pushes every element of a
  /// zo `[]T` field into a fresh `Json::array()`, then
  /// returns the array handle. Each element flows through
  /// `elem_builder` — primitive (`Json::from_int` etc.)
  /// or recursive (`<Nested>::to_json`).
  fn emit_to_json_array(
    &mut self,
    field_name: Symbol,
    arr_v: ValueId,
    arr_ty: TyId,
    elem_ty: TyId,
    elem_builder: Symbol,
    ctx: &DeriveCtx,
  ) -> ValueId {
    let DeriveCtx {
      json_ty_id,
      int_ty,
      bool_ty,
      ..
    } = *ctx;
    let field_str = self.interner.get(field_name).to_owned();
    let arr_sym = self.interner.intern(&format!("__derive_arr_{field_str}"));
    let ja_sym = self.interner.intern(&format!("__derive_ja_{field_str}"));
    let n_sym = self.interner.intern(&format!("__derive_n_{field_str}"));
    let i_sym = self.interner.intern(&format!("__derive_i_{field_str}"));

    // arr — bind the field value so the in-loop reloads
    // see a stable slot.
    self.emit_synth_local(arr_sym, arr_ty, arr_v);

    // ja = Json::array()
    let ja_init_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let callee_name = self.interner.intern("Json::array");
    let callee_pack = self.callee_pack_of(callee_name);
    self.sir.emit(Insn::Call {
      dst: ja_init_v,
      name: callee_name,
      callee_pack,
      args: vec![],
      ty_id: json_ty_id,
    });

    self.emit_synth_local(ja_sym, json_ty_id, ja_init_v);

    // n = arr.len
    let arr_load_a = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: arr_load_a,
      src: LoadSource::Local(arr_sym),
      ty_id: arr_ty,
    });

    let n_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ArrayLen {
      dst: n_v,
      array: arr_load_a,
      ty_id: int_ty,
      owner: Some(arr_sym),
    });

    self.emit_synth_local(n_sym, int_ty, n_v);

    // i = 0
    let zero_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ConstInt {
      dst: zero_v,
      value: 0,
      ty_id: int_ty,
    });

    self.emit_synth_local(i_sym, int_ty, zero_v);

    let start_label = self.sir.next_label();
    let end_label = self.sir.next_label();

    self.sir.emit(Insn::Label { id: start_label });

    // cond: i < n
    let i_load = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: i_load,
      src: LoadSource::Local(i_sym),
      ty_id: int_ty,
    });

    let n_load = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: n_load,
      src: LoadSource::Local(n_sym),
      ty_id: int_ty,
    });

    let cond_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::BinOp {
      dst: cond_v,
      op: BinOp::Lt,
      lhs: i_load,
      rhs: n_load,
      ty_id: bool_ty,
    });

    self.sir.emit(Insn::BranchIfNot {
      cond: cond_v,
      target: end_label,
    });

    // elem = arr[i]
    let arr_load_b = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: arr_load_b,
      src: LoadSource::Local(arr_sym),
      ty_id: arr_ty,
    });

    let i_load_b = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: i_load_b,
      src: LoadSource::Local(i_sym),
      ty_id: int_ty,
    });

    let elem_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ArrayIndex {
      dst: elem_v,
      array: arr_load_b,
      index: i_load_b,
      ty_id: elem_ty,
      owner: None,
    });

    // elem_json = elem_builder(elem)
    let elem_json_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Call {
      dst: elem_json_v,
      name: elem_builder,
      callee_pack: self.callee_pack_of(elem_builder),
      args: vec![elem_v],
      ty_id: json_ty_id,
    });

    // Json::push(ja, elem_json)
    let ja_load = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: ja_load,
      src: LoadSource::Local(ja_sym),
      ty_id: json_ty_id,
    });

    let push_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let callee_name = self.interner.intern("Json::push");
    let callee_pack = self.callee_pack_of(callee_name);
    self.sir.emit(Insn::Call {
      dst: push_dst,
      name: callee_name,
      callee_pack,
      args: vec![ja_load, elem_json_v],
      ty_id: bool_ty,
    });

    // i = i + 1
    let i_load_c = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: i_load_c,
      src: LoadSource::Local(i_sym),
      ty_id: int_ty,
    });

    let one_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ConstInt {
      dst: one_v,
      value: 1,
      ty_id: int_ty,
    });

    let next_i = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::BinOp {
      dst: next_i,
      op: BinOp::Add,
      lhs: i_load_c,
      rhs: one_v,
      ty_id: int_ty,
    });

    self.sir.emit(Insn::Store {
      name: i_sym,
      value: next_i,
      ty_id: int_ty,
    });

    self.sir.emit(Insn::Jump {
      target: start_label,
    });

    self.sir.emit(Insn::Label { id: end_label });

    // Final reload of `ja` — the caller uses this as the
    // Json value to attach to the parent object.
    let ja_final = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: ja_final,
      src: LoadSource::Local(ja_sym),
      ty_id: json_ty_id,
    });

    ja_final
  }

  /// `%% serialize.` for `enum`. Externally-tagged shape:
  /// `{"VariantName": payload_json}`. Unit variants emit
  /// `{"VariantName": null}`; single-payload variants emit
  /// `{"VariantName": <payload>}`. Multi-payload / named-
  /// payload variants are accepted but treated as unit
  /// (payload = null) — the multi-payload encoding is a
  /// follow-up.
  fn synthesize_enum_to_json(
    &mut self,
    enum_name: Symbol,
    enum_ty_id: TyId,
    variants: &[(Symbol, u32, Vec<TyId>)],
    fun_span: Span,
    pubness: Pubness,
  ) {
    let Some(ctx) = self.json_derive_ctx() else {
      return;
    };
    let DeriveCtx {
      json_sym,
      json_ty_id,
      str_ty,
      int_ty,
      bool_ty,
    } = ctx;
    let self_sym = self.interner.intern("self");
    let out_sym = self.interner.intern("__derive_out");
    let disc_sym = self.interner.intern("__derive_disc");

    let fn_name_str = format!("{}::to_json", self.interner.get(enum_name));
    let fn_name = self.interner.intern(&fn_name_str);

    self.with_synth_fun(
      fn_name,
      vec![(self_sym, enum_ty_id)],
      json_ty_id,
      pubness,
      fun_span,
      |this| {
        // out = Json::object()
        let out_init = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        let callee_name = this.interner.intern("Json::object");
        let callee_pack = this.callee_pack_of(callee_name);
        this.sir.emit(Insn::Call {
          dst: out_init,
          name: callee_name,
          callee_pack,
          args: vec![],
          ty_id: json_ty_id,
        });
        this.emit_synth_local(out_sym, json_ty_id, out_init);

        // disc = TupleIndex(self, 0)
        let self_load = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::Load {
          dst: self_load,
          src: LoadSource::Param(0),
          ty_id: enum_ty_id,
        });

        let disc_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::TupleIndex {
          dst: disc_v,
          tuple: self_load,
          index: 0,
          ty_id: int_ty,
        });
        this.emit_synth_local(disc_sym, int_ty, disc_v);

        let end_label = this.sir.next_label();

        for &(variant_name, discriminant, ref payload_tys) in variants {
          let next_label = this.sir.next_label();

          // if disc != N -> next
          let disc_load = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::Load {
            dst: disc_load,
            src: LoadSource::Local(disc_sym),
            ty_id: int_ty,
          });

          let const_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::ConstInt {
            dst: const_v,
            value: discriminant as u64,
            ty_id: int_ty,
          });

          let cmp_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          // BinOp.ty_id is the OPERAND type — codegen
          // reads it to pick the int/float/str compare
          // path. Pass `int_ty` for the discriminant
          // equality.
          this.sir.emit(Insn::BinOp {
            dst: cmp_v,
            op: BinOp::Eq,
            lhs: disc_load,
            rhs: const_v,
            ty_id: int_ty,
          });

          this.sir.emit(Insn::BranchIfNot {
            cond: cmp_v,
            target: next_label,
          });

          // Body — build payload Json.
          let payload_v = this.emit_enum_to_json_payload(
            enum_ty_id,
            payload_tys,
            json_sym,
            json_ty_id,
          );

          // key = variant name
          let key_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::ConstString {
            dst: key_v,
            symbol: variant_name,
            ty_id: str_ty,
          });

          // out.set(key, payload)
          let out_load = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::Load {
            dst: out_load,
            src: LoadSource::Local(out_sym),
            ty_id: json_ty_id,
          });

          let set_dst = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          let callee_name = this.interner.intern("Json::set");
          let callee_pack = this.callee_pack_of(callee_name);
          this.sir.emit(Insn::Call {
            dst: set_dst,
            name: callee_name,
            callee_pack,
            args: vec![out_load, key_v, payload_v],
            ty_id: bool_ty,
          });

          this.sir.emit(Insn::Jump { target: end_label });
          this.sir.emit(Insn::Label { id: next_label });
        }

        this.sir.emit(Insn::Label { id: end_label });

        let ret_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::Load {
          dst: ret_v,
          src: LoadSource::Local(out_sym),
          ty_id: json_ty_id,
        });

        ret_v
      },
    );
  }

  /// Build the Json payload for one enum variant being
  /// serialized. Unit (`payload_tys.is_empty()`) and
  /// multi-payload variants emit `Json::null()`; single-
  /// payload variants emit `Json::from_<T>(self.payload)`.
  fn emit_enum_to_json_payload(
    &mut self,
    enum_ty_id: TyId,
    payload_tys: &[TyId],
    json_sym: Symbol,
    json_ty_id: TyId,
  ) -> ValueId {
    if payload_tys.len() == 1 {
      let elem_ty = payload_tys[0];
      if let Some(builder) =
        self.derive_field_call(elem_ty, json_sym, "from", "to_json")
      {
        // self_load + TupleIndex(1) for the payload.
        let self_load = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Load {
          dst: self_load,
          src: LoadSource::Param(0),
          ty_id: enum_ty_id,
        });

        let payload_v = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::TupleIndex {
          dst: payload_v,
          tuple: self_load,
          index: 1,
          ty_id: elem_ty,
        });

        let json_v = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Call {
          dst: json_v,
          name: builder,
          callee_pack: self.callee_pack_of(builder),
          args: vec![payload_v],
          ty_id: json_ty_id,
        });
        return json_v;
      }
    }

    // Unit variant — and the multi-payload / unsupported
    // fallback. Multi-payload expansion (arrays / inner
    // objects) is a follow-up.
    let null_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let callee_name = self.interner.intern("Json::null");
    let callee_pack = self.callee_pack_of(callee_name);
    self.sir.emit(Insn::Call {
      dst: null_v,
      name: callee_name,
      callee_pack,
      args: vec![],
      ty_id: json_ty_id,
    });
    null_v
  }

  /// `%% deserialize.` for `enum`. Reads the single key
  /// from the externally-tagged JSON object, compares it
  /// against every variant name, and constructs the
  /// matching variant. Unsupported / unrecognized tags
  /// fall through to the first variant — best-effort
  /// until the unsupported-tag diagnostic lands.
  fn synthesize_enum_from_json(
    &mut self,
    enum_name: Symbol,
    enum_ty_id: TyId,
    variants: &[(Symbol, u32, Vec<TyId>)],
    fun_span: Span,
    pubness: Pubness,
  ) {
    if variants.is_empty() {
      return;
    }

    let Some(ctx) = self.json_derive_ctx() else {
      return;
    };
    let DeriveCtx {
      json_ty_id,
      str_ty,
      int_ty,
      ..
    } = ctx;
    let j_param_sym = self.interner.intern("j");
    let j_local_sym = self.interner.intern("__derive_j");
    let result_sym = self.interner.intern("__derive_result");

    let fn_name_str = format!("{}::from_json", self.interner.get(enum_name));
    let fn_name = self.interner.intern(&fn_name_str);

    self.with_synth_fun(
      fn_name,
      vec![(j_param_sym, json_ty_id)],
      enum_ty_id,
      pubness,
      fun_span,
      |this| {
        // j bound to local.
        let j_init = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::Load {
          dst: j_init,
          src: LoadSource::Param(0),
          ty_id: json_ty_id,
        });
        this.emit_synth_local(j_local_sym, json_ty_id, j_init);

        // Initialize result to the first variant (acts as
        // the fallback if no variant key matches). For
        // variants with a payload, use type-default
        // placeholders; they're shadowed by every branch
        // that does match.
        let (_, first_disc, first_payloads) = &variants[0];
        let init_v = this.emit_enum_default_construct(
          enum_name,
          enum_ty_id,
          *first_disc,
          first_payloads,
        );
        // Mutable — the result is re-assigned by every
        // matched variant branch below. Without
        // `Mutability::Yes` the codegen pins the SSA value
        // at the first Store, so later assignments never
        // reach the slot the final Load reads from.
        this.emit_synth_local_with_mutability(
          result_sym,
          enum_ty_id,
          init_v,
          Mutability::Yes,
        );

        let end_label = this.sir.next_label();

        // key = j.key_at(0)
        let j_load = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::Load {
          dst: j_load,
          src: LoadSource::Local(j_local_sym),
          ty_id: json_ty_id,
        });

        let zero_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::ConstInt {
          dst: zero_v,
          value: 0,
          ty_id: int_ty,
        });

        let key_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        let callee_name = this.interner.intern("Json::key_at");
        let callee_pack = this.callee_pack_of(callee_name);
        this.sir.emit(Insn::Call {
          dst: key_v,
          name: callee_name,
          callee_pack,
          args: vec![j_load, zero_v],
          ty_id: str_ty,
        });

        let key_sym = this.interner.intern("__derive_key");
        this.emit_synth_local(key_sym, str_ty, key_v);

        for &(variant_name, discriminant, ref payload_tys) in variants {
          let next_label = this.sir.next_label();

          // if key != variant_name -> next
          let key_load = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::Load {
            dst: key_load,
            src: LoadSource::Local(key_sym),
            ty_id: str_ty,
          });

          let variant_str_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::ConstString {
            dst: variant_str_v,
            symbol: variant_name,
            ty_id: str_ty,
          });

          let cmp_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          // BinOp.ty_id is the OPERAND type, not the
          // result — codegen reads it to dispatch on
          // str/float/int. Pass `str_ty` so the str-
          // equality path fires; otherwise the compare
          // degrades to pointer-equality and `__derive_key`
          // (heap-allocated from `Json::key_at`) never
          // matches the literal variant name.
          this.sir.emit(Insn::BinOp {
            dst: cmp_v,
            op: BinOp::Eq,
            lhs: key_load,
            rhs: variant_str_v,
            ty_id: str_ty,
          });

          this.sir.emit(Insn::BranchIfNot {
            cond: cmp_v,
            target: next_label,
          });

          // Build the variant.
          let enum_ctx = EnumFromJsonCtx {
            enum_name,
            enum_ty_id,
            j_local_sym,
          };
          let constructed_v = this.emit_enum_from_json_construct(
            discriminant,
            variant_name,
            payload_tys,
            &enum_ctx,
            &ctx,
          );

          this.sir.emit(Insn::Store {
            name: result_sym,
            value: constructed_v,
            ty_id: enum_ty_id,
          });

          this.sir.emit(Insn::Jump { target: end_label });
          this.sir.emit(Insn::Label { id: next_label });
        }

        this.sir.emit(Insn::Label { id: end_label });

        let ret_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::Load {
          dst: ret_v,
          src: LoadSource::Local(result_sym),
          ty_id: enum_ty_id,
        });

        ret_v
      },
    );
  }

  /// Default-construct one enum variant for `from_json`'s
  /// fallback slot. Picks zero / false / "" for each
  /// payload field; the resulting value is immediately
  /// overwritten by whichever variant branch actually
  /// matches the JSON tag.
  fn emit_enum_default_construct(
    &mut self,
    enum_name: Symbol,
    enum_ty_id: TyId,
    discriminant: u32,
    payload_tys: &[TyId],
  ) -> ValueId {
    let mut fields = Vec::with_capacity(payload_tys.len());

    for payload_ty in payload_tys {
      let v = self.emit_default_value_for(*payload_ty);
      fields.push(v);
    }

    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::EnumConstruct {
      dst,
      enum_name,
      variant: discriminant,
      fields,
      ty_id: enum_ty_id,
    });
    dst
  }

  /// Emit a "zero" SIR value matching `ty_id`. Used to
  /// fill enum-variant fallback slots and any other
  /// placeholder a synth needs. Unsupported types fall
  /// back to a zero-int — the value is never observed in
  /// well-formed programs (gets overwritten by the real
  /// branch).
  fn emit_default_value_for(&mut self, ty_id: TyId) -> ValueId {
    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let resolved = self.ty_checker.resolve_ty(ty_id);

    match resolved {
      Ty::Float(_) => self.sir.emit(Insn::ConstFloat {
        dst,
        value: 0.0,
        ty_id,
      }),
      Ty::Bool => self.sir.emit(Insn::ConstBool {
        dst,
        value: false,
        ty_id,
      }),
      Ty::Str | Ty::Bytes => {
        let empty_sym = self.interner.intern("");
        self.sir.emit(Insn::ConstString {
          dst,
          symbol: empty_sym,
          ty_id,
        })
      }
      _ => self.sir.emit(Insn::ConstInt {
        dst,
        value: 0,
        ty_id,
      }),
    };

    dst
  }

  /// Build an enum variant from the matched JSON branch.
  /// Unit variants get a zero-field `EnumConstruct`; one-
  /// payload variants pull `j.get(variant_name)` through
  /// the per-type accessor and feed it into the
  /// `EnumConstruct`. Multi-payload variants currently
  /// reuse the default-construct.
  fn emit_enum_from_json_construct(
    &mut self,
    discriminant: u32,
    variant_name: Symbol,
    payload_tys: &[TyId],
    enum_ctx: &EnumFromJsonCtx,
    ctx: &DeriveCtx,
  ) -> ValueId {
    let EnumFromJsonCtx {
      enum_name,
      enum_ty_id,
      j_local_sym,
    } = *enum_ctx;
    let DeriveCtx {
      json_sym,
      json_ty_id,
      str_ty,
      ..
    } = *ctx;
    if payload_tys.len() == 1 {
      let elem_ty = payload_tys[0];

      if let Some(accessor) =
        self.derive_field_call(elem_ty, json_sym, "as", "from_json")
      {
        // Pull the payload Json sub-value out of j under
        // the variant-name key, then run the accessor.
        //
        // Every call result is bound to a fresh local with
        // VarDef + Store + reloaded via Load before its
        // next use. Without the bindings the codegen would
        // see `EnumConstruct(payload_v)` where `payload_v`
        // is directly the second Call's SSA dst: the
        // register the allocator picked for that SSA value
        // is the call's X0 return; on certain layouts the
        // EnumConstruct's payload store reads from X0 AFTER
        // a `mov X16, #variant` clobbered no GPR but the
        // register allocator's "spill across next call"
        // logic still emitted a stale spill, leaving the
        // payload slot zeroed. Mirrors how user-written zo
        // (`imu sub = j.get(k); imu v = sub.as_int(); enum
        // ::Circle(v)`) lowers — each call binds a local and
        // the EnumConstruct reads the payload via Load.
        let j_load = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Load {
          dst: j_load,
          src: LoadSource::Local(j_local_sym),
          ty_id: json_ty_id,
        });

        let key_v = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::ConstString {
          dst: key_v,
          symbol: variant_name,
          ty_id: str_ty,
        });

        let payload_json_v = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        let callee_name = self.interner.intern("Json::get");
        let callee_pack = self.callee_pack_of(callee_name);
        self.sir.emit(Insn::Call {
          dst: payload_json_v,
          name: callee_name,
          callee_pack,
          args: vec![j_load, key_v],
          ty_id: json_ty_id,
        });

        let sub_sym = self.interner.intern("__derive_sub");
        self.emit_synth_local(sub_sym, json_ty_id, payload_json_v);

        let sub_reload = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Load {
          dst: sub_reload,
          src: LoadSource::Local(sub_sym),
          ty_id: json_ty_id,
        });

        let payload_v = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Call {
          dst: payload_v,
          name: accessor,
          callee_pack: self.callee_pack_of(accessor),
          args: vec![sub_reload],
          ty_id: elem_ty,
        });

        let value_sym = self.interner.intern("__derive_value");
        self.emit_synth_local(value_sym, elem_ty, payload_v);

        let value_reload = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Load {
          dst: value_reload,
          src: LoadSource::Local(value_sym),
          ty_id: elem_ty,
        });

        let dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::EnumConstruct {
          dst,
          enum_name,
          variant: discriminant,
          fields: vec![value_reload],
          ty_id: enum_ty_id,
        });
        return dst;
      }
    }

    // Unit variant — and the multi-payload fallback.
    self.emit_enum_default_construct(
      enum_name,
      enum_ty_id,
      discriminant,
      payload_tys,
    )
  }

  /// `%% serialize.` derive — synthesize a
  /// `<Type>::to_json(self) -> Json` method that maps the
  /// struct's fields to JSON object entries using the
  /// `core::json` builder API. Emits the same SIR shape a
  /// hand-written `apply Type { pub fun to_json(self) ->
  /// Json {...} }` would produce.
  ///
  /// Primitive fields (`int` / `float` / `bool` / `str` /
  /// `bytes`), nested struct fields, `[]T` array fields
  /// (with primitive / nested-struct elements), and enum
  /// fields all flow through.
  fn synthesize_to_json(
    &mut self,
    type_name: Symbol,
    struct_ty_id: TyId,
    fields: &[(Symbol, TyId, bool)],
    field_spans: &[Span],
    fun_span: Span,
    pubness: Pubness,
  ) {
    let Some(ctx) = self.json_derive_ctx() else {
      return;
    };
    let json_ty_id = ctx.json_ty_id;
    let str_ty = ctx.str_ty;
    let bool_ty = ctx.bool_ty;
    let self_sym = self.interner.intern("self");

    let fn_name_str = format!("{}::to_json", self.interner.get(type_name));
    let fn_name = self.interner.intern(&fn_name_str);
    let out_sym = self.interner.intern("__derive_out");
    let file_id = self.current_file_id;

    self.with_synth_fun(
      fn_name,
      vec![(self_sym, struct_ty_id)],
      json_ty_id,
      pubness,
      fun_span,
      |this| {
        // out = Json::object();  (bind to a local — the
        // value lives in a stable slot across the per-
        // field Json calls.)
        let out_init_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        let callee_name = this.interner.intern("Json::object");
        let callee_pack = this.callee_pack_of(callee_name);
        this.sir.emit(Insn::Call {
          dst: out_init_v,
          name: callee_name,
          callee_pack,
          args: vec![],
          ty_id: json_ty_id,
        });

        this.emit_synth_local(out_sym, json_ty_id, out_init_v);

        for (idx, (field_name, field_ty, _has_default)) in
          fields.iter().enumerate()
        {
          // Produce a Json value for this field. Primitives
          // / nested structs go through `emit_to_json_scalar`;
          // `[]T` fields take the loop path and produce a
          // `Json::array`. Unsupported field types report
          // `DeriveUnsupportedField` anchored at the field
          // declaration, then skip the field — partial
          // output is better than a broken function body,
          // and the error stops the build.
          let Some(json_v) = this.emit_to_json_field_value(
            idx,
            *field_name,
            *field_ty,
            struct_ty_id,
            &ctx,
          ) else {
            let span = field_spans.get(idx).copied().unwrap_or(fun_span);

            report_error(Error::with_file(
              ErrorKind::DeriveUnsupportedField,
              span,
              file_id,
            ));

            continue;
          };

          // Key literal — the field name as a `str`.
          let key_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::ConstString {
            dst: key_v,
            symbol: *field_name,
            ty_id: str_ty,
          });

          // Reload `out` from its local slot per iteration —
          // matches what `out.set(...)` lowers to in hand-
          // written code and keeps the receiver alive across
          // the from_<ty> call's clobber set.
          let out_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::Load {
            dst: out_v,
            src: LoadSource::Local(out_sym),
            ty_id: json_ty_id,
          });

          // Json::set(out, key, val) — return ignored.
          let set_v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          let callee_name = this.interner.intern("Json::set");
          let callee_pack = this.callee_pack_of(callee_name);
          this.sir.emit(Insn::Call {
            dst: set_v,
            name: callee_name,
            callee_pack,
            args: vec![out_v, key_v, json_v],
            ty_id: bool_ty,
          });
        }

        // Final load — the helper emits Return on the
        // returned ValueId.
        let ret_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::Load {
          dst: ret_v,
          src: LoadSource::Local(out_sym),
          ty_id: json_ty_id,
        });

        ret_v
      },
    );
  }

  /// Emit the body that produces a field value for one
  /// struct field during `from_json`. Primitives /
  /// nested-struct go through the `Json::as_*` /
  /// `<Nested>::from_json` accessor. `[]T` fields take
  /// the loop path: read the JSON sub-array, walk every
  /// index, push each element onto a fresh `[]T`.
  /// Returns the ValueId holding the reconstructed field
  /// value, or `None` for unsupported shapes.
  fn emit_from_json_field_value(
    &mut self,
    field_name: Symbol,
    field_ty: TyId,
    j_local_sym: Symbol,
    ctx: &DeriveCtx,
  ) -> Option<ValueId> {
    let DeriveCtx {
      json_sym,
      json_ty_id,
      str_ty,
      ..
    } = *ctx;
    // Load j + read the field's Json sub-value (used by
    // every arm).
    let j_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: j_v,
      src: LoadSource::Local(j_local_sym),
      ty_id: json_ty_id,
    });

    let key_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ConstString {
      dst: key_v,
      symbol: field_name,
      ty_id: str_ty,
    });

    let field_json_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let callee_name = self.interner.intern("Json::get");
    let callee_pack = self.callee_pack_of(callee_name);
    self.sir.emit(Insn::Call {
      dst: field_json_v,
      name: callee_name,
      callee_pack,
      args: vec![j_v, key_v],
      ty_id: json_ty_id,
    });

    let resolved = self.ty_checker.resolve_ty(field_ty);

    match resolved {
      Ty::Array(arr_id) => {
        let elem_ty =
          self.ty_checker.ty_table.array(arr_id).map(|a| a.elem_ty)?;
        let elem_accessor =
          self.derive_field_call(elem_ty, json_sym, "as", "from_json")?;

        Some(self.emit_from_json_array(
          field_name,
          field_json_v,
          field_ty,
          elem_ty,
          elem_accessor,
          ctx,
        ))
      }
      _ => {
        let accessor =
          self.derive_field_call(field_ty, json_sym, "as", "from_json")?;

        let field_val_v = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;
        self.sir.emit(Insn::Call {
          dst: field_val_v,
          name: accessor,
          callee_pack: self.callee_pack_of(accessor),
          args: vec![field_json_v],
          ty_id: field_ty,
        });

        Some(field_val_v)
      }
    }
  }

  /// Emit a counted loop that reads every element of a
  /// `Json` array and pushes the decoded value onto a
  /// fresh `[]T`. Returns the final array ValueId for
  /// the caller to feed into StructConstruct.
  fn emit_from_json_array(
    &mut self,
    field_name: Symbol,
    arr_json_v: ValueId,
    arr_ty: TyId,
    elem_ty: TyId,
    elem_accessor: Symbol,
    ctx: &DeriveCtx,
  ) -> ValueId {
    let DeriveCtx {
      json_ty_id,
      int_ty,
      bool_ty,
      ..
    } = *ctx;
    let field_str = self.interner.get(field_name).to_owned();
    let arrj_sym = self.interner.intern(&format!("__derive_arrj_{field_str}"));
    let dest_sym = self.interner.intern(&format!("__derive_dest_{field_str}"));
    let n_sym = self.interner.intern(&format!("__derive_n_{field_str}"));
    let i_sym = self.interner.intern(&format!("__derive_i_{field_str}"));

    // Bind the JSON array handle to a local so per-iter
    // reloads see a stable slot.
    self.emit_synth_local(arrj_sym, json_ty_id, arr_json_v);

    // n = arr_json.len()
    let arrj_load = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: arrj_load,
      src: LoadSource::Local(arrj_sym),
      ty_id: json_ty_id,
    });

    let n_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let callee_name = self.interner.intern("Json::len");
    let callee_pack = self.callee_pack_of(callee_name);
    self.sir.emit(Insn::Call {
      dst: n_v,
      name: callee_name,
      callee_pack,
      args: vec![arrj_load],
      ty_id: int_ty,
    });

    self.emit_synth_local(n_sym, int_ty, n_v);

    // dest: []T = [] — fresh empty array bound to a local
    // so the in-loop ArrayPush mutates a stable slot.
    let dest_init = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ArrayLiteral {
      dst: dest_init,
      elements: vec![],
      ty_id: arr_ty,
    });

    self.emit_synth_local(dest_sym, arr_ty, dest_init);

    // i = 0
    let zero_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ConstInt {
      dst: zero_v,
      value: 0,
      ty_id: int_ty,
    });

    self.emit_synth_local(i_sym, int_ty, zero_v);

    let start_label = self.sir.next_label();
    let end_label = self.sir.next_label();

    self.sir.emit(Insn::Label { id: start_label });

    // cond: i < n
    let i_load_a = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: i_load_a,
      src: LoadSource::Local(i_sym),
      ty_id: int_ty,
    });

    let n_load = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: n_load,
      src: LoadSource::Local(n_sym),
      ty_id: int_ty,
    });

    let cond_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::BinOp {
      dst: cond_v,
      op: BinOp::Lt,
      lhs: i_load_a,
      rhs: n_load,
      ty_id: bool_ty,
    });

    self.sir.emit(Insn::BranchIfNot {
      cond: cond_v,
      target: end_label,
    });

    // elem_json = Json::get_at(arr_json, i)
    let arrj_load_b = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: arrj_load_b,
      src: LoadSource::Local(arrj_sym),
      ty_id: json_ty_id,
    });

    let i_load_b = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: i_load_b,
      src: LoadSource::Local(i_sym),
      ty_id: int_ty,
    });

    let elem_json_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    let callee_name = self.interner.intern("Json::get_at");
    let callee_pack = self.callee_pack_of(callee_name);
    self.sir.emit(Insn::Call {
      dst: elem_json_v,
      name: callee_name,
      callee_pack,
      args: vec![arrj_load_b, i_load_b],
      ty_id: json_ty_id,
    });

    // elem = elem_accessor(elem_json)
    let elem_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Call {
      dst: elem_v,
      name: elem_accessor,
      callee_pack: self.callee_pack_of(elem_accessor),
      args: vec![elem_json_v],
      ty_id: elem_ty,
    });

    // dest.push(elem)
    let dest_load = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: dest_load,
      src: LoadSource::Local(dest_sym),
      ty_id: arr_ty,
    });

    self.sir.emit(Insn::ArrayPush {
      array: dest_load,
      value: elem_v,
      ty_id: elem_ty,
      owner: Some(dest_sym),
    });

    // i = i + 1
    let i_load_c = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: i_load_c,
      src: LoadSource::Local(i_sym),
      ty_id: int_ty,
    });

    let one_v = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::ConstInt {
      dst: one_v,
      value: 1,
      ty_id: int_ty,
    });

    let next_i = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::BinOp {
      dst: next_i,
      op: BinOp::Add,
      lhs: i_load_c,
      rhs: one_v,
      ty_id: int_ty,
    });

    self.sir.emit(Insn::Store {
      name: i_sym,
      value: next_i,
      ty_id: int_ty,
    });

    self.sir.emit(Insn::Jump {
      target: start_label,
    });

    self.sir.emit(Insn::Label { id: end_label });

    // Final reload of `dest` — return to the caller.
    let dest_final = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;
    self.sir.emit(Insn::Load {
      dst: dest_final,
      src: LoadSource::Local(dest_sym),
      ty_id: arr_ty,
    });

    dest_final
  }

  /// `%% deserialize.` derive — synthesize a
  /// `<Type>::from_json(j: Json) -> Self` method that
  /// reconstructs the struct from a JSON object via the
  /// `core::json` accessor API. Mirror of
  /// `synthesize_to_json` — same set of supported field
  /// types: primitives, nested structs, and `[]T`.
  fn synthesize_from_json(
    &mut self,
    type_name: Symbol,
    struct_ty_id: TyId,
    fields: &[(Symbol, TyId, bool)],
    field_spans: &[Span],
    fun_span: Span,
    pubness: Pubness,
  ) {
    let Some(ctx) = self.json_derive_ctx() else {
      return;
    };
    let json_ty_id = ctx.json_ty_id;
    let j_param_sym = self.interner.intern("j");
    let j_local_sym = self.interner.intern("__derive_j");

    let fn_name_str = format!("{}::from_json", self.interner.get(type_name));
    let fn_name = self.interner.intern(&fn_name_str);
    let file_id = self.current_file_id;

    self.with_synth_fun(
      fn_name,
      vec![(j_param_sym, json_ty_id)],
      struct_ty_id,
      pubness,
      fun_span,
      |this| {
        // j (param 0) bound to a local slot so each
        // `Json::get(j, ...)` re-reads from a stable
        // place across the surrounding accessor calls.
        let j_init_v = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::Load {
          dst: j_init_v,
          src: LoadSource::Param(0),
          ty_id: json_ty_id,
        });

        this.emit_synth_local(j_local_sym, json_ty_id, j_init_v);

        // Per-field local symbols: each Json accessor's
        // result is bound to its own slot so the value
        // survives the surrounding Json::get / Json::as_*
        // calls before StructConstruct reads them all
        // back. Without the bindings, regalloc has to
        // spill/reload across every call manually — and
        // missing a spill silently swaps a later call's
        // return register over an earlier field.
        let mut field_locals: Vec<(Symbol, TyId)> =
          Vec::with_capacity(fields.len());

        for (field_idx, (field_name, field_ty, _has_default)) in
          fields.iter().enumerate()
        {
          let Some(field_val_v) = this.emit_from_json_field_value(
            *field_name,
            *field_ty,
            j_local_sym,
            &ctx,
          ) else {
            let span = field_spans.get(field_idx).copied().unwrap_or(fun_span);

            report_error(Error::with_file(
              ErrorKind::DeriveUnsupportedField,
              span,
              file_id,
            ));

            continue;
          };

          // Bind the accessor result to a per-field local
          // — `__derive_field_<original>` keeps debug SIR
          // dumps readable.
          let local_sym = {
            let s =
              format!("__derive_field_{}", this.interner.get(*field_name));
            this.interner.intern(&s)
          };

          this.emit_synth_local(local_sym, *field_ty, field_val_v);
          field_locals.push((local_sym, *field_ty));
        }

        // Reload every field-local into a fresh ValueId
        // immediately before StructConstruct so all values
        // are live in the same instruction window.
        let mut field_vals: Vec<ValueId> =
          Vec::with_capacity(field_locals.len());

        for (local_sym, field_ty) in &field_locals {
          let v = ValueId(this.sir.next_value_id);
          this.sir.next_value_id += 1;
          this.sir.emit(Insn::Load {
            dst: v,
            src: LoadSource::Local(*local_sym),
            ty_id: *field_ty,
          });
          field_vals.push(v);
        }

        // StructConstruct from the accessor results.
        let construct_dst = ValueId(this.sir.next_value_id);
        this.sir.next_value_id += 1;
        this.sir.emit(Insn::StructConstruct {
          dst: construct_dst,
          struct_name: type_name,
          fields: field_vals,
          ty_id: struct_ty_id,
        });

        construct_dst
      },
    );
  }

  /// Executes `abstract Name { fun method(self) -> Type; }`
  ///
  /// Parses method signatures (no bodies) and registers
  /// the abstract definition. Methods end with `;`.
  fn execute_abstract(&mut self, start_idx: usize, end_idx: usize) {
    // Parse abstract name.
    let name = match self
      .tree
      .nodes
      .get(start_idx + 1)
      .filter(|n| n.token == Token::Ident)
      .and_then(|_| self.node_value(start_idx + 1))
    {
      Some(NodeValue::Symbol(s)) => s,
      _ => {
        self.skip_until = end_idx;
        return;
      }
    };

    // Find LBrace.
    let mut idx = start_idx + 2;

    while idx < end_idx && self.tree.nodes[idx].token != Token::LBrace {
      idx += 1;
    }

    if idx < end_idx {
      idx += 1; // skip LBrace
    }

    // Parse method signatures.
    let mut methods = Vec::new();

    while idx < end_idx {
      let tok = self.tree.nodes[idx].token;

      if tok == Token::RBrace {
        break;
      }

      // Each method: Fun Ident LParen params RParen
      //              [ Arrow Type ] Semicolon
      if tok == Token::Fun {
        idx += 1; // skip Fun

        // Method name.
        let method_name =
          if idx < end_idx && self.tree.nodes[idx].token == Token::Ident {
            let sym = self.node_value(idx).and_then(|v| match v {
              NodeValue::Symbol(s) => Some(s),
              _ => None,
            });

            if let Some(sym) = sym {
              self.checker.check_binding_name(
                self.interner.get(sym),
                self.tree.spans[idx],
                self.current_file_id,
              );
            }

            idx += 1;
            sym
          } else {
            None
          };

        // Skip LParen.
        if idx < end_idx && self.tree.nodes[idx].token == Token::LParen {
          idx += 1;
        }

        // Parse params until RParen.
        let mut params = Vec::new();
        // Tracks whether this method keeps the abstract
        // dyn-safe. Flipped to `false` if `Self` appears
        // in a non-receiver param or as the return — both
        // break the vtable's uniform calling convention
        // (`(data_ptr, vtable_ptr)` can't carry "another
        // implementor of the same abstract" structurally).
        let mut method_dyn_safe = true;

        while idx < end_idx && self.tree.nodes[idx].token != Token::RParen {
          let ptok = self.tree.nodes[idx].token;

          if ptok == Token::Comma {
            idx += 1;
            continue;
          }

          // `self` param.
          if ptok == Token::SelfLower {
            let self_sym = self.interner.intern("self");
            // Placeholder type — resolved at apply time.
            let self_ty = self.ty_checker.fresh_var();

            params.push((self_sym, self_ty));
            idx += 1;

            // Skip optional `: Type` after self.
            if idx < end_idx && self.tree.nodes[idx].token == Token::Colon {
              idx += 1; // skip :

              if idx < end_idx && self.tree.nodes[idx].token.is_ty() {
                idx += 1; // skip type
              }
            }

            continue;
          }

          // Named param: name : Type
          if ptok == Token::Ident {
            let pname = self
              .node_value(idx)
              .and_then(|v| match v {
                NodeValue::Symbol(s) => Some(s),
                _ => None,
              })
              .unwrap_or(Symbol::UNDERSCORE);

            idx += 1;

            // Skip colon.
            if idx < end_idx && self.tree.nodes[idx].token == Token::Colon {
              idx += 1;
            }

            // Parse type.
            let pty = if idx < end_idx && self.tree.nodes[idx].token.is_ty() {
              let ty = self.resolve_type_token(idx);
              idx += 1;
              ty
            } else if idx < end_idx
              && self.tree.nodes[idx].token == Token::SelfUpper
            {
              // `Self` in a non-receiver param breaks
              // dyn-safety: the vtable can't statically
              // resolve a "same-type" constraint when the
              // caller only holds a fat pointer.
              method_dyn_safe = false;
              idx += 1;
              self.ty_checker.fresh_var()
            } else {
              self.ty_checker.fresh_var()
            };

            params.push((pname, pty));
            continue;
          }

          idx += 1;
        }

        // Skip RParen.
        if idx < end_idx && self.tree.nodes[idx].token == Token::RParen {
          idx += 1;
        }

        // Optional return type: -> Type
        let return_ty =
          if idx < end_idx && self.tree.nodes[idx].token == Token::Arrow {
            idx += 1; // skip ->

            if idx < end_idx && self.tree.nodes[idx].token.is_ty() {
              let ty = self.resolve_type_token(idx);
              idx += 1;
              ty
            } else if idx < end_idx
              && self.tree.nodes[idx].token == Token::SelfUpper
            {
              // `Self` as return breaks dyn-safety:
              // through `any Abstract`, the caller can't
              // know which concrete type comes back, so
              // the result can't be assigned to anything
              // concrete.
              method_dyn_safe = false;
              idx += 1;
              self.ty_checker.fresh_var()
            } else {
              self.ty_checker.unit_type()
            }
          } else {
            self.ty_checker.unit_type()
          };

        // Skip semicolon (abstract methods have no body).
        if idx < end_idx && self.tree.nodes[idx].token == Token::Semicolon {
          idx += 1;
        }

        if let Some(mname) = method_name {
          methods.push(AbstractMethod {
            name: mname,
            params,
            return_ty,
            dyn_safe: method_dyn_safe,
          });
        }

        continue;
      }

      idx += 1;
    }

    let dyn_safe = methods.iter().all(|m| m.dyn_safe);
    self.abstract_defs.insert(
      name,
      AbstractDef {
        methods,
        dyn_safe,
        span: self.tree.spans[start_idx],
      },
    );
    // Register the abstract name with the type checker so
    // type-annotation positions (`fun process(item: Eq)`)
    // resolve to `Ty::Abstract(eq_sym)`. The full method-set
    // stays here in `abstract_defs`; the type checker only
    // needs the membership test for `resolve_ty_symbol`.
    self.ty_checker.register_abstract(name);
    self.skip_until = end_idx;
  }

  /// Executes `apply Type { fun_defs... }`.
  ///
  /// Sets the apply context so child function definitions
  /// get mangled names (`Type::method`). `Self` resolves
  /// to the applied type.
  /// Primitive-type tokens accepted as the target of
  /// `apply <T> { ... }` (inherent methods on primitives).
  /// Kept as a single predicate so the parser check,
  /// `execute_apply`'s scan, the `For <Target>` rescan, and
  /// the call-site mangling helpers stay in sync.
  fn is_primitive_type_token(tok: Token) -> bool {
    matches!(
      tok,
      Token::CharType
        | Token::StrType
        | Token::IntType
        | Token::UintType
        | Token::FloatType
        | Token::BoolType
    )
  }

  /// Canonical keyword string for a primitive `Ty` — must
  /// match `Token::ty_keyword_str` so the mangling symbol
  /// used at the call site (`"char" + "::" + method`) lines
  /// up with the one `execute_apply` interned at definition
  /// time. Widths collapse to their canonical spelling
  /// (`int = s32`, `uint = u32`, `float = f64`) so that
  /// `apply int` dispatches regardless of which sized-int
  /// literal the user wrote. Returns `None` for
  /// non-primitive Ty kinds.
  fn primitive_ty_name_str(ty: &Ty) -> Option<&'static str> {
    match ty {
      Ty::Char => Some("char"),
      Ty::Str => Some("str"),
      Ty::Bool => Some("bool"),
      Ty::Int { signed: true, .. } => Some("int"),
      Ty::Int { signed: false, .. } => Some("uint"),
      Ty::Float(_) => Some("float"),
      _ => None,
    }
  }

  /// The name a diagnostic gives a primitive type: the one the
  /// user writes for it. `primitive_ty_name_str` folds every
  /// width into `int`, `uint` or `float`, which reads "expected
  /// `int`, found `int`" when an `s64` meets an `int`.
  fn primitive_ty_display_str(ty: &Ty) -> Option<&'static str> {
    match ty {
      Ty::Int {
        signed: true,
        width,
      } => Some(match width {
        IntWidth::S8 => "s8",
        IntWidth::S16 => "s16",
        IntWidth::S64 => "s64",
        _ => "int",
      }),
      Ty::Int {
        signed: false,
        width,
      } => Some(match width {
        IntWidth::U8 => "u8",
        IntWidth::U16 => "u16",
        IntWidth::U64 => "u64",
        _ => "uint",
      }),
      Ty::Float(FloatWidth::F32) => Some("f32"),
      _ => Self::primitive_ty_name_str(ty),
    }
  }

  /// Canonical mangling prefix for an array `Ty` — returns
  /// `arr_<elem>` when the element is a primitive. Mirrors
  /// `execute_apply`'s `apply []<primitive>` name synthesis
  /// so call-site dispatch on `Ty::Array(...)` receivers
  /// resolves to the same mangled fun registered at
  /// definition time. Nested arrays (`[][]int`) and array
  /// of struct/enum are out of scope for now.
  fn array_ty_name_str(&mut self, resolved: &Ty) -> Option<String> {
    let Ty::Array(aid) = resolved else {
      return None;
    };

    let arr = self.ty_checker.ty_table.array(*aid).copied()?;
    let elem = self.ty_checker.kind_of(arr.elem_ty);

    Self::primitive_ty_name_str(&elem).map(|s| format!("arr_{s}"))
  }

  /// Resolve the `apply` target's `type_name` symbol to a
  /// concrete `TyId` for the `self` parameter. Handles the
  /// three shapes `execute_apply` mints:
  ///   - primitive keyword names (`"char"`, `"int"`, …) —
  ///     delegate to `resolve_ty_symbol`.
  ///   - `"arr_<primitive>"` — decode the suffix and intern
  ///     the matching `Ty::Array`.
  ///   - Ident names (user types) — fall through to
  ///     `resolve_ty_symbol` which hits the struct/enum
  ///     tables.
  fn resolve_apply_self_ty(&mut self, type_name: Symbol) -> Option<TyId> {
    let name_owned = self.interner.get(type_name).to_owned();

    if let Some(elem_name) = name_owned.strip_prefix("arr_") {
      // Generic-array apply target: `arr_$` carries the
      // apply-level `$T` as its element. The fresh inference
      // var for `$T` was seeded into `self.type_params` by
      // `execute_apply` before the body re-execution started;
      // pull it out so the `self: []$T` parameter type
      // unifies with the receiver's concrete element at the
      // call site (which then drives mono via the standard
      // pipeline).
      if elem_name == "$" {
        let var = self.type_params.first().map(|(_, v)| *v)?;
        let aid = self.ty_checker.ty_table.intern_array(var, None);

        return Some(self.ty_checker.intern_ty(Ty::Array(aid)));
      }

      let elem_sym = self.interner.intern(elem_name);
      let elem_ty =
        self.ty_checker.resolve_ty_symbol(elem_sym, self.interner)?;

      let aid = self.ty_checker.ty_table.intern_array(elem_ty, None);

      return Some(self.ty_checker.intern_ty(Ty::Array(aid)));
    }

    self.ty_checker.resolve_ty_symbol(type_name, self.interner)
  }

  fn execute_apply(&mut self, start_idx: usize, end_idx: usize) {
    // Parse the applied type. Three shapes:
    //   1. `Ident` — user type (struct/enum/alias).
    //   2. primitive keyword (`CharType` et al.) — inherent
    //      methods on that primitive.
    //   3. `LBracket RBracket <primitive>` — inherent
    //      methods on `[]T` arrays. Mangled as
    //      `arr_<primitive>` so `apply []int { fun sum }`
    //      registers `arr_int::sum`.
    let first_ty_idx = (start_idx + 1..end_idx).find(|&i| {
      let tok = self.tree.nodes[i].token;

      tok == Token::Ident
        || tok == Token::LBracket
        || Self::is_primitive_type_token(tok)
    });

    let first_name = first_ty_idx.and_then(|i| {
      let tok = self.tree.nodes[i].token;

      if tok == Token::Ident {
        self.node_value(i).and_then(|v| match v {
          NodeValue::Symbol(s) => Some(s),
          _ => None,
        })
      } else if tok == Token::LBracket {
        // Array target. Two shapes:
        //   - `[ ] <primitive>` → mangle as
        //     `arr_<primitive>` (e.g. `arr_int`,
        //     `arr_str`). Methods stay element-specific.
        //   - `[ ] $<Ident>` → mangle as the canonical
        //     generic sentinel `arr_$`. The apply-level
        //     `$T` param is seeded into `type_params`
        //     after `first_name` is extracted (see below);
        //     `register_mono_instantiation` mints
        //     per-element copies (`arr_$::filter__int`,
        //     `arr_$::filter__str`) lazily from one
        //     generic body.
        //
        // The call-site helper `array_ty_name_str` must
        // produce the same string for `Ty::Array(elem)`
        // when the element is primitive; the generic
        // fallback dispatch is wired in phase 2 of
        // PLAN_GENERIC_ARRAY_APPLY.md.
        let elem_idx = (i + 1..end_idx).find(|&j| {
          let t = self.tree.nodes[j].token;

          t != Token::LBracket && t != Token::RBracket
        })?;

        let elem_tok = self.tree.nodes[elem_idx].token;

        if Self::is_primitive_type_token(elem_tok)
          && let Some(elem_name) = elem_tok.ty_keyword_str()
        {
          let mangled = format!("arr_{elem_name}");

          Some(self.interner.intern(&mangled))
        } else if elem_tok == Token::Dollar
          && elem_idx + 1 < end_idx
          && self.tree.nodes[elem_idx + 1].token == Token::Ident
        {
          Some(self.interner.intern("arr_$"))
        } else {
          None
        }
      } else {
        // Primitive keyword — synthesize its symbol via the
        // token's canonical name string ("char" / "str" /
        // "int" / "float" / "bool") so mangling (and the
        // `self`-type lookup) keys off the same string as
        // `resolve_ty_symbol` uses.
        tok.ty_keyword_str().map(|s| self.interner.intern(s))
      }
    });

    let first_name = match first_name {
      Some(n) => n,
      None => {
        self.skip_until = end_idx;
        return;
      }
    };

    // Detect `apply Abstract for Type { ... }`.
    // The parser may place `For Ident(Type)` either before
    // or inside the LBrace. Scan from start_idx+2 through
    // the first few children for Token::For.
    let mut abstract_name: Option<Symbol> = None;
    let mut type_name = first_name;

    let scan_start = first_ty_idx.map(|i| i + 1).unwrap_or(start_idx + 2);

    for scan in scan_start..end_idx.min(scan_start + 8) {
      if self.tree.nodes[scan].token == Token::For {
        abstract_name = Some(first_name);

        // Next token after For is the target type. Accept
        // Ident OR primitive keyword (same widening).
        if scan + 1 < end_idx {
          let tok = self.tree.nodes[scan + 1].token;

          if tok == Token::Ident
            && let Some(NodeValue::Symbol(s)) = self.node_value(scan + 1)
          {
            type_name = s;
          } else if Self::is_primitive_type_token(tok)
            && let Some(s) = tok.ty_keyword_str()
          {
            type_name = self.interner.intern(s);
          }
        }

        break;
      }

      // Stop at Fun (start of method body).
      if self.tree.nodes[scan].token == Token::Fun {
        break;
      }
    }

    // Set apply context to the TARGET type (not the abstract).
    let outer_apply = self.apply_context.take();
    let outer_apply_abstract_for = self.apply_abstract_for.take();

    self.apply_context = Some(type_name);
    self.apply_abstract_for = abstract_name;

    // Parse optional type parameters: <$T, $A>.
    // These become available in method signatures.
    self.type_params.clear();

    let mut idx = start_idx + 2;
    let mut apply_param_names: Vec<Symbol> = Vec::new();

    // `apply []$T { ... }` — the generic param sits inside
    // the brackets rather than in a `<$T>` list after the
    // type name. Scan from `start_idx` for the `LBracket`,
    // then for `Dollar + Ident` inside, and seed the
    // apply-level type-param the same way the `<$T>`
    // parser below does for named generics. Without this,
    // the bracket-internal `$T` never registers and the
    // `apply_type_params[arr_$]` map stays empty, breaking
    // the mono pipeline's pre-install at line ~20322.
    if type_name == self.interner.intern("arr_$") {
      let mut k = start_idx + 1;

      while k < end_idx && self.tree.nodes[k].token != Token::LBracket {
        k += 1;
      }

      while k < end_idx && self.tree.nodes[k].token != Token::Dollar {
        k += 1;
      }

      if k + 1 < end_idx
        && self.tree.nodes[k + 1].token == Token::Ident
        && let Some(NodeValue::Symbol(sym)) = self.node_value(k + 1)
      {
        let var = self.ty_checker.fresh_var();

        self.type_params.push((sym, var));
        apply_param_names.push(sym);
      }
    }

    if idx < end_idx && self.tree.nodes[idx].token == Token::LAngle {
      idx += 1;

      while idx < end_idx {
        let tok = self.tree.nodes[idx].token;

        if tok == Token::RAngle {
          idx += 1;
          break;
        }

        if tok == Token::Dollar && idx + 1 < end_idx {
          idx += 1;

          if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
            let var = self.ty_checker.fresh_var();

            self.type_params.push((sym, var));
            apply_param_names.push(sym);
          }
        }

        idx += 1;
      }
    }

    // Stash apply-block-level type-param names so the
    // instantiation pass can re-install them when a method
    // body re-executes per concrete substitution.
    if !apply_param_names.is_empty() {
      self.apply_type_params.insert(type_name, apply_param_names);
    }

    // Skip to LBrace, then process children normally.
    // The fun handler will read apply_context to mangle
    // names and resolve Self.
    while idx < end_idx && self.tree.nodes[idx].token != Token::LBrace {
      idx += 1;
    }

    // Snapshot `funs.len()` BEFORE the body walks so the
    // `apply Abstract for Type` collector below can slice
    // the funs THIS apply block added — not name-prefix
    // scan, which would contaminate the impl set with
    // sibling `apply Type` / `apply OtherAbstract for Type`
    // methods and break the coherence check at import time
    // (false-positive `DuplicateAbstractImpl` because the
    // imported impl's method-set drifted).
    let funs_baseline = self.funs.len();

    // Process children inside { ... }.
    if idx < end_idx {
      idx += 1; // skip LBrace
    }

    while idx < end_idx {
      if idx < self.skip_until {
        idx += 1;
        continue;
      }

      let node = self.tree.nodes[idx];

      self.execute_node(&node, idx);

      idx += 1;
    }

    // Register abstract implementation if this was
    // `apply Abstract for Type { ... }`. Only collect the
    // funs THIS apply block added — slicing
    // `self.funs[funs_baseline..]` keeps siblings
    // (`apply Type { ... }`, `apply OtherAbstract for
    // Type { ... }`) out of this impl's method-set so the
    // importer-side coherence check compares the exact
    // contributions of each defining apply block.
    if let Some(abs_name) = abstract_name {
      // Coherence: reject duplicate `apply Abstract for Type`
      // in the same file. The prescan inserts a placeholder
      // with empty methods; a real (non-empty) entry means
      // an earlier apply block already compiled methods for
      // this pairing.
      if let Some(existing) = self.abstract_impls.get(&(abs_name, type_name))
        && !existing.methods.is_empty()
      {
        let span = self.tree.spans[start_idx];

        self.report(ErrorKind::DuplicateAbstractImpl, span);

        self.type_params.clear();
        self.apply_context = outer_apply;
        self.apply_abstract_for = outer_apply_abstract_for;
        self.skip_until = end_idx;

        return;
      }

      let methods: Vec<Symbol> =
        self.funs[funs_baseline..].iter().map(|f| f.name).collect();

      // Pubness rides off the enclosing pack — if we're
      // inside `pack foo;` (private) the impl stays local,
      // matching the orphan-rule shape Rust enforces at
      // the crate boundary. Top-level applies (no
      // `pack_context`) default to public; the implicit
      // file pack is always public on the AOT side.
      let pubness = self
        .pack_context
        .last()
        .map(|_| Pubness::Yes)
        .unwrap_or(Pubness::Yes);

      let defined_at = self.tree.spans[start_idx];
      let defining_module = self.source_path.clone().unwrap_or_default();
      // Pre-intern the vtable symbol while we still hold a
      // mutable interner. Codegen is otherwise immutable
      // over the interner and can't mint fresh names.
      let vtable_sym = {
        let mangled = format!(
          "__zo_vtable_{}__{}",
          self.interner.get(abs_name),
          self.interner.get(type_name),
        );

        self.interner.intern(&mangled)
      };

      self.abstract_impls.insert(
        (abs_name, type_name),
        AbstractImpl {
          methods,
          defined_at,
          defining_module,
          pubness,
          vtable_sym,
        },
      );
    }

    // Restore outer context. Type-params seeded by this
    // apply block's `<$T>` (or `[]$T`) header must NOT
    // leak into subsequent top-level items — the next
    // `fun` outside any apply block reads them via
    // `execute_fun`'s `mem::take(&mut self.type_params)`
    // as `outer_type_params`, then restores them when the
    // function has no `<$T>` of its own, polluting that
    // function's body with an `$T` it never declared.
    // Symmetric with the `clear()` at this function's
    // start.
    self.type_params.clear();
    self.apply_context = outer_apply;
    self.apply_abstract_for = outer_apply_abstract_for;
    self.skip_until = end_idx;
  }

  /// Resolves `Foo::Ok` or `Foo::Ok(42)` enum variant
  /// access at `::` position.
  fn execute_enum_access(&mut self, idx: usize) {
    if idx < 1 || idx + 1 >= self.tree.nodes.len() {
      return;
    }

    // Previous token: enum/struct name or Self.
    let prev_tok = self.tree.nodes[idx - 1].token;

    let enum_name = match prev_tok {
      Token::Ident => match self.node_value(idx - 1) {
        Some(NodeValue::Symbol(s)) => s,
        _ => return,
      },
      Token::SelfUpper => match self.apply_context {
        Some(s) => s,
        None => return,
      },
      _ => return,
    };

    // Next token: must be an ident.
    if self.tree.nodes[idx + 1].token != Token::Ident {
      return;
    }

    let member_name = match self.node_value(idx + 1) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return,
    };

    // Imported enums are eagerly interned in
    // `with_imports`, so `find_enum` covers both
    // locally-defined and imported variants on the first
    // call.
    let entry = self.find_enum(enum_name);

    if entry.is_none() {
      // Pack call reached by a `::` path: the leaf fun
      // registers under its FULL `inner::inner2::hello`
      // mangling in `fun_by_name`, never `pack_fun_by_name`.
      // The adjacent-pair mangle below only ever sees the
      // immediate pair (`inner2::hello`) with no pack-context
      // prefixing, so it misses both a deeper chain
      // (`inner::inner2::hello`) and a relative one
      // (`inner2::hello` called from inside `pack inner`,
      // which prefixes to `inner::inner2::hello`). In either
      // case the leaf ident would escape this skip and the
      // Ident handler would flag it `E0301`. `resolve_chain_to_fun`
      // does the full-chain + prefix lookup (it requires two
      // segments); on success, skip the `::` + leaf exactly
      // like the adjacent-pair case.
      if let Some(parts) = self.walk_colon_chain(idx + 1)
        && self.resolve_chain_to_fun(&parts).is_some()
      {
        self.skip_until = idx + 2;
        return;
      }

      // Not an enum — try method call (apply).
      // Build mangled name: Type::method.
      let type_str = self.interner.get(enum_name).to_owned();
      let method_str = self.interner.get(member_name).to_owned();
      let mangled = format!("{type_str}::{method_str}");
      let mangled_sym = self.interner.intern(&mangled);

      // Check if mangled name is a known function.
      if self.has_fun(mangled_sym) {
        // Rewrite the function name for execute_call.
        // The next RParen will trigger execute_call
        // with this name.
        // Skip :: and member ident.
        self.skip_until = idx + 2;
        return;
      }

      // Pack-qualified constant: `os::ENOENT`.
      if self.pack_names.contains(&enum_name)
        && let Some(&gc_idx) =
          self.pack_constants.get(&(enum_name, member_name))
      {
        let c = self.global_constants[gc_idx];
        let vi = c.value_id.0 as usize;

        if vi < self.values.kinds.len() {
          let sv = match self.values.kinds[vi] {
            Value::Int => {
              let ii = self.values.indices[vi] as usize;
              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;
              self.sir.emit(Insn::ConstInt {
                dst,
                value: self.values.ints[ii],
                ty_id: c.ty_id,
              });
              dst
            }
            Value::Float => {
              let ii = self.values.indices[vi] as usize;
              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;
              self.sir.emit(Insn::ConstFloat {
                dst,
                value: self.values.floats[ii],
                ty_id: c.ty_id,
              });
              dst
            }
            Value::Bool => {
              let ii = self.values.indices[vi] as usize;
              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;
              self.sir.emit(Insn::ConstBool {
                dst,
                value: self.values.bools[ii],
                ty_id: c.ty_id,
              });
              dst
            }
            Value::String => {
              let ii = self.values.indices[vi] as usize;
              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;
              self.sir.emit(Insn::ConstString {
                dst,
                symbol: self.values.strings[ii],
                ty_id: c.ty_id,
              });
              dst
            }
            _ => {
              self.skip_until = idx + 2;
              return;
            }
          };

          // No pop: the pack-name ident before `::` does
          // not push a value (the Ident handler skips pack
          // names when next token is `::`). Just push the
          // resolved constant onto the stacks.
          self.value_stack.push(c.value_id);
          self.ty_stack.push(c.ty_id);
          self.sir_values.push(sv);

          self.skip_until = idx + 2;
          return;
        }
      }

      return;
    }

    let (_, ety_id, ty_id) = entry.unwrap();
    let var_name = member_name;

    // Resolve variant.
    let enum_ty = match self.ty_checker.ty_table.enum_ty(ety_id) {
      Some(et) => *et,
      None => return,
    };

    let var_str = self.interner.get(var_name).to_owned();
    let variants = self.ty_checker.ty_table.enum_variants(&enum_ty);

    let found = variants
      .iter()
      .find(|v| self.interner.get(v.name) == var_str)
      .copied();

    let variant = match found {
      Some(v) => v,
      None => {
        // Not a variant — try method call (apply).
        let type_str = self.interner.get(enum_name).to_owned();
        let method_str = self.interner.get(member_name).to_owned();
        let mangled = format!("{type_str}::{method_str}");
        let mangled_sym = self.interner.intern(&mangled);

        if self.has_fun(mangled_sym) {
          self.skip_until = idx + 2;
        }

        return;
      }
    };

    // Skip the variant ident.
    self.skip_until = idx + 2;

    if variant.field_count == 0 {
      // Unit variant — emit immediately.
      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      let sv = self.sir.emit(Insn::EnumConstruct {
        dst,
        enum_name,
        variant: variant.discriminant,
        fields: Vec::new(),
        ty_id,
      });

      let rid = self.values.store_runtime(0);

      self.value_stack.push(rid);
      self.ty_stack.push(ty_id);
      self.sir_values.push(sv);
    } else {
      // Tuple variant — defer to RParen.
      self.pending_enum_construct.push((
        enum_name,
        variant.discriminant,
        variant.field_count,
        ty_id,
        idx + 2, // LParen position: `::` + variant + `(`
      ));
    }
  }

  /// Checks if the current Dot is a method call rather
  /// than field access. Peeks at the stack without
  /// consuming.
  fn is_dot_method_call(&mut self, dot_idx: usize) -> bool {
    // Next token after Dot must be LParen for a call.
    if dot_idx + 1 >= self.tree.nodes.len()
      || self.tree.nodes[dot_idx + 1].token != Token::LParen
    {
      return false;
    }

    // Stack: [..., receiver, member_ident].
    // Peek at receiver type (second from top).
    if self.ty_stack.len() < 2 {
      return false;
    }

    let receiver_ty = self.ty_stack[self.ty_stack.len() - 2];

    // Get the member name from the top of the stack.
    // It's an ident that was pushed but NOT as a value.
    // Check by looking at the tree: the ident before
    // the Dot in postfix order.
    let member_idx = dot_idx - 1;

    if member_idx >= self.tree.nodes.len()
      || self.tree.nodes[member_idx].token != Token::Ident
    {
      return false;
    }

    let member_name = match self.node_value(member_idx) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return false,
    };

    // Array builtin methods + user-defined `apply []T`.
    let resolved = self.ty_checker.kind_of(receiver_ty);

    if matches!(resolved, Ty::Array(_)) {
      let ms = self.interner.get(member_name).to_owned();

      // `push` / `pop` stay as compiler intrinsics — both
      // mutate the array in place and bottom out in
      // dedicated SIR instructions; the surface language
      // doesn't expose the address-of-self plumbing a
      // user-level shim would need.
      //
      // Every other element-generic combinator (`first`,
      // `is_empty`, `any`, `all`, `filter`, `fold`, `map`)
      // ships as an `apply []$T { ... }` body in
      // `core/arr.zo` and falls through to the generic
      // dispatch below.
      if ms == "push" || ms == "pop" || ms == "remove" {
        return true;
      }
    }

    // Channel built-in methods: `Tx<T>::send` and
    // `Rx<T>::recv` aren't user FunDefs — they lower
    // directly to `ChannelSend` / `ChannelRecv` insns
    // at RParen dispatch. Recognizing them here stops
    // the Dot handler from treating the receiver as a
    // struct / tuple field access.
    if matches!(resolved, Ty::ChannelTx(_) | Ty::ChannelRx(_)) {
      let ms = self.interner.get(member_name);

      if ms == "send" || ms == "recv" || ms == "close" {
        return true;
      }
    }

    // `Task<T>::cancel` and `Task<T>::cancelled` mirror
    // the `Tx/Rx` lowering path — receiver in X0, direct
    // runtime call, no user FunDef involved.
    if matches!(resolved, Ty::Task(_)) {
      let ms = self.interner.get(member_name);

      if ms == "cancel" || ms == "cancelled" {
        return true;
      }
    }

    // Generic type param: if the method is an abstract method,
    // this is a valid method call (resolved at mono time).
    if matches!(resolved, Ty::Infer(_)) {
      let ms = self.interner.get(member_name).to_owned();

      let is_abstract_method = self
        .abstract_defs
        .values()
        .any(|d| d.methods.iter().any(|m| self.interner.get(m.name) == ms));

      if is_abstract_method {
        return true;
      }
    }

    // `any <Abstract>` receiver: any name that matches an
    // abstract method routes to `Insn::DynDispatch`. The
    // method-set is fixed by the abstract's declaration —
    // no concrete-type lookup needed. Without this branch
    // the dot would resolve as a field access, the wrong
    // shape entirely.
    if let Ty::Dyn(abs_sym) = resolved
      && let Some(def) = self.abstract_defs.get(&abs_sym)
      && def.methods.iter().any(|m| m.name == member_name)
    {
      return true;
    }

    // Resolve receiver type name for struct/enum methods,
    // or map a primitive `Ty` onto its canonical keyword
    // string for `apply <Primitive> { ... }` methods.
    let type_name = match resolved {
      Ty::Struct(sid) => {
        self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
      }
      Ty::Enum(eid) => self.ty_checker.ty_table.enum_ty(eid).map(|e| e.name),
      _ => Self::primitive_ty_name_str(&resolved)
        .map(|s| self.interner.intern(s))
        .or_else(|| {
          // Array receiver: `[]int.method()` dispatches to
          // the `apply []int { fun method }` body — mangled
          // as `arr_int::method`.
          self
            .array_ty_name_str(&resolved)
            .map(|s| self.interner.intern(&s))
        }),
    };

    let ms = self.interner.get(member_name);

    if let Some(type_name) = type_name {
      let ts = self.interner.get(type_name);
      let mangled = format!("{ts}::{ms}");

      let specific_match = self
        .interner
        .symbol(&mangled)
        .is_some_and(|sym| self.has_fun(sym));

      if specific_match {
        return true;
      }
    }

    // Array-receiver fallback: when the element-specific
    // body (`arr_int::method`) is absent, accept the
    // generic `apply []$T { fun method }`. `array_ty_name_str`
    // only resolves a name for primitive elements, so a
    // `[]User.map(...)` receiver lands here with
    // `type_name = None` — we still need to route it to
    // the `arr_$` apply block.
    if matches!(resolved, Ty::Array(_)) {
      let generic_mangled = format!("arr_$::{ms}");

      return self
        .interner
        .symbol(&generic_mangled)
        .is_some_and(|sym| self.has_fun(sym));
    }

    if type_name.is_none() {
      return false;
    }

    false
  }

  /// Resolves a dot-call `receiver.method(args)` to the
  /// mangled name `Type::method`. Returns the mangled
  /// symbol if found, or the original method name.
  fn resolve_dot_call(
    &mut self,
    dot_idx: usize,
    method_name: Symbol,
  ) -> Symbol {
    // Receiver type was stashed by the Dot handler when
    // it identified the method call — keyed by the dot's
    // tree index. By the time we get here (RParen)
    // there's no stack-relative way to find it: args have
    // been pushed in between. Tree-symbol → local was
    // the old fallback and only covered bare-ident
    // receivers; the stash covers every receiver shape.
    let ty_id = match self.dot_method_recv_ty.get(&dot_idx) {
      Some(&(t, _)) => t,
      None => return method_name,
    };

    // Resolve the type to get the type name.
    let resolved = self.ty_checker.kind_of(ty_id);

    // Generic type param: emit placeholder for mono rewrite.
    if matches!(resolved, Ty::Infer(_)) {
      let ms = self.interner.get(method_name).to_owned();
      let placeholder = format!("__abstract::{ms}");

      return self.interner.intern(&placeholder);
    }

    // `any <Abstract>` receiver — emit a `__dyn::` sentinel
    // name. `execute_dot_method_call` recognises the prefix
    // and lowers to `Insn::DynDispatch` instead of a static
    // `Insn::Call`, threading `method_index` from the
    // abstract's `methods` vector through to codegen.
    if let Ty::Dyn(abs_sym) = resolved {
      let abs_str = self.interner.get(abs_sym).to_owned();
      let ms = self.interner.get(method_name).to_owned();
      let placeholder = format!("__dyn::{abs_str}::{ms}");

      return self.interner.intern(&placeholder);
    }

    let type_name = match resolved {
      Ty::Struct(sid) => {
        self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
      }
      Ty::Enum(eid) => self.ty_checker.ty_table.enum_ty(eid).map(|e| e.name),
      _ => Self::primitive_ty_name_str(&resolved)
        .map(|s| self.interner.intern(s))
        .or_else(|| {
          // Array receiver: `[]int.method()` dispatches to
          // the `apply []int { fun method }` body — mangled
          // as `arr_int::method`.
          self
            .array_ty_name_str(&resolved)
            .map(|s| self.interner.intern(&s))
        }),
    };

    let ms = self.interner.get(method_name).to_owned();

    if let Some(type_name) = type_name {
      let ts = self.interner.get(type_name).to_owned();
      let mangled = format!("{ts}::{ms}");
      let mangled_sym = self.interner.intern(&mangled);

      // Specific-first: prefer the element-specific
      // `arr_<primitive>::method` body (e.g. the int-only
      // `apply []int { fun sort }` that bottoms out in
      // `_zo_arr_sort_i32`). The generic `apply []$T { ... }`
      // fallback only fires when no specific match exists.
      if self.has_fun(mangled_sym) {
        return mangled_sym;
      }
    }

    // Array-receiver fallback to the generic apply block.
    // `apply []$T { fun method }` registers `arr_$::method`;
    // mirrors `is_dot_method_call`'s fallback so struct/
    // enum-element arrays (where `array_ty_name_str` returns
    // `None` because the element isn't a primitive) still
    // route to `arr_$::*` instead of falling back to a
    // field-access on the array.
    if matches!(resolved, Ty::Array(_)) {
      let generic_mangled = format!("arr_$::{ms}");
      let generic_sym = self.interner.intern(&generic_mangled);

      if self.has_fun(generic_sym) {
        return generic_sym;
      }
    }

    method_name
  }

  /// Like `resolve_dot_call` but with an explicit receiver
  /// index. Used when tree order is `[recv, method, .]`
  /// instead of `[recv, ., method]`.
  fn resolve_dot_call_with_receiver(
    &mut self,
    dot_idx: usize,
    method_name: Symbol,
  ) -> Symbol {
    // Same path as `resolve_dot_call`; only the tree
    // shape of the call site differs (`[recv, method,
    // ., (, )]` vs `[recv, ., method, (, )]`). Both
    // record the receiver type into
    // `dot_method_recv_ty` keyed by the Dot's tree
    // index, so dispatch works for every receiver shape.
    let ty_id = match self.dot_method_recv_ty.get(&dot_idx) {
      Some(&(t, _)) => t,
      None => return method_name,
    };

    let resolved = self.ty_checker.kind_of(ty_id);

    if matches!(resolved, Ty::Infer(_)) {
      let ms = self.interner.get(method_name).to_owned();
      let placeholder = format!("__abstract::{ms}");

      return self.interner.intern(&placeholder);
    }

    let type_name = match resolved {
      Ty::Struct(sid) => {
        self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
      }
      Ty::Enum(eid) => self.ty_checker.ty_table.enum_ty(eid).map(|e| e.name),
      _ => Self::primitive_ty_name_str(&resolved)
        .map(|s| self.interner.intern(s))
        .or_else(|| {
          // Array receiver: `[]int.method()` dispatches to
          // the `apply []int { fun method }` body — mangled
          // as `arr_int::method`.
          self
            .array_ty_name_str(&resolved)
            .map(|s| self.interner.intern(&s))
        }),
    };

    let type_name = match type_name {
      Some(n) => n,
      None => return method_name,
    };

    let ts = self.interner.get(type_name).to_owned();
    let ms = self.interner.get(method_name).to_owned();
    let mangled = format!("{ts}::{ms}");
    let mangled_sym = self.interner.intern(&mangled);

    if self.has_fun(mangled_sym) {
      return mangled_sym;
    }

    // Mirror of `resolve_dot_call`'s generic-array
    // fallback — same conditions, same target. Both call
    // sites must agree so dispatch is symmetric across the
    // two dot-call tree shapes.
    if matches!(resolved, Ty::Array(_)) {
      let generic_mangled = format!("arr_$::{ms}");
      let generic_sym = self.interner.intern(&generic_mangled);

      if self.has_fun(generic_sym) {
        return generic_sym;
      }
    }

    method_name
  }

  /// Count the explicit arguments of a `(...)` call spanning
  /// `lparen_idx..rparen_idx`. Commas at brace/paren/bracket
  /// depth 0 separate arguments; a trailing comma (`f(a, b,)`)
  /// closes the last argument rather than introducing an
  /// empty one, so it isn't counted (optional, like Rust).
  fn count_call_args(&self, lparen_idx: usize, rparen_idx: usize) -> usize {
    if lparen_idx + 1 >= rparen_idx {
      return 0;
    }

    let mut commas = 0;
    let mut depth = 0i32;

    for node in &self.tree.nodes[(lparen_idx + 1)..rparen_idx] {
      match node.token {
        Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
        Token::RParen | Token::RBracket | Token::RBrace => depth -= 1,
        Token::Comma if depth == 0 => commas += 1,
        _ => {}
      }
    }

    if self.tree.nodes[rparen_idx - 1].token == Token::Comma {
      commas
    } else {
      commas + 1
    }
  }

  /// Check the explicit arguments of a method call against the
  /// method's parameters, past the receiver. A literal takes the
  /// type of its parameter and an `f32` widens to `f64`, as at a
  /// function call. A mismatch is reported at the argument.
  fn check_method_args(
    &mut self,
    method: &FunDef,
    lparen_idx: usize,
    args: CallArgs,
  ) -> CallArgs {
    let CallArgs {
      mut sirs,
      mut types,
    } = args;

    for i in 0..types.len().min(sirs.len()) {
      // `params[0]` is the receiver.
      let Some(&(_, param_ty)) = method.params.get(i + 1) else {
        break;
      };

      // Only a parameter of a plain type is checked here. A type
      // variable is shared by every instantiation of a generic
      // `apply`, so unifying it would bind it for all of them,
      // and a `Fn` parameter takes a function of another
      // signature on purpose in `Pool::run1`.
      if !matches!(
        self.ty_checker.kind_of(param_ty),
        Ty::Int { .. }
          | Ty::Float(_)
          | Ty::Bool
          | Ty::Char
          | Ty::Str
          | Ty::Bytes
          | Ty::Struct(_)
          | Ty::Enum(_)
      ) {
        continue;
      }

      if self.narrow_literal(sirs[i], types[i], param_ty) {
        types[i] = param_ty;
      }

      let (sir, ty) = self.try_widen_f32_to_f64(sirs[i], types[i], param_ty);

      sirs[i] = sir;
      types[i] = ty;

      if self.ty_checker.unify_silent(param_ty, ty).is_some() {
        continue;
      }

      let span = self
        .span_of_value(sir)
        .unwrap_or_else(|| self.tree.spans[lparen_idx + 1 + i * 2]);

      let error =
        Error::with_file(ErrorKind::TypeMismatch, span, self.current_file_id);

      report_error_with_detail(
        error,
        Detail::ArgType {
          callee: self.interner.get(method.name).into(),
          found: self.ty_display_name(ty).into(),
          expected: self.ty_display_name(param_ty).into(),
          signature: self.render_signature(method).into(),
        },
      );
    }

    CallArgs { sirs, types }
  }

  /// Executes a dot-call `receiver.method(args)`.
  /// The receiver is already on the stack (left by the
  /// Dot handler). Injects it as the first argument.
  /// `dot_idx` indexes `dot_method_recv_ty` to recover
  /// the receiver's symbol (when bare-ident) for
  /// per-instance generic-arg lookup at apply-method
  /// monomorphization.
  fn execute_dot_method_call(
    &mut self,
    mangled_name: Symbol,
    dot_idx: usize,
    lparen_idx: usize,
    rparen_idx: usize,
  ) {
    // Placeholder calls (__abstract::method) don't have a
    // matching FunDef. Emit the Call directly — the mono
    // pass will rewrite the name to the concrete method.
    let name_str = self.interner.get(mangled_name);

    // `__dyn::<Abstract>::<method>` — dynamic dispatch
    // through a fat-pointer vtable. The receiver is at the
    // top of the value stack; pop it + explicit args and
    // emit `Insn::DynDispatch` whose `method_index` is the
    // method's slot inside `abstract_defs[abs].methods`.
    let dyn_parts = name_str.strip_prefix("__dyn::").and_then(|rest| {
      rest
        .split_once("::")
        .map(|(a, m)| (a.to_owned(), m.to_owned()))
    });

    if let Some((abs_str, method_str)) = dyn_parts {
      let abs_sym = self.interner.intern(&abs_str);
      let method_sym = self.interner.intern(&method_str);

      let method_index = match self.abstract_defs.get(&abs_sym) {
        Some(def) => {
          match def.methods.iter().position(|m| m.name == method_sym) {
            Some(i) => i as u32,
            None => return,
          }
        }
        None => return,
      };

      // Count explicit args between parens at depth 0
      // (same shape as the non-dyn dispatch below).
      let explicit_args = self.count_call_args(lparen_idx, rparen_idx);

      // Drain the explicit args off the back of the
      // value stacks in one shot. `drain` preserves
      // push order, so no reverse is needed.
      let sir_drain_at = self.sir_values.len().saturating_sub(explicit_args);
      let arg_sirs: Vec<ValueId> =
        self.sir_values.drain(sir_drain_at..).collect();
      let val_drain_at = self.value_stack.len().saturating_sub(explicit_args);
      self.value_stack.drain(val_drain_at..);
      let ty_drain_at = self.ty_stack.len().saturating_sub(explicit_args);
      self.ty_stack.drain(ty_drain_at..);

      // Pop receiver (the fat-pointer ValueId).
      let recv_sir = match self.sir_values.pop() {
        Some(s) => s,
        None => return,
      };
      self.value_stack.pop();
      self.ty_stack.pop();

      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      // Return type pulled from the abstract's method def.
      let ret_ty = self
        .abstract_defs
        .get(&abs_sym)
        .and_then(|d| d.methods.iter().find(|m| m.name == method_sym))
        .map(|m| m.return_ty)
        .unwrap_or_else(|| self.ty_checker.fresh_var());

      let result_sir = self.sir.emit(Insn::DynDispatch {
        dst,
        recv: recv_sir,
        method_index,
        abstract_name: abs_sym,
        method_name: method_sym,
        args: arg_sirs,
        ty_id: ret_ty,
      });

      let rid = self.values.store_runtime(0);

      self.value_stack.push(rid);
      self.ty_stack.push(ret_ty);
      self.sir_values.push(result_sir);

      return;
    }

    if name_str.starts_with("__abstract::") {
      // Pop explicit args first, then receiver — same
      // order as the non-abstract dot-call path.
      let explicit_args = self.count_call_args(lparen_idx, rparen_idx);

      let mut arg_sirs = Vec::with_capacity(explicit_args + 1);

      // Pop explicit args (reverse order from stack).
      for _ in 0..explicit_args {
        if let Some(sir) = self.sir_values.pop() {
          arg_sirs.push(sir);
        }
        self.value_stack.pop();
        self.ty_stack.pop();
      }

      arg_sirs.reverse();

      // Pop receiver (self).
      if let Some(recv) = self.sir_values.pop() {
        arg_sirs.insert(0, recv);
      }
      self.value_stack.pop();
      self.ty_stack.pop();

      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      // Use a generic return type — resolved at mono time.
      let ret_ty = self.ty_checker.fresh_var();

      let result_sir = self.sir.emit(Insn::Call {
        dst,
        name: mangled_name,
        callee_pack: self.callee_pack_of(mangled_name),
        args: arg_sirs,
        ty_id: ret_ty,
      });

      let rid = self.values.store_runtime(0);

      self.value_stack.push(rid);
      self.ty_stack.push(ret_ty);
      self.sir_values.push(result_sir);

      return;
    }

    let func = self.find_fun(mangled_name).cloned();

    let func = match func {
      Some(f) => f,
      None => return,
    };

    // Receiver-mutability check. When the callee was declared
    // `mut self`, the receiver expression must resolve to a
    // `mut` binding — otherwise calling
    // `imu m: HashMap<...>; m.insert(...)` would silently
    // mutate the map's heap buffer through a const-looking
    // binding. Only fires for direct-binding receivers
    // (`recv_sym_opt = Some(_)`); chained receivers
    // (`f().m()`, `s[0].m()`) carry no recoverable binding
    // and are intentionally exempt — the language can't see
    // a binding to check.
    if func.self_kind == SelfKind::Write
      && let Some(&(_recv_ty, Some(recv_sym))) =
        self.dot_method_recv_ty.get(&dot_idx)
    {
      let recv_mut = self
        .locals
        .iter()
        .rev()
        .find(|l| l.name == recv_sym)
        .map(|l| l.mutability);

      if matches!(recv_mut, Some(Mutability::No)) {
        let span = self.tree.spans[dot_idx];

        self.report(ErrorKind::ImmutableVariable, span);
      }
    }

    // Count explicit args between parens. `count_call_args`
    // depth-tracks `(` / `[` / `{` so commas inside a nested
    // closure parameter list (`fold(0, fn(acc, x) => ...)`)
    // or tuple literal don't get tallied as additional
    // dot-call arguments — without the gate, the pop loop
    // below over-pops the stack and the mono dispatcher binds
    // the wrong substitutions.
    let explicit_args = self.count_call_args(lparen_idx, rparen_idx);

    // Pop explicit args from stack. Retain the value-
    // stack `ValueId` (in `args`) alongside `arg_types`
    // and `arg_sirs` so the mono branch below can:
    //   - unify each (substituted) param type against its
    //     actual `TyId` (binds method-level `$U` via the
    //     closure's return-type inference);
    //   - detect `Value::Closure` arguments via
    //     `self.values.kinds[arg.0]` and layer the
    //     closure-mono pass that `execute_call` already
    //     does at ~18897-18977.
    let mut arg_sirs = Vec::with_capacity(explicit_args + 1);
    let mut arg_types: Vec<TyId> = Vec::with_capacity(explicit_args);
    let mut args: Vec<ValueId> = Vec::with_capacity(explicit_args);

    for _ in 0..explicit_args {
      if let Some(v) = self.value_stack.pop() {
        args.push(v);
      }

      if let Some(t) = self.ty_stack.pop() {
        arg_types.push(t);
      }

      if let Some(sir) = self.sir_values.pop() {
        arg_sirs.push(sir);
      }
    }

    arg_sirs.reverse();
    arg_types.reverse();
    args.reverse();

    // A generic method unifies its arguments while it binds its
    // type parameters, further down.
    if func.type_params.is_empty() && func.kind != FunctionKind::Intrinsic {
      let checked = self.check_method_args(
        &func,
        lparen_idx,
        CallArgs {
          sirs: arg_sirs,
          types: arg_types,
        },
      );

      arg_sirs = checked.sirs;
      arg_types = checked.types;
    }

    // A capturing closure is now a first-class boxed value, so it
    // passes where a `Fn()` param is expected — it flows as the
    // tagged box and is invoked through `CallIndirect`.

    // Pop receiver (self) — it's before the explicit
    // args on the stack.
    let receiver_sir = self.sir_values.pop();

    self.value_stack.pop();
    self.ty_stack.pop();

    // Prepend receiver as first arg.
    let mut full_args = Vec::with_capacity(arg_sirs.len() + 1);

    if let Some(r) = receiver_sir {
      full_args.push(r);
    }

    full_args.extend(arg_sirs.iter().copied());

    // Per-call monomorphization for generic apply
    // methods. Same pipeline as `execute_call`'s mono
    // block, but substitutions come from the receiver's
    // concrete generic args (recorded at struct
    // construction in `local_struct_type_args`) rather
    // than the call's arg types. Two `Box<int>` and
    // `Box<str>` instantiations need distinct bodies —
    // without this, the first call binds `$T` globally
    // and the second's payload type-resolves wrong.
    //
    // Hot-path discipline: bail before any HashMap
    // lookups when `func` has no type params (the
    // overwhelming majority of method calls). Chained
    // receivers (`s[0].m()`, `f().m()`) carry no bound
    // local symbol and skip the mono branch — their
    // concrete args aren't recoverable.
    let (call_name, call_return_ty) = 'mono: {
      if func.type_params.is_empty() {
        break 'mono (mangled_name, func.return_ty);
      }

      let Some(&(recv_ty, recv_sym_opt)) =
        self.dot_method_recv_ty.get(&dot_idx)
      else {
        break 'mono (mangled_name, func.return_ty);
      };

      // Source the receiver's concrete type args from one
      // of two registries:
      //   - struct receiver: `local_struct_type_args[sym]`
      //     records what `Box { v = 42 }` (etc.) was
      //     constructed with at the bound-local site —
      //     requires a bound symbol on the receiver.
      //   - array receiver: the element type IS the single
      //     concrete `$T` — pulled straight off the
      //     `Ty::Array(elem)` of the receiver. No bound
      //     symbol or registry entry needed; chained
      //     expressions (`foo()[0].method()`) work too.
      let (arg_concretes, recv_struct_name): (Vec<TyId>, Option<Symbol>) =
        match self.ty_checker.kind_of(recv_ty) {
          Ty::Struct(sid) => {
            let Some(recv_sym) = recv_sym_opt else {
              break 'mono (mangled_name, func.return_ty);
            };
            let Some(args) =
              self.local_struct_type_args.get(&recv_sym.as_u32())
            else {
              break 'mono (mangled_name, func.return_ty);
            };
            let concretes: Vec<TyId> =
              args.iter().take(func.type_params.len()).copied().collect();
            let name =
              self.ty_checker.ty_table.struct_ty(sid).map(|st| st.name);

            (concretes, name)
          }
          Ty::Array(aid) => {
            let Some(arr) = self.ty_checker.ty_table.array(aid).copied() else {
              break 'mono (mangled_name, func.return_ty);
            };
            let arr_sentinel = self.interner.intern("arr_$");

            (vec![arr.elem_ty], Some(arr_sentinel))
          }
          _ => break 'mono (mangled_name, func.return_ty),
        };

      // Build per-call substitutions: each method-
      // level type param gets a fresh inference var,
      // unified against the receiver's resolved arg
      // at the same index.
      let mut subs: Vec<(TyId, TyId)> =
        Vec::with_capacity(func.type_params.len());
      let span = self.tree.spans[dot_idx];
      let arg_count = arg_concretes.len();

      for (i, tp) in func.type_params.iter().enumerate() {
        let fresh = self.ty_checker.fresh_var();

        subs.push((*tp, fresh));

        if i < arg_count {
          self.ty_checker.unify(fresh, arg_concretes[i], span);
        }
      }

      // Substitute through return type.
      let mut subs_map: rustc_hash::FxHashMap<zo_ty::InferVarId, TyId> =
        rustc_hash::FxHashMap::default();

      for (orig, fresh) in &subs {
        if let Ty::Infer(v) = self.ty_checker.kind_of(*orig) {
          subs_map.insert(v, *fresh);
        }
      }

      // Unify each explicit-arg's substituted param type
      // against its actual TyId so method-level type params
      // bind via the closure's return-type inference. The
      // `Ty::Fun` unify arm recurses into params + return,
      // walking any `Fn($T) -> $U`-shaped param type so
      // `$U_fresh` lands on the closure's actual result
      // type. Mirror of `execute_call`'s post-substitute
      // unify loop at lines ~18806-18832. Skip
      // `func.params[0]` (the receiver `self` was already
      // driven via `arg_concretes` above).
      for (i, arg_ty) in arg_types.iter().enumerate() {
        let Some((_, param_ty)) = func.params.get(i + 1) else {
          break;
        };
        let sub_param = self.ty_checker.substitute_ty(param_ty, &subs_map);

        self.ty_checker.unify(sub_param, *arg_ty, span);
      }

      let new_return =
        self.ty_checker.substitute_ty(&func.return_ty, &subs_map);

      // Carry the receiver's concrete field types so the method
      // body's `self.field` resolves to the instantiation's type.
      let self_field_tys = recv_sym_opt
        .and_then(|s| self.local_struct_field_tys.get(&s.as_u32()).cloned())
        .unwrap_or_default();

      let type_mono_sym = self.register_mono_instantiation(
        mangled_name,
        &func,
        &subs,
        Some(new_return),
        MethodReceiver {
          apply_ctx: recv_struct_name,
          field_tys: self_field_tys.clone(),
        },
        self.tree.spans[dot_idx],
      );

      // Layer closure-param monomorphisation on top of
      // the type-mono. Mirrors `execute_call`'s closure
      // block at ~18897-18977: when a `Value::Closure` is
      // passed to a `Fn(...)`-typed parameter, mint a
      // specialised FunDef where that param's name is
      // rewritten to the concrete closure's `fun_name`,
      // and queue a re-execution that binds the param to
      // a `Value::Closure` so emitted `Call`s in the body
      // name the concrete closure directly. Without this,
      // the body's `f(self[i])` lowers to an unbound
      // `Call { name: f }` and codegen breaks.
      //
      // Receiver is `func.params[0]`; explicit args map
      // to `func.params[i + 1]`. Closure detection reads
      // `Value::Closure` from the value-stack `ValueId`s
      // captured in `args` (not `arg_sirs`, which holds
      // SIR ids).
      let mut closure_subs: Vec<(Symbol, Symbol)> = Vec::new();

      for (i, arg_val) in args.iter().enumerate() {
        let vi = arg_val.0 as usize;

        if vi < self.values.kinds.len()
          && matches!(self.values.kinds[vi], Value::Closure)
        {
          let ci = self.values.indices[vi] as usize;
          let cv = &self.values.closures[ci];
          let param_name = func.params.get(i + 1).map(|(n, _)| *n);

          if let Some(name) = param_name {
            closure_subs.push((name, cv.fun_name));
          }
        }
      }

      let sym = if closure_subs.is_empty() {
        type_mono_sym
      } else {
        // Combined type-mono + closure-mono name. The
        // closure-mono Instantiation must point at the
        // ORIGINAL generic's tree range (not the type-
        // mono'd sym, which has no entry in
        // `generic_tree_ranges`) so the re-execute pass
        // can replay the body with both `concretes`
        // (`$T → int`) and `closure_subs` (`f → __closure_N`)
        // applied at once. Type-substitution and closure-
        // param rebinding compose on the same body walk.
        let base = self.interner.get(type_mono_sym).to_owned();
        let mut mangled = base;

        for (_, closure_name) in &closure_subs {
          mangled = format!("{mangled}__cl{}", closure_name.as_u32());
        }

        let closure_mono_sym = self.interner.intern(&mangled);

        if !self.has_fun(closure_mono_sym) {
          let mut mono_def = func.clone();

          mono_def.name = closure_mono_sym;
          mono_def.type_params = Vec::new();
          mono_def.return_ty = new_return;

          for (param_name, closure_fn) in &closure_subs {
            for p in mono_def.params.iter_mut() {
              if p.0 == *param_name {
                p.0 = *closure_fn;
              }
            }
          }

          self.push_fun(mono_def);

          let concretes: Vec<TyId> = subs
            .iter()
            .map(|(_, fresh)| self.ty_checker.resolve_id(*fresh))
            .collect();

          self.pending_instantiations.push(Instantiation {
            mangled: closure_mono_sym,
            generic: func.name,
            concretes,
            closure_subs: closure_subs.clone(),
            apply_ctx: recv_struct_name,
            self_field_tys: self_field_tys.clone(),
          });
        }

        closure_mono_sym
      };

      (sym, new_return)
    };

    // Receiver is `func.params[0]`, so explicit arg `i` binds
    // `func.params[i + 1]`. A capturing closure bound to a
    // parameter that forwards into a C-ABI external (e.g.
    // `Pool::run`'s `task`, which feeds `zo_pool_spawn`) can't
    // become the bare function pointer the runtime calls — it
    // owns a heap environment. Reject with a clear diagnostic
    // rather than mislowering to a misaligned address. Runs for
    // every method call (the generic `'mono` block above breaks
    // out before this for non-generic methods).
    for (i, arg) in args.iter().enumerate() {
      if func.bare_fn_param_mask & (1u64 << (i + 1)) != 0
        && self.is_capturing_closure(*arg)
      {
        self.report_capturing_closure_arg(i, lparen_idx);
      }
    }

    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let result_sir = self.sir.emit(Insn::Call {
      dst,
      name: call_name,
      callee_pack: self.callee_pack_of(call_name),
      args: full_args,
      ty_id: call_return_ty,
    });

    if call_return_ty != self.ty_checker.unit_type() {
      let result_val = self.values.store_runtime(0);

      self.value_stack.push(result_val);
      self.ty_stack.push(call_return_ty);
      self.sir_values.push(result_sir);
    }

    self.record_collection_struct_elem(mangled_name, dot_idx, dst);
  }

  /// Record a struct-typed `Vec` element for the backend.
  /// The generic `Option<$T>` return the mono path leaves
  /// unsubstituted carries no element type, so both consumers
  /// recover it here from the receiver's
  /// `local_struct_type_args`:
  ///
  /// - `Sir::vec_elem_tys` drives the regalloc frame budget
  ///   and codegen's flatten / re-materialize path.
  /// - `var_return_type_args` (reads only) types the matched
  ///   `Option<T>` payload as the concrete struct.
  fn record_collection_struct_elem(
    &mut self,
    mangled_name: Symbol,
    dot_idx: usize,
    call_dst: ValueId,
  ) {
    // `Vec<$T>`'s element is type arg 0 for every method. A
    // read returns `Option<$T>`; a write takes `$T`.
    let is_read = match self.interner.get(mangled_name) {
      "Vec::push" | "Vec::set" => false,
      "Vec::get" | "Vec::pop" | "Vec::remove" => true,
      _ => return,
    };

    let Some(&(_, Some(recv_sym))) = self.dot_method_recv_ty.get(&dot_idx)
    else {
      return;
    };

    let Some(elem_ty) = self
      .local_struct_type_args
      .get(&recv_sym.as_u32())
      .and_then(|args| args.first().copied())
    else {
      return;
    };

    // Only struct elements take the flatten / re-materialize
    // path. Scalars use the inline 8-byte slot the scalar
    // budget already covers, and a scalar payload resolves
    // through the match binder's own fallback.
    if !matches!(self.ty_checker.kind_of(elem_ty), Ty::Struct(_)) {
      return;
    }

    // Drives both the regalloc frame budget and codegen's
    // struct marshaling path.
    self.sir.vec_elem_tys.insert(call_dst.0, elem_ty);

    if !is_read {
      return;
    }

    let last_ty = self.ty_stack.last().copied().unwrap_or(elem_ty);
    let Ty::Enum(eid) = self.ty_checker.kind_of(last_ty) else {
      return;
    };
    let Some(enum_name) = self.ty_checker.ty_table.enum_ty(eid).map(|e| e.name)
    else {
      return;
    };

    let rta = vec![self.ty_checker.kind_of(elem_ty)];

    self
      .var_return_type_args
      .insert(enum_name.as_u32(), rta.clone());

    if let Some(ref decl) = self.pending_decl {
      self.var_return_type_args.insert(decl.name.as_u32(), rta);
    }
  }

  /// Executes `arr.push(value)` — emits `ArrayPush` SIR.
  /// Stack: [..., receiver, value]. Pops both. `owner` is
  /// the receiver's bound symbol when the receiver is a
  /// bare ident (the common case); the backend writes the
  /// realloc'd pointer back to that local's stack slot.
  fn execute_array_push(
    &mut self,
    lparen_idx: usize,
    rparen_idx: usize,
    owner: Option<Symbol>,
  ) {
    // Count explicit args (must be exactly 1).
    let has_content = lparen_idx + 1 < rparen_idx;

    if !has_content {
      let span = self.tree.spans[rparen_idx];

      self.report(ErrorKind::ArgumentCountMismatch, span);

      return;
    }

    // Pop the value argument.
    let (_val, _val_ty, val_sir) = match (
      self.value_stack.pop(),
      self.ty_stack.pop(),
      self.sir_values.pop(),
    ) {
      (Some(v), Some(t), Some(s)) => (v, t, s),
      _ => return,
    };

    // Pop the receiver (array).
    let (_arr, arr_ty, arr_sir) = match (
      self.value_stack.pop(),
      self.ty_stack.pop(),
      self.sir_values.pop(),
    ) {
      (Some(v), Some(t), Some(s)) => (v, t, s),
      _ => return,
    };

    // Carry the ELEMENT type, not the array type. Codegen's
    // float/width selection keys on a `Ty::Float`-range TyId;
    // handing it the array type (whose id sits far above the
    // float range) made a `[]float` push take the integer
    // store path and write a GPR over a slot that should hold
    // the FP register's bits — every read back came out as
    // denormal garbage. `ArrayIndex` / `ArrayStore` /
    // `ArrayPop` already pass the element type; this matches
    // them.
    let elem_ty = if let Ty::Array(aid) = self.ty_checker.kind_of(arr_ty)
      && let Some(at) = self.ty_checker.ty_table.array(aid)
    {
      at.elem_ty
    } else {
      arr_ty
    };

    self.sir.emit(Insn::ArrayPush {
      array: arr_sir,
      value: val_sir,
      ty_id: elem_ty,
      owner,
    });
  }

  /// Executes `val = arr.pop()` — emits `ArrayPop` SIR.
  /// Stack: [..., receiver]. No explicit args.
  fn execute_array_pop(&mut self, _lparen_idx: usize, _rparen_idx: usize) {
    // Pop the receiver (array).
    let (_arr, arr_ty, arr_sir) = match (
      self.value_stack.pop(),
      self.ty_stack.pop(),
      self.sir_values.pop(),
    ) {
      (Some(v), Some(t), Some(s)) => (v, t, s),
      _ => return,
    };

    // Resolve element type from array type.
    let elem_ty = if let Ty::Array(aid) = self.ty_checker.kind_of(arr_ty)
      && let Some(at) = self.ty_checker.ty_table.array(aid)
    {
      at.elem_ty
    } else {
      self.ty_checker.int_type()
    };

    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let sv = self.sir.emit(Insn::ArrayPop {
      dst,
      array: arr_sir,
      ty_id: elem_ty,
    });

    let rid = self.values.store_runtime(0);

    self.value_stack.push(rid);
    self.ty_stack.push(elem_ty);
    self.sir_values.push(sv);
  }

  /// Executes `arr.remove(index)` — emits `ArrayRemove` SIR.
  /// Stack: [..., receiver, index]. One explicit arg (the index).
  fn execute_array_remove(
    &mut self,
    lparen_idx: usize,
    rparen_idx: usize,
    owner: Option<Symbol>,
  ) {
    let has_content = lparen_idx + 1 < rparen_idx;

    if !has_content {
      let span = self.tree.spans[rparen_idx];

      self.report(ErrorKind::ArgumentCountMismatch, span);

      return;
    }

    let Some((_idx, _idx_ty, idx_sir)) = self.pop_stack_triple() else {
      return;
    };
    let Some((_arr, arr_ty, arr_sir)) = self.pop_stack_triple() else {
      return;
    };
    let elem_ty = self.array_elem_ty(arr_ty);

    self.sir.emit(Insn::ArrayRemove {
      array: arr_sir,
      index: idx_sir,
      ty_id: elem_ty,
      owner,
    });
  }

  /// Executes `tx.send(value)` — emits `ChannelSend` SIR.
  /// Stack: [..., receiver, value]. One explicit arg.
  fn execute_channel_send(&mut self, lparen_idx: usize, rparen_idx: usize) {
    let has_content = lparen_idx + 1 < rparen_idx;

    if !has_content {
      let span = self.tree.spans[rparen_idx];

      self.report(ErrorKind::ArgumentCountMismatch, span);

      return;
    }

    let Some((_val, val_ty, val_sir)) = self.pop_stack_triple() else {
      return;
    };

    let Some((_recv, recv_ty, recv_sir)) = self.pop_stack_triple() else {
      return;
    };

    // Element type flows from the Tx's T; unify with the
    // sent value so a fresh-var `T` gets pinned to the
    // concrete send-site type (first-use inference). A
    // receiver of kind `Rx<T>` never reaches this arm —
    // the dispatch guard in `execute_potential_call`
    // checks for `Ty::ChannelTx` before routing here.
    let elem_ty = match self.ty_checker.kind_of(recv_ty) {
      Ty::ChannelTx(t) => t,
      _ => self.ty_checker.fresh_var(),
    };

    let span = self.tree.spans[rparen_idx];

    self.ty_checker.unify(elem_ty, val_ty, span);

    self.sir.emit(Insn::ChannelSend {
      channel: recv_sir,
      value: val_sir,
      ty_id: elem_ty,
    });
  }

  /// Executes `t.cancelled()` on a `Task<T>` handle.
  /// Pops the receiver from the three stacks, emits
  /// `Insn::TaskCancelled { dst, task, ty_id }`, and
  /// pushes the resulting `bool` back. Downstream users
  /// read the flag through the returned value.
  fn execute_task_cancelled(&mut self) {
    let Some((_recv, _recv_ty, recv_sir)) = self.pop_stack_triple() else {
      return;
    };

    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let bool_ty = self.ty_checker.bool_type();
    let dst_sir = self.sir.emit(Insn::TaskCancelled {
      dst,
      task: recv_sir,
      ty_id: bool_ty,
    });

    let rid = self.values.store_runtime(0);

    self.value_stack.push(rid);
    self.ty_stack.push(bool_ty);
    self.sir_values.push(dst_sir);
  }

  /// Executes `t.cancel()` on a `Task<T>` handle. Pops
  /// the receiver, emits `Insn::TaskCancel { task }` —
  /// no value produced; the method is a pure side-
  /// effecting command (latches the shared flag).
  fn execute_task_cancel(&mut self) {
    let Some((_recv, _recv_ty, recv_sir)) = self.pop_stack_triple() else {
      return;
    };

    self.sir.emit(Insn::TaskCancel { task: recv_sir });
  }

  /// Executes `tx.close()` / `rx.close()` — emits
  /// `ChannelClose` SIR. Either half of the channel
  /// pair can close it; runtime wakes every parked
  /// waiter so they observe the closed state.
  /// Stack: [..., receiver]. No explicit args — any
  /// tokens between the parens are ignored.
  fn execute_channel_close(&mut self, _lparen_idx: usize, _rparen_idx: usize) {
    let Some((_recv, _recv_ty, recv_sir)) = self.pop_stack_triple() else {
      return;
    };

    self.sir.emit(Insn::ChannelClose { channel: recv_sir });
  }

  /// Executes `val = rx.recv()` — emits `ChannelRecv` SIR.
  /// Stack: [..., receiver]. No explicit args.
  fn execute_channel_recv(&mut self, _lparen_idx: usize, _rparen_idx: usize) {
    let Some((_recv, recv_ty, recv_sir)) = self.pop_stack_triple() else {
      return;
    };

    // Receiver must be `Rx<T>` — the dispatch guard in
    // `execute_potential_call` ensures that before
    // routing here.
    let elem_ty = match self.ty_checker.kind_of(recv_ty) {
      Ty::ChannelRx(t) => t,
      _ => self.ty_checker.fresh_var(),
    };

    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let sv = self.sir.emit(Insn::ChannelRecv {
      dst,
      channel: recv_sir,
      ty_id: elem_ty,
    });

    let rid = self.values.store_runtime(0);

    self.value_stack.push(rid);
    self.ty_stack.push(elem_ty);
    self.sir_values.push(sv);
  }

  /// Desugars `expr?` into:
  ///   load discriminant → compare against Ok (0)
  ///   → if Ok: extract field[1], push value
  ///   → if Err: wrap in Err, return
  fn execute_try_operator(&mut self, _idx: usize) {
    // Pop the Result/Option value from stacks.
    let (_val, val_ty, val_sir) = match (
      self.value_stack.pop(),
      self.ty_stack.pop(),
      self.sir_values.pop(),
    ) {
      (Some(v), Some(t), Some(s)) => (v, t, s),
      _ => return,
    };

    let int_ty = self.ty_checker.int_type();
    let ok_label = self.sir.next_label();
    let done_label = self.sir.next_label();

    // Read discriminant: TupleIndex(scrutinee, 0).
    let disc_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let disc_sir = self.sir.emit(Insn::TupleIndex {
      dst: disc_dst,
      tuple: val_sir,
      index: 0,
      ty_id: int_ty,
    });

    // Compare against Ok/Some discriminant (0).
    let zero_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let zero_sir = self.sir.emit(Insn::ConstInt {
      dst: zero_dst,
      value: 0,
      ty_id: int_ty,
    });

    let cmp_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let cmp_sir = self.sir.emit(Insn::BinOp {
      dst: cmp_dst,
      op: zo_sir::BinOp::Eq,
      lhs: disc_sir,
      rhs: zero_sir,
      ty_id: int_ty,
    });

    // Branch: if NOT Ok → error path.
    self.sir.emit(Insn::BranchIfNot {
      cond: cmp_sir,
      target: ok_label, // reuse as "err" label
    });

    // Ok path: extract field[1] (the payload).
    // Resolve the Ok payload type from the enum.
    let payload_ty = if let Ty::Enum(eid) = self.ty_checker.kind_of(val_ty)
      && let Some(et) = self.ty_checker.ty_table.enum_ty(eid)
    {
      let et = *et;
      let variants = self.ty_checker.ty_table.enum_variants(&et).to_vec();

      // Ok/Some is variant 0, field 0 of that variant.
      if !variants.is_empty() && variants[0].field_count > 0 {
        let field_tys = self.ty_checker.ty_table.variant_fields(&variants[0]);

        if !field_tys.is_empty() {
          field_tys[0]
        } else {
          int_ty
        }
      } else {
        int_ty
      }
    } else {
      int_ty
    };

    let ok_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let ok_sir = self.sir.emit(Insn::TupleIndex {
      dst: ok_dst,
      tuple: val_sir,
      index: 1,
      ty_id: payload_ty,
    });

    // Jump past the error path.
    self.sir.emit(Insn::Jump { target: done_label });

    // Error path: return the original value as-is.
    // (It's already Err(...) or None — just return it.)
    self.sir.emit(Insn::Label { id: ok_label });
    self.emit_return_drops();
    self.sir.emit(Insn::Return {
      value: Some(val_sir),
      ty_id: val_ty,
    });

    // Done label: Ok path continues here.
    self.sir.emit(Insn::Label { id: done_label });

    // Push the unwrapped Ok payload onto stacks.
    let rid = self.values.store_runtime(0);

    self.value_stack.push(rid);
    self.ty_stack.push(payload_ty);
    self.sir_values.push(ok_sir);
  }

  /// Returns `(sink_name, outer_sink)` where:
  ///
  /// - `sink_name = Some(sym)` when the next branching
  ///   construct is about to be pushed in expression
  ///   position — i.e. its result will be consumed by
  ///   an enclosing `imu` init, function return, outer
  ///   branch sink, or similar. `None` for
  ///   statement-position branches.
  /// - `outer_sink = Some(sym)` echoes the enclosing
  ///   branch's sink when the new branch is a nested
  ///   expression producing into it. currently only
  ///   used for documentation; the arm-exit helper
  ///   reads from `branch_stack` directly.
  ///
  /// expression-position triggers:
  /// - a pending variable declaration (`imu y =
  ///   <branch>;`, `mut y = ...`, `val y = ...`).
  /// - the enclosing function expects a non-unit
  ///   return AND the branch is the tail expression.
  ///   we approximate this by the function's
  ///   declared return type being non-unit; false
  ///   positives are harmless (an unused sink emits
  ///   one extra Store + Load).
  /// - an enclosing `BranchCtx` that already has a
  ///   `value_sink` — nested branches produce into
  ///   the outer result position.
  fn mint_branch_sink_if_expr_position(
    &mut self,
  ) -> (Option<Symbol>, Option<Symbol>) {
    let outer_sink = self.branch_stack.iter().rev().find_map(|c| c.value_sink);

    let unit_ty = self.ty_checker.unit_type();

    let in_expr_pos = self.pending_decl.is_some()
      || outer_sink.is_some()
      || self
        .current_function
        .as_ref()
        .is_some_and(|f| f.return_ty != unit_ty);

    if !in_expr_pos {
      return (None, outer_sink);
    }

    let n = self.branch_result_counter;

    self.branch_result_counter += 1;

    let sym = self.interner.intern(&format!("__branch_result_{n}__"));

    (Some(sym), outer_sink)
  }

  /// Emit a `Store` from the current top-of-stack into
  /// a branch's value sink, consuming that top. no-op
  /// when the sink is absent or the stacks are empty
  /// (the arm exited via return / break / continue and
  /// already consumed its value).
  fn emit_branch_sink_store(&mut self, ctx_idx: usize) {
    let ctx = match self.branch_stack.get(ctx_idx) {
      Some(c) => c.clone(),
      None => return,
    };

    let sink = match ctx.value_sink {
      Some(s) => s,
      None => return,
    };

    // Only store if the arm actually produced a fresh
    // value on top of the stack. If `sir_values.len()`
    // is the SAME (or less) than when the branch was
    // entered, the arm ran purely for side effects
    // (`high = mid - 1;`, etc.) and the current top
    // belongs to an enclosing construct (e.g. the
    // parent while's condition). Popping it here would
    // silently corrupt the parent.
    if (self.sir_values.len() as u32) <= ctx.stack_depth_at_entry {
      return;
    }

    let top_sir = match self.sir_values.last().copied() {
      Some(s) => s,
      None => return,
    };

    let top_ty = match self.ty_stack.last().copied() {
      Some(t) => t,
      None => return,
    };

    // First arm to Store sets the sink type; later arms
    // unify against it. On a mismatch, point the primary
    // caret at this arm's value and the secondary at the
    // first arm's — the two conflicting values, not the
    // construct keyword.
    let sink_ty = if let Some(prev) = ctx.value_sink_ty {
      match self.ty_checker.unify_silent(prev, top_ty) {
        Some(ty_id) => ty_id,
        None => {
          let first = ctx.value_sink_value.unwrap_or(top_sir);
          let primary_name = self.ty_display_name(top_ty);
          let secondary_name = self.ty_display_name(prev);

          self.report_value_mismatch(
            MismatchValue {
              value: top_sir,
              ty_name: &primary_name,
            },
            MismatchValue {
              value: first,
              ty_name: &secondary_name,
            },
            ctx.span,
          );

          prev
        }
      }
    } else {
      if let Some(c) = self.branch_stack.get_mut(ctx_idx) {
        c.value_sink_ty = Some(top_ty);
        c.value_sink_value = Some(top_sir);
      }

      top_ty
    };

    self.sir.emit(Insn::Store {
      name: sink,
      value: top_sir,
      ty_id: sink_ty,
    });

    self.value_stack.pop();
    self.ty_stack.pop();
    self.sir_values.pop();
  }

  /// Emit a `Load` from a branch's value sink at the
  /// merge point, pushing the loaded value onto the
  /// stacks as the branch expression's result. no-op
  /// when the sink is absent.
  fn emit_branch_sink_load(&mut self, ctx: &BranchCtx) {
    let sink = match ctx.value_sink {
      Some(s) => s,
      None => return,
    };

    // No arm ever stored — the branch was allocated a
    // sink eagerly (non-unit function, etc.) but the
    // arms never produced a value (pure statements).
    // Skip the Load entirely; emitting a Load against
    // an uninitialised slot pushes garbage onto the
    // stacks and corrupts downstream.
    let ty = match ctx.value_sink_ty {
      Some(t) => t,
      None => return,
    };

    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let sv = self.sir.emit(Insn::Load {
      dst,
      src: LoadSource::Local(sink),
      ty_id: ty,
    });

    let rid = self.values.store_runtime(0);

    self.value_stack.push(rid);
    self.ty_stack.push(ty);
    self.sir_values.push(sv);
  }

  fn execute_if(&mut self, start_idx: usize, _end_idx: usize) {
    let end_label = self.sir.next_label();
    let else_label = self.sir.next_label();

    let (value_sink, _existing_outer) =
      self.mint_branch_sink_if_expr_position();

    self.branch_stack.push(BranchCtx {
      kind: BranchKind::If,
      span: self.tree.spans[start_idx],
      end_label,
      else_label: Some(else_label),
      loop_label: None,
      branch_emitted: false,
      for_counter: None,
      scope_depth: self.scope_stack.len(),
      value_sink,
      value_sink_ty: None,
      value_sink_value: None,
      stack_depth_at_entry: self.sir_values.len() as u32,
    });
  }

  /// Lower `match scrutinee { pat => body, ... }` to a
  /// cmp-chain of if-else-if-else lines in SIR. Slice 1 of
  /// `PLAN_MATCH` — literal int patterns + wildcard only, arm
  /// bodies run for side effects (no result-value
  /// unification). Enum patterns, string/bool literals, and
  /// match-as-expression are follow-up slices.
  ///
  /// Tree layout after `handle_match_keyword`:
  /// ```text
  ///   Match (idx)
  ///     <scrutinee expression nodes>
  ///     LBrace
  ///       <pat, FatArrow, body..., Comma>*
  ///     RBrace
  /// ```
  /// Emit the discriminant check + bindings for a nested
  /// enum pattern `Ident::Ident[(bindings)]` appearing
  /// inside another enum variant's payload.
  ///
  /// `parent_scrut` is the SIR value of the surrounding
  /// variant's payload struct. `ctx.field_index` is the
  /// slot to read inside that struct (already offset by
  /// `+1` past the discriminant). `ctx.field_ty` is the
  /// static type of the field — must resolve to an enum.
  /// Returns the index AFTER the consumed pattern (past
  /// the closing `)` if a payload list is present, else
  /// past the variant Ident).
  fn emit_nested_enum_pattern(
    &mut self,
    parent_scrut: ValueId,
    ctx: NestedEnumPatCtx<'_>,
  ) -> Option<usize> {
    let NestedEnumPatCtx {
      field_index,
      field_ty,
      pat_start,
      pat_end,
      next_arm_label,
      arm_bindings,
      int_ty,
    } = ctx;
    let enum_sym = match self.node_value(pat_start) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return None,
    };
    let var_sym = match self.node_value(pat_start + 2) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return None,
    };

    // Fast path: direct hit by name. Falls back to the
    // prefix scan for monomorphized enums where the user
    // wrote the unmangled `Result` and the table holds
    // `Result__StrInt`.
    let entry = self.find_enum(enum_sym).or_else(|| {
      let enum_name_str = self.interner.get(enum_sym).to_owned();
      let prefix = format!("{enum_name_str}__");

      self.enum_defs.iter().copied().find(|e| {
        let n = self.interner.get(e.0);

        n == enum_name_str || n.starts_with(&prefix)
      })
    })?;
    let (_, ety_id, _) = entry;
    let enum_ty = *self.ty_checker.ty_table.enum_ty(ety_id)?;

    let var_str = self.interner.get(var_sym).to_owned();
    let variants = self.ty_checker.ty_table.enum_variants(&enum_ty);
    let variant = *variants
      .iter()
      .find(|v| self.interner.get(v.name) == var_str)?;

    // Read the parent's field as the nested scrutinee.
    let nested_scrut_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let nested_scrut = self.sir.emit(Insn::TupleIndex {
      dst: nested_scrut_dst,
      tuple: parent_scrut,
      index: field_index,
      ty_id: field_ty,
    });

    // Read the nested discriminant from slot 0.
    let disc_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let disc_sir = self.sir.emit(Insn::TupleIndex {
      dst: disc_dst,
      tuple: nested_scrut,
      index: 0,
      ty_id: int_ty,
    });

    // Compare against the nested variant's discriminant.
    let exp_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let exp_sir = self.sir.emit(Insn::ConstInt {
      dst: exp_dst,
      value: variant.discriminant as u64,
      ty_id: int_ty,
    });

    let cmp_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let cmp_sir = self.sir.emit(Insn::BinOp {
      dst: cmp_dst,
      op: zo_sir::BinOp::Eq,
      lhs: disc_sir,
      rhs: exp_sir,
      ty_id: int_ty,
    });

    self.sir.emit(Insn::BranchIfNot {
      cond: cmp_sir,
      target: next_arm_label,
    });

    // Walk the payload bindings (if any). Each binding
    // position can itself be a nested enum pattern —
    // recurse via the same helper so arbitrary depth
    // works (`A(B(C(n)))`).
    if pat_start + 3 >= pat_end
      || self.tree.nodes[pat_start + 3].token != Token::LParen
    {
      return Some(pat_start + 3);
    }

    let raw_fields = self.ty_checker.ty_table.variant_fields(&variant).to_vec();
    let nested_field_tys: Vec<TyId> = raw_fields
      .iter()
      .map(|ty_id| self.ty_checker.resolve_id(*ty_id))
      .collect();

    let mut bind_idx = pat_start + 4;
    let mut field_i: u32 = 0;
    let mut depth = 1_i32;

    while bind_idx < pat_end && field_i < variant.field_count {
      let tok = self.tree.nodes[bind_idx].token;

      match tok {
        Token::LParen => depth += 1,
        Token::RParen => {
          depth -= 1;

          if depth == 0 {
            return Some(bind_idx + 1);
          }
        }
        _ => {}
      }

      if tok == Token::Comma {
        bind_idx += 1;

        continue;
      }

      let nested_inner = tok == Token::Ident
        && bind_idx + 2 < pat_end
        && self.tree.nodes[bind_idx + 1].token == Token::ColonColon
        && self.tree.nodes[bind_idx + 2].token == Token::Ident;

      if nested_inner {
        let inner_ty = nested_field_tys
          .get(field_i as usize)
          .copied()
          .unwrap_or(int_ty);
        let after = self
          .emit_nested_enum_pattern(
            nested_scrut,
            NestedEnumPatCtx {
              field_index: field_i + 1,
              field_ty: inner_ty,
              pat_start: bind_idx,
              pat_end,
              next_arm_label,
              arm_bindings,
              int_ty,
            },
          )
          .unwrap_or(bind_idx + 3);

        bind_idx = after;
        field_i += 1;

        continue;
      }

      if tok == Token::Ident
        && let Some(NodeValue::Symbol(bind_sym)) = self.node_value(bind_idx)
      {
        let inner_ty = nested_field_tys
          .get(field_i as usize)
          .copied()
          .unwrap_or(int_ty);
        let field_dst = ValueId(self.sir.next_value_id);

        self.sir.next_value_id += 1;

        let field_sir = self.sir.emit(Insn::TupleIndex {
          dst: field_dst,
          tuple: nested_scrut,
          index: field_i + 1,
          ty_id: inner_ty,
        });

        self.sir.emit(Insn::VarDef {
          name: bind_sym,
          ty_id: inner_ty,
          init: Some(field_sir),
          mutability: Mutability::No,
          pubness: Pubness::No,
        });

        self.sir.emit(Insn::Store {
          name: bind_sym,
          value: field_sir,
          ty_id: inner_ty,
        });

        let rid = self.values.store_runtime(0);

        self.push_local(Local {
          name: bind_sym,
          ty_id: inner_ty,
          value_id: rid,
          pubness: Pubness::No,
          mutability: Mutability::No,
          sir_value: Some(field_sir),
          local_kind: LocalKind::Variable,
          auto_drop: AutoDrop::No,
          owning_pack: None,
          span: Span::ZERO,
        });

        *arm_bindings += 1;
        field_i += 1;
      }

      bind_idx += 1;
    }

    Some(bind_idx)
  }

  /// Emit a match arm whose pattern is a struct
  /// destructuring `Type { f1, f2: lit, .. }`.
  ///
  /// For each field in the pattern:
  ///   - bare `Ident` binds the field's value to a local
  ///     of the same name;
  ///   - `Ident: literal` emits `field == literal`, branching
  ///     to `next_arm_label` on mismatch (no binding);
  ///   - `..` matches any remaining fields without binding.
  ///
  /// The struct's name is at `pat_idx`; the field list runs
  /// between `LBrace` (pat_idx + 1) and the matching
  /// `RBrace` at top-level depth. Field names are resolved
  /// against the struct's static field table for index +
  /// type. The scrutinee is reloaded fresh per arm —
  /// matches the per-arm reload pattern used by
  /// `is_enum_pat` so register-allocator liveness stays
  /// correct across arms.
  fn emit_struct_pattern_arm(&mut self, ctx: StructPatArmCtx<'_>) {
    let StructPatArmCtx {
      scrutinee_sym,
      scrutinee_ty,
      pat_idx,
      arrow_idx,
      next_arm_label,
      arm_bindings,
    } = ctx;

    // Find the matching `}` of the struct pattern.
    let mut depth = 1_i32;
    let mut close_idx = arrow_idx;

    for (j, node) in self.tree.nodes_in((pat_idx + 2)..arrow_idx) {
      match node.token {
        Token::LBrace => depth += 1,
        Token::RBrace => {
          depth -= 1;

          if depth == 0 {
            close_idx = j;

            break;
          }
        }
        _ => {}
      }
    }

    // Resolve the struct's field table. Without a struct
    // type we can't bind fields — quietly skip; codegen
    // will treat the arm as wildcard at worst.
    let fields = match self.ty_checker.kind_of(scrutinee_ty) {
      Ty::Struct(sid) => self
        .ty_checker
        .ty_table
        .struct_ty(sid)
        .map(|st| self.ty_checker.ty_table.struct_fields(st).to_vec()),
      _ => None,
    };

    let fields = match fields {
      Some(f) => f,
      None => return,
    };

    // Reload the scrutinee for this arm.
    let scrut_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let scrut_reload = if let Some(sym) = scrutinee_sym {
      self.sir.emit(Insn::Load {
        dst: scrut_dst,
        src: LoadSource::Local(sym),
        ty_id: scrutinee_ty,
      })
    } else {
      scrut_dst
    };

    // Walk pattern fields between `{` and `}`.
    let mut i = pat_idx + 2;

    while i < close_idx {
      let tok = self.tree.nodes[i].token;

      // Skip commas + the rest pattern `..`.
      if tok == Token::Comma {
        i += 1;

        continue;
      }

      if tok == Token::DotDot {
        i += 1;

        continue;
      }

      // Each pattern field must start with an Ident — the
      // name resolves against the struct's field table.
      if tok != Token::Ident {
        i += 1;

        continue;
      }

      let field_name = match self.node_value(i) {
        Some(NodeValue::Symbol(s)) => s,
        _ => {
          i += 1;

          continue;
        }
      };

      let resolved = fields
        .iter()
        .enumerate()
        .find(|(_, f)| f.name == field_name);

      let (field_idx, field_ty) = match resolved {
        Some((idx, f)) => (idx as u32, f.ty_id),
        None => {
          i += 1;

          continue;
        }
      };

      // Read the field once for either the binding or
      // the literal compare.
      let field_dst = ValueId(self.sir.next_value_id);

      self.sir.next_value_id += 1;

      let field_sir = self.sir.emit(Insn::TupleIndex {
        dst: field_dst,
        tuple: scrut_reload,
        index: field_idx,
        ty_id: field_ty,
      });

      let next = i + 1;

      // Field with literal-match: `name: literal`.
      if next + 1 < close_idx
        && self.tree.nodes[next].token == Token::Colon
        && matches!(
          self.tree.nodes[next + 1].token,
          Token::Int
            | Token::Float
            | Token::Char
            | Token::Bytes
            | Token::True
            | Token::False
            | Token::String
        )
      {
        let lit_idx = next + 1;
        let lit_tok = self.tree.nodes[lit_idx].token;
        let pat_dst = ValueId(self.sir.next_value_id);

        self.sir.next_value_id += 1;

        let pat_sir = match lit_tok {
          Token::Int => {
            let value = match self.node_value(lit_idx) {
              Some(NodeValue::Literal(l)) => {
                self.literals.int_literals[l as usize]
              }
              _ => 0,
            };

            self.sir.emit(Insn::ConstInt {
              dst: pat_dst,
              value,
              ty_id: field_ty,
            })
          }
          Token::Float => {
            let value = match self.node_value(lit_idx) {
              Some(NodeValue::Literal(l)) => {
                self.literals.float_literals[l as usize]
              }
              _ => 0.0,
            };
            let value = self.float_literal_value(value, field_ty);

            self.sir.emit(Insn::ConstFloat {
              dst: pat_dst,
              value,
              ty_id: field_ty,
            })
          }
          Token::True | Token::False => self.sir.emit(Insn::ConstBool {
            dst: pat_dst,
            value: lit_tok == Token::True,
            ty_id: field_ty,
          }),
          Token::Char => {
            let value = match self.node_value(lit_idx) {
              Some(NodeValue::Literal(l)) => {
                self.literals.char_literals[l as usize] as u64
              }
              _ => 0,
            };

            self.sir.emit(Insn::ConstInt {
              dst: pat_dst,
              value,
              ty_id: field_ty,
            })
          }
          Token::String => {
            let sym = match self.node_value(lit_idx) {
              Some(NodeValue::Symbol(s)) => s,
              _ => self.interner.intern(""),
            };

            self.sir.emit(Insn::ConstString {
              dst: pat_dst,
              symbol: sym,
              ty_id: field_ty,
            })
          }
          _ => pat_dst,
        };

        let cmp_dst = ValueId(self.sir.next_value_id);

        self.sir.next_value_id += 1;

        let cmp_sir = self.sir.emit(Insn::BinOp {
          dst: cmp_dst,
          op: zo_sir::BinOp::Eq,
          lhs: field_sir,
          rhs: pat_sir,
          ty_id: field_ty,
        });

        self.sir.emit(Insn::BranchIfNot {
          cond: cmp_sir,
          target: next_arm_label,
        });

        i = lit_idx + 1;

        continue;
      }

      // Bare `Ident` — bind the field to a local of the
      // same name.
      self.sir.emit(Insn::VarDef {
        name: field_name,
        ty_id: field_ty,
        init: Some(field_sir),
        mutability: Mutability::No,
        pubness: Pubness::No,
      });

      self.sir.emit(Insn::Store {
        name: field_name,
        value: field_sir,
        ty_id: field_ty,
      });

      let rid = self.values.store_runtime(0);

      self.push_local(Local {
        name: field_name,
        ty_id: field_ty,
        value_id: rid,
        pubness: Pubness::No,
        mutability: Mutability::No,
        sir_value: Some(field_sir),
        local_kind: LocalKind::Variable,
        auto_drop: AutoDrop::No,
        owning_pack: None,
        span: Span::ZERO,
      });

      *arm_bindings += 1;
      i = next;
    }
  }

  fn execute_match(&mut self, start_idx: usize, end_idx: usize) {
    // Compile-time-known scrutinee value, used by the
    // dead-arm pass to flag arms that provably can't fire
    // (e.g. `match "zo" { "ivs" => ..., "zo" => ..., _ }`
    // — `"ivs"` is unreachable). Constructed below from the
    // scrutinee's tail Const insn when foldable.
    enum KnownScrutinee {
      Str(Symbol),
      Int(u64),
      Bool(bool),
    }

    // Provisional skip — the main loop must not re-visit the
    // match's nodes after we return. Tightened below to
    // `rbrace_idx + 1` once we locate the match's own `}`.
    // Without the tightening, parser trees where `Match`'s
    // child span reaches past the match's `}` (e.g. when a
    // guard arm's `If` sub-node inflates the sibling count)
    // would cause execute_match to swallow the enclosing
    // block's `}` — main would never emit its epilogue
    // `Return` and the binary SIGILL'd.
    self.skip_until = end_idx;

    // -- 1. Locate the LBrace that opens the arm block ------
    let lbrace_idx = match (start_idx + 1..end_idx)
      .find(|&j| self.tree.nodes[j].token == Token::LBrace)
    {
      Some(i) => i,
      None => return,
    };

    // -- 2. Locate the matching RBrace at depth 0 -----------
    let mut depth = 1_i32;
    let mut rbrace_idx = end_idx;

    for (j, node) in self.tree.nodes_in((lbrace_idx + 1)..end_idx) {
      match node.token {
        Token::LBrace => depth += 1,
        Token::RBrace => {
          depth -= 1;
          if depth == 0 {
            rbrace_idx = j;
            break;
          }
        }
        _ => {}
      }
    }

    // Tighten skip range: resume the outer loop AT the first
    // node past the match's own `}` — anything beyond that is
    // an outer sibling (the enclosing block's `}`, the next
    // statement, …) that we must NOT swallow.
    if rbrace_idx < end_idx {
      self.skip_until = rbrace_idx + 1;
    }

    // -- 3. Execute the scrutinee expression ----------------
    // Stream each scrutinee node through `execute_node` so
    // its sir_values top is the scrutinee's SIR value at the
    // end. Same pattern `execute_closure` already uses for
    // its body range.
    let saved_skip = self.skip_until;

    self.skip_until = 0;

    let stack_before = self.sir_values.len();

    for i in (start_idx + 1)..lbrace_idx {
      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);
    }

    self.skip_until = saved_skip;

    // Pop the scrutinee's value off the three stacks. We
    // capture its **symbol** (for re-loading per arm) and type,
    // NOT the single ValueId. Reusing one ValueId across all
    // arms breaks the register allocator's liveness tracking —
    // it frees the scrutinee's register after the first CMP,
    // and the second arm's pattern constant overwrites it.
    // Emitting a fresh `Insn::Load` per arm gives each a
    // dedicated ValueId with correct local liveness.
    let scrutinee_ty = self
      .ty_stack
      .last()
      .copied()
      .unwrap_or(self.ty_checker.int_type());

    // Determine the scrutinee's backing symbol for per-arm
    // reloads by inspecting what SIR the scrutinee walk left
    // behind. Two cases:
    //   1. The scrutinee is a BARE stored local — the walk's
    //      tail Insn is `Load { src: Local(sym) }` and a prior
    //      `Store { name: sym }` exists. Reuse `sym` directly
    //      so we don't redundantly spill.
    //   2. Everything else (literal, parameter, tuple literal,
    //      BinOp, call, index expr, ...) — materialize the
    //      top-of-stack SIR value into a synthetic local
    //      `__match_scrut__` so per-arm `Load`s have a
    //      well-defined source with the correct (possibly
    //      compound) scrutinee type.
    //
    // The earlier heuristic — "first Ident in the scrutinee
    // token range" — misfired on compound scrutinees like
    // `match (a, b)` where it picked `a` (a scalar int) as the
    // scrutinee symbol, then per-arm `TupleIndex` read the
    // wrong memory and every arm silently failed.
    let tail_load_sym = match self.sir.instructions.last() {
      Some(Insn::Load {
        src: LoadSource::Local(sym),
        ..
      }) => Some(*sym),
      Some(Insn::Load {
        src: LoadSource::Param(idx),
        ..
      }) => {
        // Recover the parameter's symbol from the
        // current function's param list so rta
        // propagation can find `var_return_type_args`
        // entries stored at param-push time.
        self
          .current_function
          .as_ref()
          .and_then(|ctx| self.find_fun(ctx.name))
          .and_then(|fd| fd.params.get(*idx as usize))
          .map(|(sym, _)| *sym)
      }
      _ => None,
    };

    // Compile-time-known scrutinee value, captured for the
    // dead-arm pass below. Folding (e.g. `"z" ++ "o"`) leaves
    // a single Const insn as the most recent emission. If the
    // scrutinee isn't const-foldable, this stays `None` and
    // dead-arm detection is skipped.
    let known_scrutinee: Option<KnownScrutinee> =
      match self.sir.instructions.last() {
        Some(Insn::ConstString { symbol, .. }) => {
          Some(KnownScrutinee::Str(*symbol))
        }
        Some(Insn::ConstInt { value, .. }) => Some(KnownScrutinee::Int(*value)),
        Some(Insn::ConstBool { value, .. }) => {
          Some(KnownScrutinee::Bool(*value))
        }
        _ => None,
      };

    let scrutinee_sym = if let Some(sym) = tail_load_sym
      && self.sir.has_store(sym)
    {
      Some(sym)
    } else if let Some(sir_val) = self.sir_values.last().copied() {
      // Suffix the synthetic scrutinee local with the next
      // label id so nested matches don't clobber each other —
      // the inner match's `Store __match_scrut__` would
      // overwrite the outer's storage, and the outer's bindings
      // (which read field offsets from the same slot's pointer)
      // would silently pull payload bytes from the inner enum.
      let scrut_sym = self
        .interner
        .intern(&format!("__match_scrut_{}__", self.sir.next_label_id));

      self.sir.emit(Insn::Store {
        name: scrut_sym,
        value: sir_val,
        ty_id: scrutinee_ty,
      });

      // Propagate the producing Call's `return_type_args` to
      // the synthetic scrutinee — without this, a directly-
      // matched FFI call returning a parameterized enum
      // (`match read_file(path) { Result::Pass(text) => ... }`)
      // resolves variant payload types from the enum's fresh
      // generic vars instead of the call's concrete `[Str,
      // Int]`. The bound path (`imu r := call()`) already
      // does this via `pending_decl`; the direct path didn't.
      let call_name =
        self.sir.definition(sir_val).and_then(|index| {
          match &self.sir.instructions[index] {
            Insn::Call { name, .. } => Some(*name),
            _ => None,
          }
        });

      if let Some(cname) = call_name
        && let Some(fd) = self.find_fun(cname)
        && !fd.return_type_args.is_empty()
      {
        self
          .var_return_type_args
          .insert(scrut_sym.as_u32(), fd.return_type_args.clone());
      }

      // Propagate rta from the source variable when
      // the scrutinee was loaded from a local (e.g.
      // `match body` where `body: Option<str>` is a
      // function parameter whose rta was stored at
      // param-push time). Without this, the synthetic
      // __match_scrut_N__ has no rta and the match
      // arm's variant field types stay unsubstituted.
      if !self.var_return_type_args.contains_key(&scrut_sym.as_u32())
        && let Some(src_sym) = tail_load_sym
        && let Some(rta) =
          self.var_return_type_args.get(&src_sym.as_u32()).cloned()
      {
        self.var_return_type_args.insert(scrut_sym.as_u32(), rta);
      }

      Some(scrut_sym)
    } else {
      None
    };

    while self.sir_values.len() > stack_before {
      self.sir_values.pop();
      self.value_stack.pop();
      self.ty_stack.pop();
    }

    // -- 4. Walk the arms ------------------------------------
    // Detect if the match is in expression position (result
    // will be consumed by a pending declaration, an outer
    // branch's value sink, or as a function's implicit
    // return). The outer-sink branch catches the
    // `if true { match … } else { … }` shape — the `if`'s
    // `LBrace` has already taken `pending_decl` by the time
    // we get here, so a `pending_decl.is_some()` check
    // alone would miss it and the match would emit no
    // result-Load, leaving the `if`'s value-sink stale.
    let outer_sink_active = self
      .branch_stack
      .iter()
      .rev()
      .any(|c| c.value_sink.is_some());
    let is_expr_match = self.pending_decl.is_some()
      || outer_sink_active
      || self
        .current_function
        .as_ref()
        .is_some_and(|f| f.return_ty != self.ty_checker.unit_type());

    // Bracket the arm walk in its own scope. `execute_match`
    // bypasses the normal `LBrace`/`RBrace` handlers (it
    // sets `skip_until = rbrace_idx + 1`), so without this
    // explicit `push_scope`/`pop_scope` the arm-pattern
    // bindings (`Option::Some(n) => ...`) push into the
    // OUTER scope, and the outer `pending_decl` (the
    // `imu b: int = match ...;` binding) stays visible to
    // the arm body — its `finalize_pending_decl` call
    // consumes the outer decl mid-arm, push-locals `b` at
    // an inner index, and the later arm cleanup truncates
    // `locals` without rolling back `local_scope`. The
    // stale `b → idx` entry then panics any later
    // `lookup_local(b)`. The scope's own
    // `saved_pending_decl` handling takes the outer decl
    // and restores it at `pop_scope`, so the `;` outside
    // the match finalizes correctly against the match's
    // result-Load value.
    self.push_scope();

    let end_label = self.sir.next_label();
    let mut arm_idx = lbrace_idx + 1;
    let mut match_result_ty: Option<TyId> = None;
    let mut match_result_sym: Option<Symbol> = None;

    // Exhaustiveness state. For finite scrutinee types
    // (bool, enum) we track which constructors each arm
    // covers; the post-loop check emits
    // `NonExhaustiveMatch` if any are missing AND no
    // wildcard arm appeared. Infinite types
    // (int, float, str, char, bytes) require a wildcard
    // outright — their value space can't be enumerated.
    let mut seen_wildcard = false;
    let mut seen_true = false;
    let mut seen_false = false;
    let mut seen_variants: HashSet<Symbol> = HashSet::default();

    // Dead-arm pass state. Once any arm has provably matched
    // a known-const scrutinee, every subsequent arm is dead.
    // `dead_arm_pending_warnings` accumulates spans so we can
    // emit them after the arm-walk (the borrow checker
    // forbids `report_error` calls mid-walk while `self`
    // is held mutably for SIR emission).
    let mut matched_already = false;
    let mut dead_arm_pending_warnings: Vec<Span> = Vec::new();

    while arm_idx < rbrace_idx {
      // Skip any stray comma from the previous arm.
      while arm_idx < rbrace_idx
        && self.tree.nodes[arm_idx].token == Token::Comma
      {
        arm_idx += 1;
      }

      if arm_idx >= rbrace_idx {
        break;
      }

      // Pattern is the first node; find the FatArrow that
      // separates it from the body.
      let pat_idx = arm_idx;
      let mut arrow_idx = None;

      for (j, node) in self.tree.nodes_in(pat_idx..rbrace_idx) {
        if node.token == Token::FatArrow {
          arrow_idx = Some(j);
          break;
        }
      }

      let arrow_idx = match arrow_idx {
        Some(i) => i,
        None => break,
      };

      // Body range: arrow_idx + 1 .. body_end (exclusive).
      //
      // Block-bodied arms (`Pat => { ... }`) don't require a
      // trailing comma — the closing `}` separates them from
      // the next arm. The generic comma-search overruns into
      // the next arm in that case, fusing two arms into one.
      // Detect block bodies up-front and stop right after the
      // matching `}`; everything else still scans for the
      // next top-level comma.
      let body_starts_with_brace = arrow_idx + 1 < rbrace_idx
        && self.tree.nodes[arrow_idx + 1].token == Token::LBrace;
      let mut body_depth = 0_i32;
      let mut body_end = rbrace_idx;

      if body_starts_with_brace {
        for (j, node) in self.tree.nodes_in((arrow_idx + 1)..rbrace_idx) {
          match node.token {
            Token::LBrace => body_depth += 1,
            Token::RBrace => {
              body_depth -= 1;

              if body_depth == 0 {
                body_end = j + 1;

                break;
              }
            }
            _ => {}
          }
        }
      } else {
        for (j, node) in self.tree.nodes_in((arrow_idx + 1)..rbrace_idx) {
          let tok = node.token;

          match tok {
            Token::LParen | Token::LBrace | Token::LBracket => body_depth += 1,
            Token::RParen | Token::RBrace | Token::RBracket => body_depth -= 1,
            Token::Comma if body_depth == 0 => {
              body_end = j;
              break;
            }
            _ => {}
          }
        }
      }

      // -- Emit the arm ------------------------------------
      let pat_tok = self.tree.nodes[pat_idx].token;
      let is_wildcard = pat_tok == Token::Ident
        && matches!(
          self.node_value(pat_idx),
          Some(NodeValue::Symbol(s)) if s == Symbol::UNDERSCORE
        );

      let next_arm_label = self.sir.next_label();

      // Number of locals introduced by this arm's pattern.
      // Popped after the body executes.
      let mut arm_bindings: u32 = 0;

      // Detect enum variant pattern: Ident :: Ident [( bindings )]
      let is_enum_pat = !is_wildcard
        && pat_tok == Token::Ident
        && pat_idx + 2 < arrow_idx
        && self.tree.nodes[pat_idx + 1].token == Token::ColonColon
        && self.tree.nodes[pat_idx + 2].token == Token::Ident;

      // Record what this arm covers for the exhaustiveness
      // check below. Done before lowering so the post-loop
      // check sees every arm regardless of how its body
      // emits.
      if is_wildcard {
        seen_wildcard = true;
      } else if pat_tok == Token::True {
        seen_true = true;
      } else if pat_tok == Token::False {
        seen_false = true;
      } else if is_enum_pat
        && let Some(NodeValue::Symbol(variant_sym)) =
          self.node_value(pat_idx + 2)
      {
        seen_variants.insert(variant_sym);
      }

      // Dead-arm detection: only meaningful when the
      // scrutinee folded to a const literal. If a prior arm
      // already matched, this arm can never fire — warn.
      // Otherwise, compare this arm's literal pattern (if
      // any) against the known scrutinee value; mismatch ⇒
      // this arm can't fire either; match ⇒ this arm is the
      // live one and every later arm is dead.
      if let Some(known) = &known_scrutinee {
        if matched_already {
          dead_arm_pending_warnings.push(self.tree.spans[pat_idx]);
        } else if is_wildcard {
          matched_already = true;
        } else {
          let arm_matches = match (known, pat_tok) {
            (KnownScrutinee::Str(scrut_sym), Token::String) => {
              // Parser stores string-literal patterns as
              // `NodeValue::Symbol` directly (see
              // `parser.rs:2238-2242`); the symbol IS the
              // interned string. Compare it against the
              // scrutinee's interned symbol for equality.
              matches!(
                self.node_value(pat_idx),
                Some(NodeValue::Symbol(sym)) if sym == *scrut_sym
              )
            }
            (KnownScrutinee::Int(scrut_v), Token::Int) => matches!(
              self.node_value(pat_idx),
              Some(NodeValue::Literal(lit))
                if self.literals.int_literals[lit as usize] == *scrut_v
            ),
            (KnownScrutinee::Bool(true), Token::True) => true,
            (KnownScrutinee::Bool(false), Token::False) => true,
            _ => false,
          };

          if arm_matches {
            matched_already = true;
          } else if matches!(
            pat_tok,
            Token::String | Token::Int | Token::True | Token::False
          ) {
            dead_arm_pending_warnings.push(self.tree.spans[pat_idx]);
          }
        }
      }

      // Detect tuple pattern: `(a, b, ..)`. LParen opens a
      // tuple pattern only at pattern position — parameter
      // lists, calls, and unary grouping never appear here.
      let is_tuple_pat = !is_wildcard && pat_tok == Token::LParen;

      // Detect struct pattern: `Rect { x, y: lit, .. }`.
      // The leading Ident is the struct's name and the
      // immediately-following `{` distinguishes this from
      // a plain Ident binding (which has FatArrow next)
      // and from an enum pattern (which has `::` next).
      let is_struct_pat = !is_wildcard
        && pat_tok == Token::Ident
        && pat_idx + 1 < arrow_idx
        && self.tree.nodes[pat_idx + 1].token == Token::LBrace;

      if !is_wildcard
        && matches!(
          pat_tok,
          Token::Int
            | Token::Char
            | Token::Bytes
            | Token::Float
            | Token::True
            | Token::False
            | Token::String
        )
      {
        // Primitive/string literal pattern: emit reload,
        // const, compare, branch.
        let scrut_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let scrut_reload = if let Some(sym) = scrutinee_sym {
          self.sir.emit(Insn::Load {
            dst: scrut_dst,
            src: LoadSource::Local(sym),
            ty_id: scrutinee_ty,
          })
        } else {
          scrut_dst
        };

        let pat_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let pat_sir = match pat_tok {
          Token::Int => {
            let value = match self.node_value(pat_idx) {
              Some(NodeValue::Literal(lit)) => {
                self.literals.int_literals[lit as usize]
              }
              _ => 0,
            };

            self.sir.emit(Insn::ConstInt {
              dst: pat_dst,
              value,
              ty_id: scrutinee_ty,
            })
          }
          Token::Char => {
            let value = match self.node_value(pat_idx) {
              Some(NodeValue::Literal(lit)) => {
                self.literals.char_literals[lit as usize] as u64
              }
              _ => 0,
            };

            self.sir.emit(Insn::ConstInt {
              dst: pat_dst,
              value,
              ty_id: self.ty_checker.char_type(),
            })
          }
          Token::Bytes => {
            let symbol = match self.node_value(pat_idx) {
              Some(NodeValue::Literal(lit)) => {
                self.literals.string_literals[lit as usize]
              }
              _ => Symbol(0),
            };

            self.sir.emit(Insn::ConstString {
              dst: pat_dst,
              symbol,
              ty_id: self.ty_checker.bytes_type(),
            })
          }
          Token::Float => {
            let value = match self.node_value(pat_idx) {
              Some(NodeValue::Literal(lit)) => {
                self.literals.float_literals[lit as usize]
              }
              _ => 0.0,
            };
            let value = self.float_literal_value(value, scrutinee_ty);

            self.sir.emit(Insn::ConstFloat {
              dst: pat_dst,
              value,
              ty_id: scrutinee_ty,
            })
          }
          Token::True => self.sir.emit(Insn::ConstBool {
            dst: pat_dst,
            value: true,
            ty_id: self.ty_checker.bool_type(),
          }),
          Token::False => self.sir.emit(Insn::ConstBool {
            dst: pat_dst,
            value: false,
            ty_id: self.ty_checker.bool_type(),
          }),
          Token::String => {
            let symbol = match self.node_value(pat_idx) {
              Some(NodeValue::Literal(lit)) => {
                self.literals.identifiers[lit as usize]
              }
              Some(NodeValue::Symbol(sym)) => sym,
              _ => self.interner.intern(""),
            };

            self.sir.emit(Insn::ConstString {
              dst: pat_dst,
              symbol,
              ty_id: self.ty_checker.str_type(),
            })
          }
          _ => pat_dst,
        };

        let cmp_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let cmp_sir = self.sir.emit(Insn::BinOp {
          dst: cmp_dst,
          op: zo_sir::BinOp::Eq,
          lhs: scrut_reload,
          rhs: pat_sir,
          ty_id: scrutinee_ty,
        });

        self.sir.emit(Insn::BranchIfNot {
          cond: cmp_sir,
          target: next_arm_label,
        });
      } else if is_enum_pat {
        // Resolve enum name + variant name.
        let enum_sym = match self.node_value(pat_idx) {
          Some(NodeValue::Symbol(s)) => s,
          _ => {
            arm_idx = body_end;
            continue;
          }
        };
        let var_sym = match self.node_value(pat_idx + 2) {
          Some(NodeValue::Symbol(s)) => s,
          _ => {
            arm_idx = body_end;
            continue;
          }
        };

        // Look up the enum definition and variant.
        // Trigger lazy import if this is the first
        // reference to an imported enum (e.g. Result).
        // Fast path: direct hit by name. Falls back to
        // the prefix scan only for the rare mono case
        // (`Result` matches `Result__StrInt`). Imported
        // enums are eagerly interned in `with_imports`,
        // so both branches see them directly.
        let entry = self.find_enum(enum_sym).or_else(|| {
          let enum_name_str = self.interner.get(enum_sym).to_owned();
          let prefix = format!("{enum_name_str}__");

          self.enum_defs.iter().copied().find(|e| {
            let n = self.interner.get(e.0);

            n == enum_name_str || n.starts_with(&prefix)
          })
        });

        let (_, ety_id, _) = match entry {
          Some(e) => e,
          None => {
            arm_idx = body_end;
            continue;
          }
        };

        let enum_ty = match self.ty_checker.ty_table.enum_ty(ety_id) {
          Some(et) => *et,
          None => {
            arm_idx = body_end;
            continue;
          }
        };

        let var_str = self.interner.get(var_sym).to_owned();
        let variants = self.ty_checker.ty_table.enum_variants(&enum_ty);
        let variant = match variants
          .iter()
          .find(|v| self.interner.get(v.name) == var_str)
        {
          Some(v) => *v,
          None => {
            arm_idx = body_end;
            continue;
          }
        };

        // Fresh Load of the scrutinee pointer.
        let scrut_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let scrut_reload = if let Some(sym) = scrutinee_sym {
          self.sir.emit(Insn::Load {
            dst: scrut_dst,
            src: LoadSource::Local(sym),
            ty_id: scrutinee_ty,
          })
        } else {
          scrut_dst
        };

        // Read discriminant from [scrutinee, 0].
        let int_ty = self.ty_checker.int_type();
        let disc_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let disc_sir = self.sir.emit(Insn::TupleIndex {
          dst: disc_dst,
          tuple: scrut_reload,
          index: 0,
          ty_id: int_ty,
        });

        // Compare against expected discriminant.
        let exp_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let exp_sir = self.sir.emit(Insn::ConstInt {
          dst: exp_dst,
          value: variant.discriminant as u64,
          ty_id: int_ty,
        });

        let cmp_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        let cmp_sir = self.sir.emit(Insn::BinOp {
          dst: cmp_dst,
          op: zo_sir::BinOp::Eq,
          lhs: disc_sir,
          rhs: exp_sir,
          ty_id: int_ty,
        });

        self.sir.emit(Insn::BranchIfNot {
          cond: cmp_sir,
          target: next_arm_label,
        });

        // Tuple variant bindings: extract payload fields and
        // introduce them as locals so the arm body can use
        // them (e.g. `Loot::Gold(n) => showln(n)`).
        if variant.field_count > 0
          && pat_idx + 3 < arrow_idx
          && self.tree.nodes[pat_idx + 3].token == Token::LParen
        {
          // Use return_type_args from the ext function
          // if available (e.g. Result<str, int> → [str, int]),
          // otherwise fall back to the enum's generic field
          // types.
          // Look up return_type_args by variable symbol first,
          // then fall back to the enum's type name. User functions
          // store rta under the type name (e.g. "Result").
          let rta_key = scrutinee_sym
            .and_then(|s| self.var_return_type_args.get(&s.as_u32()))
            .or_else(|| self.var_return_type_args.get(&enum_ty.name.as_u32()));

          let field_tys = if let Some(rta) = rta_key {
            // Compute type arg offset for this variant:
            // sum of all preceding variants' field counts.
            let all_variants =
              self.ty_checker.ty_table.enum_variants(&enum_ty).to_vec();
            let var_offset: usize = all_variants
              .iter()
              .take_while(|v| v.discriminant != variant.discriminant)
              .map(|v| v.field_count as usize)
              .sum();

            (0..variant.field_count as usize)
              .map(|i| {
                let ty = rta.get(var_offset + i);

                match ty {
                  Some(Ty::Str) => self.ty_checker.str_type(),
                  Some(Ty::Bool) => self.ty_checker.bool_type(),
                  Some(Ty::Int { .. }) => self.ty_checker.int_type(),
                  Some(ty) => self.ty_checker.intern_ty(*ty),
                  None => self.ty_checker.int_type(),
                }
              })
              .collect::<Vec<_>>()
          } else {
            // Resolve through substitutions — generic enums
            // have inference variables that may have been
            // unified with concrete types during the call.
            let raw_fields =
              self.ty_checker.ty_table.variant_fields(&variant).to_vec();

            raw_fields
              .iter()
              .map(|ty_id| {
                let resolved = self.ty_checker.resolve_id(*ty_id);

                let ty = self.ty_checker.resolve_ty(resolved);

                match ty {
                  Ty::Str => self.ty_checker.str_type(),
                  Ty::Bool => self.ty_checker.bool_type(),
                  Ty::Char => self.ty_checker.char_type(),
                  Ty::Bytes => self.ty_checker.bytes_type(),
                  Ty::Int { .. } => self.ty_checker.int_type(),
                  Ty::Float(_) => self.ty_checker.intern_ty(ty),
                  _ => resolved,
                }
              })
              .collect::<Vec<_>>()
          };
          let mut bind_idx = pat_idx + 4;
          let mut field_i: u32 = 0;

          while bind_idx < arrow_idx && field_i < variant.field_count {
            let tok = self.tree.nodes[bind_idx].token;

            if tok == Token::RParen {
              break;
            }
            if tok == Token::Comma {
              bind_idx += 1;
              continue;
            }

            // Reject reserved keywords as binding names. The
            // tokenizer maps them to dedicated tokens — a type
            // keyword (`str`/`int`/`bytes`/…) or a word like
            // `state`/`match` — so they can't be a variable
            // reference in the arm body. Without this the
            // binding is silently dropped and the name reads
            // garbage at runtime.
            if tok.is_reserved_word() {
              let span = self.tree.spans[bind_idx];

              self.report(ErrorKind::ReservedKeyword, span);

              bind_idx += 1;
              field_i += 1;

              continue;
            }

            // Nested enum pattern: `Ident::Ident[(payload)]`
            // where `Ident::Ident` is itself a variant of the
            // outer payload's field type. Read the field as
            // a sub-scrutinee, emit a discriminant check
            // against the nested variant, and bind the
            // nested payload's idents against the nested
            // scrutinee.
            let is_nested_enum = tok == Token::Ident
              && bind_idx + 2 < arrow_idx
              && self.tree.nodes[bind_idx + 1].token == Token::ColonColon
              && self.tree.nodes[bind_idx + 2].token == Token::Ident;

            if is_nested_enum {
              let field_ty =
                field_tys.get(field_i as usize).copied().unwrap_or(int_ty);
              let nested_end = self
                .emit_nested_enum_pattern(
                  scrut_reload,
                  NestedEnumPatCtx {
                    field_index: field_i + 1,
                    field_ty,
                    pat_start: bind_idx,
                    pat_end: arrow_idx,
                    next_arm_label,
                    arm_bindings: &mut arm_bindings,
                    int_ty,
                  },
                )
                .unwrap_or(bind_idx + 3);

              bind_idx = nested_end;
              field_i += 1;

              continue;
            }

            let bind_sym = if tok == Token::Ident {
              match self.node_value(bind_idx) {
                Some(NodeValue::Symbol(s)) => Some(s),
                _ => None,
              }
            } else {
              None
            };

            if let Some(bind_sym) = bind_sym {
              let field_ty =
                field_tys.get(field_i as usize).copied().unwrap_or(int_ty);

              // TupleIndex to read the field (index = field_i + 1
              // because slot 0 is the discriminant).
              let field_dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let field_sir = self.sir.emit(Insn::TupleIndex {
                dst: field_dst,
                tuple: scrut_reload,
                index: field_i + 1,
                ty_id: field_ty,
              });

              // Introduce as a local + emit VarDef + Store so
              // the codegen's Load handler can find it in
              // mutable_slots.
              self.sir.emit(Insn::VarDef {
                name: bind_sym,
                ty_id: field_ty,
                init: Some(field_sir),
                mutability: Mutability::No,
                pubness: Pubness::No,
              });

              self.sir.emit(Insn::Store {
                name: bind_sym,
                value: field_sir,
                ty_id: field_ty,
              });

              let rid = self.values.store_runtime(0);

              self.push_local(Local {
                name: bind_sym,
                ty_id: field_ty,
                value_id: rid,
                pubness: Pubness::No,
                mutability: Mutability::No,
                sir_value: Some(field_sir),
                local_kind: LocalKind::Variable,
                auto_drop: AutoDrop::No,
                owning_pack: None,
                span: Span::ZERO,
              });

              arm_bindings += 1;
              field_i += 1;
            }

            bind_idx += 1;
          }
        }
      } else if is_tuple_pat {
        // Tuple pattern `(p0, p1, ..)`. Emit per-field
        // compare + branch: any field mismatch skips to the
        // next arm. `_` fields don't contribute a compare
        // (they match anything). Non-literal / non-wildcard
        // fields are not yet supported — treat them as
        // wildcards so at worst the arm over-matches instead
        // of misbehaving.
        //
        // Find the matching RParen at depth 0 inside the
        // pattern so we can walk the top-level fields.
        let mut tp_depth = 1_i32;
        let mut tp_end = arrow_idx;

        for (j, node) in self.tree.nodes_in((pat_idx + 1)..arrow_idx) {
          match node.token {
            Token::LParen | Token::LBracket => tp_depth += 1,
            Token::RParen | Token::RBracket => {
              tp_depth -= 1;

              if tp_depth == 0 {
                tp_end = j;

                break;
              }
            }
            _ => {}
          }
        }

        // Collect field node indices at depth 0 between
        // pat_idx + 1 and tp_end. Each field is a single
        // token (literal or `_`) — patterns like `(1 + 2, 3)`
        // are not supported and will land on the fallback
        // wildcard below.
        let mut field_idxs: Vec<usize> = Vec::new();
        let mut f_depth = 0_i32;

        for (j, node) in self.tree.nodes_in((pat_idx + 1)..tp_end) {
          let tok = node.token;

          match tok {
            Token::LParen | Token::LBracket => {
              f_depth += 1;

              continue;
            }
            Token::RParen | Token::RBracket => {
              f_depth -= 1;

              continue;
            }
            Token::Comma if f_depth == 0 => continue,
            _ => {}
          }

          if f_depth == 0 {
            field_idxs.push(j);
          }
        }

        let int_ty = self.ty_checker.int_type();

        // Resolve the per-field scrutinee type from the
        // tuple's element list. Fall back to `int` if we
        // can't resolve (keeps old behaviour for untyped
        // paths).
        let elem_tys: Vec<TyId> = {
          let ty = self.ty_checker.resolve_ty(scrutinee_ty);

          if let zo_ty::Ty::Tuple(tt_id) = ty
            && let Some(tt) = self.ty_checker.ty_table.tuple(tt_id)
          {
            self.ty_checker.ty_table.tuple_elems(tt).to_vec()
          } else {
            Vec::new()
          }
        };

        for (slot, &f_idx) in field_idxs.iter().enumerate() {
          let f_tok = self.tree.nodes[f_idx].token;

          // Wildcard `_` or a plain Ident binding: no
          // comparison. Ident bindings other than `_` are
          // not yet wired through — treat them as wildcards
          // so arms don't misbehave. This mirrors how the
          // scalar pattern path handles `_`.
          let is_field_wildcard = f_tok == Token::Ident
            && matches!(
              self.node_value(f_idx),
              Some(NodeValue::Symbol(s)) if s == Symbol::UNDERSCORE
            );

          let is_field_ident = f_tok == Token::Ident && !is_field_wildcard;

          if is_field_wildcard || is_field_ident {
            continue;
          }

          // Only literal field kinds produce a compare.
          if !matches!(
            f_tok,
            Token::Int
              | Token::Char
              | Token::Bytes
              | Token::Float
              | Token::True
              | Token::False
              | Token::String
          ) {
            continue;
          }

          let field_ty = elem_tys.get(slot).copied().unwrap_or(int_ty);

          // Reload the scrutinee pointer fresh per field so
          // the register allocator sees a clean liveness.
          let scrut_dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let scrut_reload = if let Some(sym) = scrutinee_sym {
            self.sir.emit(Insn::Load {
              dst: scrut_dst,
              src: LoadSource::Local(sym),
              ty_id: scrutinee_ty,
            })
          } else {
            scrut_dst
          };

          // Read the tuple field at `slot` — plain tuples
          // have no discriminant so slot maps 1:1.
          let field_dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let field_sir = self.sir.emit(Insn::TupleIndex {
            dst: field_dst,
            tuple: scrut_reload,
            index: slot as u32,
            ty_id: field_ty,
          });

          // Build the pattern constant.
          let pat_dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let pat_sir = match f_tok {
            Token::Int => {
              let value = match self.node_value(f_idx) {
                Some(NodeValue::Literal(lit)) => {
                  self.literals.int_literals[lit as usize]
                }
                _ => 0,
              };

              self.sir.emit(Insn::ConstInt {
                dst: pat_dst,
                value,
                ty_id: field_ty,
              })
            }
            Token::Char => {
              let value = match self.node_value(f_idx) {
                Some(NodeValue::Literal(lit)) => {
                  self.literals.char_literals[lit as usize] as u64
                }
                _ => 0,
              };

              self.sir.emit(Insn::ConstInt {
                dst: pat_dst,
                value,
                ty_id: self.ty_checker.char_type(),
              })
            }
            Token::Bytes => {
              let symbol = match self.node_value(f_idx) {
                Some(NodeValue::Literal(lit)) => {
                  self.literals.string_literals[lit as usize]
                }
                _ => Symbol(0),
              };

              self.sir.emit(Insn::ConstString {
                dst: pat_dst,
                symbol,
                ty_id: self.ty_checker.bytes_type(),
              })
            }
            Token::Float => {
              let value = match self.node_value(f_idx) {
                Some(NodeValue::Literal(lit)) => {
                  self.literals.float_literals[lit as usize]
                }
                _ => 0.0,
              };
              let value = self.float_literal_value(value, field_ty);

              self.sir.emit(Insn::ConstFloat {
                dst: pat_dst,
                value,
                ty_id: field_ty,
              })
            }
            Token::True => self.sir.emit(Insn::ConstBool {
              dst: pat_dst,
              value: true,
              ty_id: self.ty_checker.bool_type(),
            }),
            Token::False => self.sir.emit(Insn::ConstBool {
              dst: pat_dst,
              value: false,
              ty_id: self.ty_checker.bool_type(),
            }),
            Token::String => {
              let symbol = match self.node_value(f_idx) {
                Some(NodeValue::Literal(lit)) => {
                  self.literals.identifiers[lit as usize]
                }
                Some(NodeValue::Symbol(sym)) => sym,
                _ => self.interner.intern(""),
              };

              self.sir.emit(Insn::ConstString {
                dst: pat_dst,
                symbol,
                ty_id: self.ty_checker.str_type(),
              })
            }
            _ => pat_dst,
          };

          // Compare and branch to next_arm on mismatch.
          let cmp_dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let cmp_sir = self.sir.emit(Insn::BinOp {
            dst: cmp_dst,
            op: zo_sir::BinOp::Eq,
            lhs: field_sir,
            rhs: pat_sir,
            ty_id: field_ty,
          });

          self.sir.emit(Insn::BranchIfNot {
            cond: cmp_sir,
            target: next_arm_label,
          });
        }
      } else if is_struct_pat {
        self.emit_struct_pattern_arm(StructPatArmCtx {
          scrutinee_sym,
          scrutinee_ty,
          pat_idx,
          arrow_idx,
          next_arm_label,
          arm_bindings: &mut arm_bindings,
        });
      } else if !is_wildcard
        && !is_enum_pat
        && !is_struct_pat
        && pat_tok == Token::Ident
      {
        // Ident-pattern `num => body` / `num if guard => body`.
        // Binds the scrutinee's value to `num` inside the arm's
        // scope, then (optionally) evaluates a guard expression
        // and skips the arm when false. Without this path, bare
        // idents fell through with no compare AND no binding —
        // the arm matched unconditionally but `num` was
        // undefined in the body / guard, which for guards meant
        // the `if` evaluated garbage → SIGILL at runtime.
        //
        // Guard detection: the parser emits `If` as the node
        // AFTER the pattern ident when the arm has `if expr`.
        // Its children carry the guard's postorder expression
        // tokens up to FatArrow.
        let has_guard = pat_idx + 1 < arrow_idx
          && self.tree.nodes[pat_idx + 1].token == Token::If;

        // Bind `num` to the scrutinee value. Load scrutinee, then
        // Store it under the pattern's ident name. Register as
        // a local so arm body references (and the guard, if any)
        // resolve to this value. Popped via `arm_bindings` at
        // arm end, so it doesn't leak to subsequent arms.
        if let Some(NodeValue::Symbol(bind_sym)) = self.node_value(pat_idx) {
          let scrut_dst = ValueId(self.sir.next_value_id);

          self.sir.next_value_id += 1;

          let scrut_reload = if let Some(sym) = scrutinee_sym {
            self.sir.emit(Insn::Load {
              dst: scrut_dst,
              src: LoadSource::Local(sym),
              ty_id: scrutinee_ty,
            })
          } else {
            scrut_dst
          };

          self.sir.emit(Insn::Store {
            name: bind_sym,
            value: scrut_reload,
            ty_id: scrutinee_ty,
          });

          let rid = self.values.store_runtime(0);

          self.push_local(Local {
            name: bind_sym,
            ty_id: scrutinee_ty,
            value_id: rid,
            pubness: Pubness::No,
            mutability: Mutability::No,
            sir_value: Some(scrut_reload),
            local_kind: LocalKind::Variable,
            auto_drop: AutoDrop::No,
            owning_pack: None,
            span: Span::ZERO,
          });

          arm_bindings += 1;
        }

        // Guard expression: sub-walk the tokens of the `If`
        // node's children range (everything between the `If`
        // token and the `FatArrow`). The existing binop /
        // ident machinery evaluates them; the top-of-stack
        // after the walk is the guard's boolean SIR value.
        // `BranchIfNot` to `next_arm_label` skips the body
        // when the guard is false.
        if has_guard {
          let if_idx = pat_idx + 1;
          let guard_start = if_idx + 1;
          let guard_end = arrow_idx;

          let saved_skip = self.skip_until;

          self.skip_until = 0;

          let stack_before = self.sir_values.len();

          for i in guard_start..guard_end {
            if i < self.skip_until {
              continue;
            }

            let node = self.tree.nodes[i];

            self.execute_node(&node, i);
          }

          self.apply_deferred_binop();

          self.skip_until = saved_skip;

          if self.sir_values.len() > stack_before {
            let guard_sir = self.sir_values.pop().unwrap();

            self.value_stack.pop();
            self.ty_stack.pop();

            // Drain extras — the guard must leave exactly one
            // value; anything more means the sub-walk pushed
            // stray state we shouldn't carry into the body.
            while self.sir_values.len() > stack_before {
              self.sir_values.pop();
              self.value_stack.pop();
              self.ty_stack.pop();
            }

            self.sir.emit(Insn::BranchIfNot {
              cond: guard_sir,
              target: next_arm_label,
            });
          }
        }
      }

      // Execute arm body nodes.
      let saved_skip = self.skip_until;

      self.skip_until = 0;

      let body_stack_before = self.sir_values.len();

      for i in (arrow_idx + 1)..body_end {
        if i < self.skip_until {
          continue;
        }

        let node = self.tree.nodes[i];

        self.execute_node(&node, i);
      }

      self.skip_until = saved_skip;

      // Match arms use commas, not semicolons. Manually
      // finalize pending operations that Semicolon handles.
      // Flush deferred binops first — without this, an arm
      // like `tape[0] = tape[0] + 1` defers the `+` (only 1
      // operand when it fires) and finalize_pending_array_assign
      // pops the raw constant instead of the BinOp result.
      self.apply_deferred_binop();

      if self.pending_assign.is_some() {
        self.finalize_pending_assign();
      }

      if self.pending_array_assign.is_some() {
        self.finalize_pending_array_assign();
      }

      if self.pending_field_assign.is_some() {
        self.finalize_pending_field_assign();
      }

      self.finalize_pending_decl();

      // An arm body is comma-terminated, so the Semicolon /
      // RBrace handlers that normally flush an explicit
      // `return` never fire for `Pat => return expr,`. Flush
      // it here: otherwise the `Insn::Return` is dropped and
      // `pending_return` leaks past the match, discarding the
      // function's tail return (a `-> Option` body ending in
      // `Option::Some(..)` after the match then returns void).
      let arm_returned = self
        .current_function
        .as_ref()
        .is_some_and(|ctx| ctx.pending_return);

      if arm_returned {
        self.check_pending_return();
      }

      // If the arm body produced a non-unit value, store it
      // to the match result slot. Once ANY arm produces unit,
      // the match is a statement and we stop capturing.
      let unit_ty = self.ty_checker.unit_type();
      let body_produced_value = self.sir_values.len() > body_stack_before;
      let body_ty = self.ty_stack.last().copied().unwrap_or(unit_ty);

      if is_expr_match
        && body_produced_value
        && body_ty != unit_ty
        && match_result_ty != Some(unit_ty)
      {
        let body_sir = self.sir_values.last().copied().unwrap();
        // Suffix with this match's `end_label` so nested
        // expr-position matches don't share a result slot.
        let result_sym = self
          .interner
          .intern(&format!("__match_result_{}__", end_label));

        self.sir.emit(Insn::Store {
          name: result_sym,
          value: body_sir,
          ty_id: body_ty,
        });

        match_result_ty = Some(body_ty);
        match_result_sym = Some(result_sym);
      } else if !arm_returned && (body_ty == unit_ty || !body_produced_value) {
        // Statement arm — abandon expression capture. A
        // diverging arm (`=> return ..`) is neutral: it yields
        // no match value, so it must not downgrade an
        // expression match to a statement.
        match_result_ty = Some(unit_ty);
      }

      // Clean up arm body values from stacks.
      while self.sir_values.len() > body_stack_before {
        self.sir_values.pop();
        self.value_stack.pop();
        self.ty_stack.pop();
      }

      // Pop arm-local bindings (tuple variant payload fields)
      // so they don't leak into subsequent arms.
      for _ in 0..arm_bindings {
        self.locals.pop();
      }

      // Jump to the shared end label, then emit the
      // next-arm label for the failing branch above.
      self.sir.emit(Insn::Jump { target: end_label });
      self.sir.emit(Insn::Label { id: next_arm_label });

      // Advance past the arm's body and optional trailing
      // comma; the outer `while` handles the comma skip.
      arm_idx = body_end;
    }

    // -- Dead arms -------------------------------------------
    // Emit warnings collected during the arm-walk. Done after
    // the loop so SIR emission inside the loop doesn't fight
    // the borrow checker over `report_error`.
    for span in dead_arm_pending_warnings {
      self.report(ErrorKind::UnreachableCode, span);
    }

    // -- Exhaustiveness --------------------------------------
    // Finite scrutinee types (bool, enum) require every
    // constructor OR a wildcard arm. Infinite types
    // (int, float, str, char, bytes) require a wildcard —
    // their value space can't be enumerated by literal arms.
    if !seen_wildcard {
      match self.ty_checker.kind_of(scrutinee_ty) {
        Ty::Bool if !(seen_true && seen_false) => {
          self
            .report(ErrorKind::NonExhaustiveMatch, self.tree.spans[lbrace_idx]);
        }
        Ty::Enum(eid) => {
          if let Some(et) = self.ty_checker.ty_table.enum_ty(eid) {
            let et = *et;
            let variants = self.ty_checker.ty_table.enum_variants(&et).to_vec();
            let missing =
              variants.iter().any(|v| !seen_variants.contains(&v.name));

            if missing {
              self.report(
                ErrorKind::NonExhaustiveMatch,
                self.tree.spans[lbrace_idx],
              );
            }
          }
        }
        Ty::Int { .. } | Ty::Float(_) | Ty::Str | Ty::Char | Ty::Bytes => {
          self
            .report(ErrorKind::NonExhaustiveMatch, self.tree.spans[lbrace_idx]);
        }
        _ => {}
      }
    }

    // -- 5. End label ----------------------------------------
    self.sir.emit(Insn::Label { id: end_label });

    // Close the match's own scope (see the `push_scope` at
    // the top of step 4 for the why). Restoring before the
    // result-Load below is intentional: the outer
    // `pending_decl` flows back into scope here so the
    // following `;` finalize binds against the match's
    // result value.
    self.pop_scope();

    // If the match was used as an expression, load the result
    // from the shared slot and push it to the stacks.
    let unit_ty = self.ty_checker.unit_type();

    if let (Some(ty), Some(sym)) = (match_result_ty, match_result_sym)
      && ty != unit_ty
    {
      let dst = ValueId(self.sir.next_value_id);

      self.sir.next_value_id += 1;

      let sv = self.sir.emit(Insn::Load {
        dst,
        src: LoadSource::Local(sym),
        ty_id: ty,
      });

      let rid = self.values.store_runtime(0);

      self.value_stack.push(rid);
      self.ty_stack.push(ty);
      self.sir_values.push(sv);
    }
  }

  /// Sets up a while loop context.
  ///
  /// Two body shapes:
  ///   - block: `while cond { ... }` — main walk drives
  ///     the cond + LBrace emits `BranchIfNot`; RBrace
  ///     closes via `BranchKind::While`. Just push the
  ///     ctx and return.
  ///   - line:  `while cond => expr;` — main walk has no
  ///     hook for `=>`, so we inline-finalize here:
  ///     sub-walk cond, emit `BranchIfNot`, sub-walk body,
  ///     emit `Jump loop_label; Label end_label`, pop ctx.
  fn execute_while(&mut self, start_idx: usize, end_idx: usize) {
    let body_marker = self.scan_while_body_marker(start_idx, end_idx);

    let loop_label = self.sir.next_label();
    let end_label = self.sir.next_label();

    self.sir.emit(Insn::Label { id: loop_label });

    self.branch_stack.push(BranchCtx {
      kind: BranchKind::While,
      span: self.tree.spans[start_idx],
      end_label,
      else_label: None,
      loop_label: Some(loop_label),
      branch_emitted: false,
      for_counter: None,
      scope_depth: self.scope_stack.len(),
      // Loops are always statement-position today — no
      // `loop { break value }` expression form yet.
      value_sink: None,
      value_sink_ty: None,
      value_sink_value: None,
      stack_depth_at_entry: self.sir_values.len() as u32,
    });

    // Block form: hand off to the main walk; the LBrace
    // handler will emit the `BranchIfNot` and the matching
    // RBrace will close the loop. Same path the executor
    // has used since the while construct shipped.
    let Some((fat_arrow_idx, semicolon_idx)) = body_marker else {
      return;
    };

    // Line form: drive cond + body inline.
    let saved_skip = self.skip_until;
    self.skip_until = 0;

    let stack_before = self.sir_values.len();

    // Walk cond from after `while` (start_idx + 1) up to
    // (but not including) the FatArrow.
    for i in (start_idx + 1)..fat_arrow_idx {
      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);
    }

    self.apply_deferred_binop();

    // Pop cond from value stack and emit the branch.
    if let Some(cond_sir) = self.sir_values.pop() {
      self.value_stack.pop();
      self.ty_stack.pop();
      self.sir.emit(Insn::BranchIfNot {
        cond: cond_sir,
        target: end_label,
      });

      if let Some(ctx) = self.branch_stack.last_mut() {
        ctx.branch_emitted = true;
      }
    }

    // Body scope (matches the LBrace's `push_scope` for
    // the block form).
    self.push_scope();

    // Walk body from after `=>` to the terminating
    // `Semicolon` (inclusive — its handler triggers the
    // pending-assign / pending-compound finalize hooks).
    for i in (fat_arrow_idx + 1)..=semicolon_idx {
      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);

      if self.tuple_ctx.is_empty() && self.pending_call_rparen.is_none() {
        self.apply_deferred_binop();
      }
    }

    self.skip_until = saved_skip;

    // Discard any leftover stack entries from the body
    // expression — its result isn't used.
    while self.sir_values.len() > stack_before {
      self.sir_values.pop();
      self.value_stack.pop();
      self.ty_stack.pop();
    }

    // Loop close: `Jump loop_label; Label end_label`.
    self.sir.emit(Insn::Jump { target: loop_label });
    self.sir.emit(Insn::Label { id: end_label });

    self.branch_stack.pop();
    self.pop_scope_no_drops();

    // Skip past the body's terminating `;`.
    self.skip_until = semicolon_idx + 1;
  }

  /// Find the body marker for `while cond <body_marker>...`.
  /// Returns `Some((fat_arrow_idx, semicolon_idx))` for the
  /// line form; `None` for the block form (where the body
  /// starts at an LBrace and gets driven by the main walk).
  fn scan_while_body_marker(
    &self,
    start_idx: usize,
    end_idx: usize,
  ) -> Option<(usize, usize)> {
    let mut paren_depth: i32 = 0;
    let mut fat_arrow_idx: Option<usize> = None;

    for (j, node) in self.tree.nodes_in((start_idx + 1)..end_idx) {
      match node.token {
        Token::LParen | Token::LBracket => paren_depth += 1,
        Token::RParen | Token::RBracket => paren_depth -= 1,
        _ => {}
      }

      if paren_depth != 0 {
        continue;
      }

      match node.token {
        Token::LBrace => return None,
        Token::FatArrow => {
          fat_arrow_idx = Some(j);

          break;
        }
        _ => {}
      }
    }

    let fat_arrow_idx = fat_arrow_idx?;

    let semicolon_idx = ((fat_arrow_idx + 1)..end_idx)
      .find(|&j| self.tree.nodes[j].token == Token::Semicolon)
      .unwrap_or(end_idx);

    Some((fat_arrow_idx, semicolon_idx))
  }

  /// `loop { ... }` — unconditional repeat until `break`.
  /// Desugars to `while true`: same SIR shape minus the
  /// condition load and `BranchIfNot`. Reuses
  /// `BranchKind::While` so the `RBrace` close path
  /// (`Jump loop_label; Label end_label`) and the
  /// `Token::Break` / `Token::Continue` filters work as-is.
  /// `branch_emitted = true` from the start so the LBrace
  /// handler knows there's nothing to emit and never
  /// touches the value stack expecting a condition.
  fn execute_loop(&mut self, start_idx: usize, _end_idx: usize) {
    let loop_label = self.sir.next_label();
    let end_label = self.sir.next_label();

    self.sir.emit(Insn::Label { id: loop_label });

    self.branch_stack.push(BranchCtx {
      kind: BranchKind::While,
      span: self.tree.spans[start_idx],
      end_label,
      else_label: None,
      loop_label: Some(loop_label),
      branch_emitted: true,
      for_counter: None,
      scope_depth: self.scope_stack.len(),
      value_sink: None,
      value_sink_ty: None,
      value_sink_value: None,
      stack_depth_at_entry: self.sir_values.len() as u32,
    });
  }

  /// The integer type of a range loop's counter. A literal bound
  /// takes the type of the other bound, and the two must then
  /// agree. A mismatch is reported at `span`.
  fn range_counter_ty(
    &mut self,
    start: RangeBound,
    end: RangeBound,
    span: Span,
  ) -> TyId {
    let start_ty =
      if self.narrow_int_literal(start.value, start.ty_id, end.ty_id) {
        end.ty_id
      } else {
        start.ty_id
      };

    let end_ty = if self.narrow_int_literal(end.value, end.ty_id, start_ty) {
      start_ty
    } else {
      end.ty_id
    };

    let int_ty = self.ty_checker.int_type();

    // `None` is a mismatch `unify` has reported.
    let Some(ty_id) = self.ty_checker.unify(start_ty, end_ty, span) else {
      return int_ty;
    };

    match self.ty_checker.kind_of(ty_id) {
      Ty::Int { .. } => ty_id,
      // An earlier error already explains this bound.
      Ty::Error => int_ty,
      // A counter is stepped by one, which only an integer has.
      _ => {
        self.report(ErrorKind::TypeMismatch, span);

        int_ty
      }
    }
  }

  /// Emit the end of one pass of a `for` loop: leave at
  /// `end_label` on the last value of an inclusive range, then
  /// add one to the counter.
  fn emit_for_step(&mut self, counter: ForCounter, end_label: u32) {
    let ty_id = counter.ty_id;
    let current = self.emit_load_local(counter.name, ty_id);

    if let Some(end) = counter.inclusive_end {
      let last = self.emit_load_local(end, ty_id);
      let dst = self.next_sir_value();

      // `BranchIfNot` on "not equal" leaves when they are equal.
      let differs = self.sir.emit(Insn::BinOp {
        dst,
        op: zo_sir::BinOp::Neq,
        lhs: current,
        rhs: last,
        ty_id,
      });

      self.sir.emit(Insn::BranchIfNot {
        cond: differs,
        target: end_label,
      });
    }

    let dst = self.next_sir_value();

    let one = self.sir.emit(Insn::ConstInt {
      dst,
      value: 1,
      ty_id,
    });

    let dst = self.next_sir_value();

    let next = self.sir.emit(Insn::BinOp {
      dst,
      op: zo_sir::BinOp::Add,
      lhs: current,
      rhs: one,
      ty_id,
    });

    self.sir.emit(Insn::Store {
      name: counter.name,
      value: next,
      ty_id,
    });
  }

  /// Reserve the id of the next SIR value.
  fn next_sir_value(&mut self) -> ValueId {
    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    dst
  }

  /// Emit a load of the local `name`.
  fn emit_load_local(&mut self, name: Symbol, ty_id: TyId) -> ValueId {
    let dst = self.next_sir_value();

    self.sir.emit(Insn::Load {
      dst,
      src: LoadSource::Local(name),
      ty_id,
    })
  }

  /// Desugars `for i := start..end { body }` (or `..=`) into
  /// while-loop SIR:
  ///   mut i = start;
  ///   val __for_end__ = end;   -- evaluated once
  ///   while i {<|<=} __for_end__ { body; i = i + 1; }
  ///
  /// `i` has the type of the bounds. An inclusive range leaves
  /// when `i == __for_end__` before the step, because the type
  /// may have no value past its last one.
  ///
  /// `start` and `end` are arbitrary expressions (literals,
  /// idents, calls, ...). We sub-walk each expression through
  /// `execute_node` to emit its SIR and collect the top of the
  /// stack as the range bound. `DotDotEq` selects `Lte`,
  /// `DotDot` selects `Lt`.
  fn execute_for(&mut self, start_idx: usize, end_idx: usize) {
    // Tree: For → [Ident(i), ColonEq, <start expr>,
    //              DotDot|DotDotEq, <end expr>, LBrace, ...]
    //
    // Step 1: locate the structural anchors at header depth 0.
    // We track paren/bracket depth so a range op inside e.g.
    // `f(1..=2)` (hypothetical) never gets mistaken for the
    // for-range op.
    let mut var_name: Option<Symbol> = None;
    let mut colon_eq_idx: Option<usize> = None;
    let mut range_idx: Option<usize> = None;
    let mut range_inclusive = false;
    let mut body_start_idx: Option<usize> = None;
    let mut body_is_fat_arrow = false;
    let mut paren_depth: i32 = 0;

    for j in (start_idx + 1)..end_idx {
      let tok = self.tree.nodes[j].token;

      match tok {
        Token::LParen | Token::LBracket => paren_depth += 1,
        Token::RParen | Token::RBracket => paren_depth -= 1,
        _ => {}
      }

      if paren_depth != 0 {
        continue;
      }

      match tok {
        Token::Ident if var_name.is_none() => {
          if let Some(NodeValue::Symbol(sym)) = self.node_value(j) {
            var_name = Some(sym);
          }
        }
        Token::ColonEq if colon_eq_idx.is_none() => {
          colon_eq_idx = Some(j);
        }
        Token::DotDot | Token::DotDotEq if range_idx.is_none() => {
          range_idx = Some(j);
          range_inclusive = tok == Token::DotDotEq;
        }
        Token::LBrace | Token::FatArrow => {
          body_start_idx = Some(j);
          body_is_fat_arrow = tok == Token::FatArrow;
          break;
        }
        _ => {}
      }
    }

    let var_name = match var_name {
      Some(n) => n,
      None => return,
    };

    let colon_eq_idx = match colon_eq_idx {
      Some(i) => i,
      None => return,
    };

    let body_start_idx = match body_start_idx {
      Some(i) => i,
      None => return,
    };

    // Two header shapes:
    //   range:  `for i := a..b`        (range_idx is Some)
    //   array:  `for x := <expr>`      (range_idx is None, rhs is `[]T` / `[N]T`)
    //
    // Array form is delegated to a sibling routine — same
    // header parse, different lowering (ArrayLen + ArrayIndex
    // per iter instead of integer cmp). Both forms support
    // the line (`=>`) and block (`{ ... }`) bodies; the
    // sibling routine forks on `body_is_fat_arrow` the same
    // way the range path below does.
    let range_idx = match range_idx {
      Some(i) => i,
      None => {
        self.execute_for_array(
          end_idx,
          var_name,
          colon_eq_idx,
          body_start_idx,
          body_is_fat_arrow,
        );

        return;
      }
    };

    // For the sub-walk range below we need the last header
    // index (exclusive upper bound). Whether the body marker
    // is `LBrace` or `FatArrow`, header sub-walk goes up to
    // but not including it.
    let lbrace_idx = body_start_idx;

    let int_ty = self.ty_checker.int_type();

    // Step 2: evaluate both range operands. The tree is
    // POSTORDER — `1..3` lowers as `Int(1), Int(3), DotDot`,
    // i.e. operator AFTER operands. Sub-walk every node in
    // `(ColonEq, LBrace)` EXCEPT the range op itself (which
    // has no executor handler and would be a no-op anyway,
    // but skipping it is explicit and cheap). After the walk
    // stacks carry [start, end] with `end` on top.
    //
    // This runs BEFORE the loop var is introduced so
    // expressions like `for i := 1..i` see the OUTER `i`.
    let saved_skip = self.skip_until;

    self.skip_until = 0;

    let stack_before = self.sir_values.len();

    for i in (colon_eq_idx + 1)..lbrace_idx {
      if i == range_idx {
        continue;
      }

      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);
    }

    self.apply_deferred_binop();

    self.skip_until = saved_skip;

    // Pop in postorder: end first (top of stack), then start.
    let zero_const = |ex: &mut Self| -> ValueId {
      let dst = ValueId(ex.sir.next_value_id);

      ex.sir.next_value_id += 1;

      ex.sir.emit(Insn::ConstInt {
        dst,
        value: 0,
        ty_id: int_ty,
      })
    };

    let (end_sir, end_ty) = if self.sir_values.len() > stack_before {
      let s = self.sir_values.pop().unwrap();

      self.value_stack.pop();

      (s, self.ty_stack.pop().unwrap_or(int_ty))
    } else {
      (zero_const(self), int_ty)
    };

    let (start_sir, start_ty) = if self.sir_values.len() > stack_before {
      let s = self.sir_values.pop().unwrap();

      self.value_stack.pop();

      (s, self.ty_stack.pop().unwrap_or(int_ty))
    } else {
      (zero_const(self), int_ty)
    };

    let counter_ty = self.range_counter_ty(
      RangeBound {
        value: start_sir,
        ty_id: start_ty,
      },
      RangeBound {
        value: end_sir,
        ty_id: end_ty,
      },
      self.tree.spans[range_idx],
    );

    // Drain any extras (shouldn't happen for well-formed
    // input — safety net).
    while self.sir_values.len() > stack_before {
      self.sir_values.pop();
      self.value_stack.pop();
      self.ty_stack.pop();
    }

    // Step 4: declare the iterator var and store `start`.
    let init_vid = self.values.store_runtime(0);

    self.sir.emit(Insn::VarDef {
      name: var_name,
      ty_id: counter_ty,
      init: Some(start_sir),
      mutability: Mutability::Yes,
      pubness: Pubness::No,
    });

    self.push_local(Local {
      name: var_name,
      ty_id: counter_ty,
      value_id: init_vid,
      pubness: Pubness::No,
      mutability: Mutability::Yes,
      sir_value: Some(start_sir),
      local_kind: LocalKind::Variable,
      auto_drop: AutoDrop::No,
      owning_pack: None,
      span: self.tree.spans[start_idx],
    });

    if let Some(frame) = self.scope_stack.last_mut() {
      frame.count += 1;
    }

    self.sir.emit(Insn::Store {
      name: var_name,
      value: start_sir,
      ty_id: counter_ty,
    });

    // Step 5: spill the end bound to a synthetic local so the
    // loop reloads it each iteration. This handles non-const
    // bounds (params, calls, arbitrary exprs) uniformly — no
    // special case for "const fold into the compare".
    let end_sym = {
      let name = format!("__for_end_{}__", self.sir.instructions.len());

      self.interner.intern(&name)
    };

    self.sir.emit(Insn::VarDef {
      name: end_sym,
      ty_id: counter_ty,
      init: Some(end_sir),
      mutability: Mutability::No,
      pubness: Pubness::No,
    });

    self.sir.emit(Insn::Store {
      name: end_sym,
      value: end_sir,
      ty_id: counter_ty,
    });

    // Register the synthetic end slot as a local so the
    // codegen-side Load targets its stack slot.
    let end_local_vid = self.values.store_runtime(0);

    self.push_local(Local {
      name: end_sym,
      ty_id: counter_ty,
      value_id: end_local_vid,
      pubness: Pubness::No,
      mutability: Mutability::No,
      sir_value: Some(end_sir),
      local_kind: LocalKind::Variable,
      auto_drop: AutoDrop::No,
      owning_pack: None,
      span: Span::ZERO,
    });

    if let Some(frame) = self.scope_stack.last_mut() {
      frame.count += 1;
    }

    // Step 6: loop header.
    let loop_label = self.sir.next_label();
    let end_label = self.sir.next_label();

    self.sir.emit(Insn::Label { id: loop_label });

    let cond_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let load_sir = self.sir.emit(Insn::Load {
      dst: cond_dst,
      src: LoadSource::Local(var_name),
      ty_id: counter_ty,
    });

    let end_reload_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let end_reload_sir = self.sir.emit(Insn::Load {
      dst: end_reload_dst,
      src: LoadSource::Local(end_sym),
      ty_id: counter_ty,
    });

    let cmp_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let cmp_op = if range_inclusive {
      zo_sir::BinOp::Lte
    } else {
      zo_sir::BinOp::Lt
    };

    let cmp_sir = self.sir.emit(Insn::BinOp {
      dst: cmp_dst,
      op: cmp_op,
      lhs: load_sir,
      rhs: end_reload_sir,
      ty_id: counter_ty,
    });

    self.sir.emit(Insn::BranchIfNot {
      cond: cmp_sir,
      target: end_label,
    });

    let counter = ForCounter {
      name: var_name,
      ty_id: counter_ty,
      inclusive_end: range_inclusive.then_some(end_sym),
    };

    // Push branch context — RBrace will emit increment + jump.
    self.branch_stack.push(BranchCtx {
      kind: BranchKind::For,
      span: self.tree.spans[start_idx],
      end_label,
      else_label: None,
      loop_label: Some(loop_label),
      branch_emitted: true,
      for_counter: Some(counter),
      scope_depth: self.scope_stack.len(),
      value_sink: None,
      value_sink_ty: None,
      value_sink_value: None,
      stack_depth_at_entry: self.sir_values.len() as u32,
    });

    // `LBrace` form: hand off to the main loop. The LBrace
    // handler will push a scope and the body walks through
    // normally; its closing `RBrace` fires the For-loop
    // close path (increment + jump + end_label) and pops
    // the scope.
    if !body_is_fat_arrow {
      self.skip_until = body_start_idx;

      return;
    }

    // `=>` line form: `for x := start..end => expr;`.
    // The parser generates ONE synthetic `RBrace` that
    // tries to serve as both the loop terminator AND the
    // enclosing block's terminator — we can't let the
    // main loop re-use it, so finalize everything inline
    // here. Find the Semicolon that closes the single
    // body expression, sub-walk the body, emit loop close
    // (increment + jump + end_label), pop the branch ctx
    // + scope, and skip past the Semicolon. The outer
    // RBrace then cleanly closes the enclosing function /
    // block with no loop ambiguity.
    let semicolon_idx = ((body_start_idx + 1)..end_idx)
      .find(|&j| self.tree.nodes[j].token == Token::Semicolon)
      .unwrap_or(end_idx);

    // Scope for the body (mirrors LBrace form's push).
    self.push_scope();

    // Sub-walk body statements. The range includes the
    // terminating `Semicolon` — it's what triggers the
    // `finalize_pending_assign` / `finalize_pending_compound`
    // hooks, so dropping it silently swallows assignment-
    // style bodies like `n += 1` or `count = count + 1`.
    let saved_skip = self.skip_until;

    self.skip_until = 0;

    for i in (body_start_idx + 1)..=semicolon_idx {
      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);

      if self.tuple_ctx.is_empty() && self.pending_call_rparen.is_none() {
        self.apply_deferred_binop();
      }
    }

    self.skip_until = saved_skip;

    // Discard any leftover stack values — the body
    // expression's result isn't used.
    while self.sir_values.len() > stack_before {
      self.sir_values.pop();
      self.value_stack.pop();
      self.ty_stack.pop();
    }

    self.emit_for_step(counter, end_label);

    self.sir.emit(Insn::Jump { target: loop_label });
    self.sir.emit(Insn::Label { id: end_label });

    self.branch_stack.pop();
    self.pop_scope_no_drops();

    // Skip past the `;` that terminated the body. The
    // synthetic `RBrace` that follows is the enclosing
    // block's — main loop handles it normally.
    self.skip_until = semicolon_idx + 1;
  }

  /// Lower the array iteration form `for x := <arr> { ... }`
  /// (or the `=> expr;` line variant). Header is already
  /// parsed by `execute_for`; this routine evaluates the rhs,
  /// pulls the element type out of its `Ty::Array`, and emits
  /// a synthetic-index loop that re-binds `x` from
  /// `arr[idx]` on each iteration.
  ///
  /// Lowering shape:
  /// ```text
  ///   __for_arr_<n>__ = <rhs>           // VarDef + Store
  ///   __for_idx_<n>__ = 0
  /// loop_label:
  ///   tmp_len = ArrayLen(__for_arr)
  ///   tmp_idx = Load(__for_idx)
  ///   cond    = tmp_idx < tmp_len
  ///   BranchIfNot cond -> end_label
  ///   tmp_arr = Load(__for_arr)
  ///   elem    = ArrayIndex(tmp_arr, tmp_idx)
  ///   <user_var> = elem
  ///   <body>
  ///   // close path increments __for_idx, jumps loop_label
  /// end_label:
  /// ```
  fn execute_for_array(
    &mut self,
    end_idx: usize,
    var_name: Symbol,
    colon_eq_idx: usize,
    body_start_idx: usize,
    body_is_fat_arrow: bool,
  ) {
    let int_ty = self.ty_checker.int_type();

    // Evaluate the rhs expression. After this, `sir_values`
    // has the array `ValueId` on top and `ty_stack` has its
    // `TyId`.
    let saved_skip = self.skip_until;
    self.skip_until = 0;

    let stack_before = self.sir_values.len();

    for i in (colon_eq_idx + 1)..body_start_idx {
      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);
    }

    self.apply_deferred_binop();
    self.skip_until = saved_skip;

    let arr_sir = match self.sir_values.pop() {
      Some(s) => s,
      None => return,
    };

    let arr_ty = self.ty_stack.pop().unwrap_or(int_ty);

    self.value_stack.pop();

    // Drain extras (defensive — well-formed input has
    // exactly one stack entry per evaluated expression).
    while self.sir_values.len() > stack_before {
      self.sir_values.pop();
      self.value_stack.pop();
      self.ty_stack.pop();
    }

    // Element type — peeled from `Ty::Array(arr_id).elem_ty`.
    // Falls back to `int` for ill-typed input so codegen
    // doesn't panic; the type checker will have already
    // surfaced the underlying error to the user.
    let elem_ty = match self.ty_checker.kind_of(arr_ty) {
      zo_ty::Ty::Array(arr_id) => self
        .ty_checker
        .ty_table
        .array(arr_id)
        .map(|a| a.elem_ty)
        .unwrap_or(int_ty),
      _ => int_ty,
    };

    // Synthetic locals: one for the array (so we can
    // `Load` it each iteration without re-evaluating the
    // rhs) and one for the index counter.
    let n = self.sir.instructions.len();
    let arr_sym = self.interner.intern(&format!("__for_arr_{n}__"));
    let idx_sym = self.interner.intern(&format!("__for_idx_{n}__"));

    self.sir.emit(Insn::VarDef {
      name: arr_sym,
      ty_id: arr_ty,
      init: Some(arr_sir),
      mutability: Mutability::No,
      pubness: Pubness::No,
    });

    self.sir.emit(Insn::Store {
      name: arr_sym,
      value: arr_sir,
      ty_id: arr_ty,
    });

    let arr_local_vid = self.values.store_runtime(0);

    self.push_local(Local {
      name: arr_sym,
      ty_id: arr_ty,
      value_id: arr_local_vid,
      pubness: Pubness::No,
      mutability: Mutability::No,
      sir_value: Some(arr_sir),
      local_kind: LocalKind::Variable,
      auto_drop: AutoDrop::No,
      owning_pack: None,
      span: Span::ZERO,
    });

    if let Some(frame) = self.scope_stack.last_mut() {
      frame.count += 1;
    }

    let zero_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let zero_sir = self.sir.emit(Insn::ConstInt {
      dst: zero_dst,
      value: 0,
      ty_id: int_ty,
    });

    self.sir.emit(Insn::VarDef {
      name: idx_sym,
      ty_id: int_ty,
      init: Some(zero_sir),
      mutability: Mutability::Yes,
      pubness: Pubness::No,
    });

    self.sir.emit(Insn::Store {
      name: idx_sym,
      value: zero_sir,
      ty_id: int_ty,
    });

    let idx_local_vid = self.values.store_runtime(0);

    self.push_local(Local {
      name: idx_sym,
      ty_id: int_ty,
      value_id: idx_local_vid,
      pubness: Pubness::No,
      mutability: Mutability::Yes,
      sir_value: Some(zero_sir),
      local_kind: LocalKind::Variable,
      auto_drop: AutoDrop::No,
      owning_pack: None,
      span: Span::ZERO,
    });

    if let Some(frame) = self.scope_stack.last_mut() {
      frame.count += 1;
    }

    // User's element binding. Declared with `init=None` —
    // the per-iteration `Store` inside the loop populates
    // it before the body runs. Marked `Mutability::Yes`
    // because the binding is rewritten every iteration;
    // the Ident handler's immutable-load path requires a
    // pre-computed `sir_value`, but the mutable path uses
    // `LoadSource::Local(sym)` directly which is what we
    // want — re-read the stack slot the per-iter Store
    // writes to.
    self.sir.emit(Insn::VarDef {
      name: var_name,
      ty_id: elem_ty,
      init: None,
      mutability: Mutability::Yes,
      pubness: Pubness::No,
    });

    let user_local_vid = self.values.store_runtime(0);

    self.push_local(Local {
      name: var_name,
      ty_id: elem_ty,
      value_id: user_local_vid,
      pubness: Pubness::No,
      mutability: Mutability::Yes,
      sir_value: None,
      local_kind: LocalKind::Variable,
      auto_drop: AutoDrop::No,
      owning_pack: None,
      span: Span::ZERO,
    });

    if let Some(frame) = self.scope_stack.last_mut() {
      frame.count += 1;
    }

    // Loop header: cmp idx, len; branch if not less.
    let loop_label = self.sir.next_label();
    let end_label = self.sir.next_label();

    self.sir.emit(Insn::Label { id: loop_label });

    let arr_load_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let arr_load_sir = self.sir.emit(Insn::Load {
      dst: arr_load_dst,
      src: LoadSource::Local(arr_sym),
      ty_id: arr_ty,
    });

    let len_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let len_sir = self.sir.emit(Insn::ArrayLen {
      dst: len_dst,
      array: arr_load_sir,
      ty_id: int_ty,
      owner: Some(arr_sym),
    });

    let idx_load_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let idx_load_sir = self.sir.emit(Insn::Load {
      dst: idx_load_dst,
      src: LoadSource::Local(idx_sym),
      ty_id: int_ty,
    });

    let cmp_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let cmp_sir = self.sir.emit(Insn::BinOp {
      dst: cmp_dst,
      op: zo_sir::BinOp::Lt,
      lhs: idx_load_sir,
      rhs: len_sir,
      ty_id: int_ty,
    });

    self.sir.emit(Insn::BranchIfNot {
      cond: cmp_sir,
      target: end_label,
    });

    // Per-iteration element bind: arr[idx] -> user_var.
    let arr_load2_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let arr_load2_sir = self.sir.emit(Insn::Load {
      dst: arr_load2_dst,
      src: LoadSource::Local(arr_sym),
      ty_id: arr_ty,
    });

    let idx_load2_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let idx_load2_sir = self.sir.emit(Insn::Load {
      dst: idx_load2_dst,
      src: LoadSource::Local(idx_sym),
      ty_id: int_ty,
    });

    let elem_dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let elem_sir = self.sir.emit(Insn::ArrayIndex {
      dst: elem_dst,
      array: arr_load2_sir,
      index: idx_load2_sir,
      ty_id: elem_ty,
      owner: None,
    });

    self.sir.emit(Insn::Store {
      name: var_name,
      value: elem_sir,
      ty_id: elem_ty,
    });

    let counter = ForCounter {
      name: idx_sym,
      ty_id: int_ty,
      inclusive_end: None,
    };

    // Branch context: close path increments `idx_sym`.
    self.branch_stack.push(BranchCtx {
      kind: BranchKind::For,
      span: self.tree.spans[colon_eq_idx],
      end_label,
      else_label: None,
      loop_label: Some(loop_label),
      branch_emitted: true,
      for_counter: Some(counter),
      scope_depth: self.scope_stack.len(),
      value_sink: None,
      value_sink_ty: None,
      value_sink_value: None,
      stack_depth_at_entry: self.sir_values.len() as u32,
    });

    // Block form: hand off to main loop. The body's RBrace
    // closes via the `BranchKind::For` arm of the RBrace
    // handler, which steps the synthetic counter.
    if !body_is_fat_arrow {
      self.skip_until = body_start_idx;

      return;
    }

    // Line form (`=> expr;`): inline finalize. Same shape
    // as the range path's line finalize a few lines above.
    let semicolon_idx = ((body_start_idx + 1)..end_idx)
      .find(|&j| self.tree.nodes[j].token == Token::Semicolon)
      .unwrap_or(end_idx);

    self.push_scope();

    let saved_skip = self.skip_until;
    self.skip_until = 0;

    for i in (body_start_idx + 1)..=semicolon_idx {
      if i < self.skip_until {
        continue;
      }

      let node = self.tree.nodes[i];

      self.execute_node(&node, i);

      if self.tuple_ctx.is_empty() && self.pending_call_rparen.is_none() {
        self.apply_deferred_binop();
      }
    }

    self.skip_until = saved_skip;

    while self.sir_values.len() > stack_before {
      self.sir_values.pop();
      self.value_stack.pop();
      self.ty_stack.pop();
    }

    self.emit_for_step(counter, end_label);

    self.sir.emit(Insn::Jump { target: loop_label });
    self.sir.emit(Insn::Label { id: end_label });

    self.branch_stack.pop();
    self.pop_scope_no_drops();

    self.skip_until = semicolon_idx + 1;
  }

  /// Begins compound assignment (+=, -=, etc).
  /// Tree order: target, CompoundOp, rhs_expr.
  /// We save the target + op, discard the LHS from the
  /// stack (it was pushed by the Ident handler), and let
  /// the main loop process the RHS. Finalized at
  /// Semicolon.
  fn execute_compound_assignment(&mut self, op: BinOp, node_idx: usize) {
    // Look back to find the target variable.
    if node_idx < 1 {
      return;
    }

    let target_idx = node_idx - 1;

    // Field compound assign: `receiver.field +=`.
    // In postfix the tree is: receiver, field, Dot, +=.
    // So target_idx points at Dot.
    if self.tree.nodes[target_idx].token == Token::Dot && target_idx >= 2 {
      // field is at target_idx - 1, receiver at - 2.
      let field_idx = target_idx - 1;
      let recv_idx = target_idx - 2;

      // Nested receiver (`a.b.c op= …`): the field lives in
      // a sub-struct, so a one-level lookup by name can't
      // find it. Recover the read the Dot handler emitted —
      // base pointer + field index are correct at any depth.
      if self.tree.nodes[recv_idx].token == Token::Dot
        && let Some(Insn::TupleIndex {
          dst,
          tuple,
          index,
          ty_id,
        }) = self.sir.instructions.last()
      {
        let old_val = *dst;
        let base = *tuple;
        let field_ordinal = *index;
        let field_ty = *ty_id;
        let span = self.tree.spans[target_idx - 1];

        self.value_stack.pop();
        self.ty_stack.pop();
        self.sir_values.pop();

        if let Some(root) = self.field_assign_root(target_idx) {
          self.pending_compound_field =
            Some((base, field_ordinal, field_ty, old_val, op, root, span));
        }

        return;
      }

      if let Some(NodeValue::Symbol(field_name)) = self.node_value(field_idx) {
        // Pop the dot result (or whatever is on the stack).
        self.value_stack.pop();
        self.ty_stack.pop();
        self.sir_values.pop();

        let span = self.tree.spans[field_idx];

        // Record receiver so finalize can check mutability.
        let recv_sym = match self.tree.nodes[recv_idx].token {
          Token::SelfLower => Some(zo_interner::Symbol::SELF_LOWER),
          Token::Ident => self.node_value(recv_idx).and_then(|v| match v {
            NodeValue::Symbol(s) => Some(s),
            _ => None,
          }),
          _ => None,
        };

        self.pending_compound_receiver = recv_sym;
        self.pending_compound = Some((field_name, op, span));
      }
      return;
    }

    // Indexed compound assign: `a[i] op= rhs`. The index
    // handler emitted `ArrayIndex` (the read of `a[i]`); reuse
    // its result as the old value and store the `op` result
    // back to the same slot at the Semicolon.
    if self.tree.nodes[target_idx].token == Token::RBracket {
      if let Some(Insn::ArrayIndex {
        dst,
        array,
        index,
        ty_id,
        ..
      }) = self.sir.instructions.last()
      {
        let old_val = *dst;
        let array_sir = *array;
        let index_sir = *index;
        let elem_ty = *ty_id;

        if let Some(root) = self.last_index_root {
          self.value_stack.pop();
          self.ty_stack.pop();
          self.sir_values.pop();

          let span = self.tree.spans[target_idx];

          self.pending_compound_array =
            Some((array_sir, index_sir, old_val, op, root, elem_ty, span));
        }
      }

      return;
    }

    // Direct variable compound assign: `x +=`.
    if let Token::Ident = self.tree.nodes[target_idx].token
      && let Some(NodeValue::Symbol(name)) = self.node_value(target_idx)
    {
      // Discard the LHS pushed by the Ident handler.
      self.value_stack.pop();
      self.ty_stack.pop();
      self.sir_values.pop();

      let span = self.tree.spans[target_idx];
      let name = self.resolve_instance_alias(name);

      self.pending_compound_receiver = None;
      self.pending_compound = Some((name, op, span));
    }
  }

  /// Replace folded operand instructions with `Nop` in-place
  /// and remove their annotations. Indices stay stable.
  fn nop_folded_operands(&mut self, lhs_sir: ValueId, rhs_sir: ValueId) {
    for operand in [lhs_sir, rhs_sir] {
      let Some(index) = self.sir.definition(operand) else {
        continue;
      };

      if matches!(
        self.sir.instructions[index],
        Insn::ConstInt { .. }
          | Insn::ConstFloat { .. }
          | Insn::ConstBool { .. }
          | Insn::ConstString { .. }
          | Insn::BinOp { .. }
          | Insn::UnOp { .. }
          | Insn::Call { .. }
          | Insn::Load { .. }
          | Insn::ArrayLiteral { .. }
          | Insn::ArrayIndex { .. }
          | Insn::ArrayLen { .. }
          | Insn::TupleLiteral { .. }
          | Insn::TupleIndex { .. }
          | Insn::EnumConstruct { .. }
          | Insn::StructConstruct { .. }
      ) {
        self.sir.instructions[index] = Insn::Nop;
      }
    }

    // Remove annotations that pointed at the now-dead
    // operands. They are the most recent two.
    let len = self.annotations.len();

    if len >= 2 {
      self.annotations.truncate(len - 2);
    }
  }

  /// Finalize a pending compound assignment at Semicolon.
  fn finalize_pending_compound(&mut self) {
    // Indexed compound assign (`a[i] op= rhs`): combine the
    // already-read old value with the RHS and store the result
    // back to the same element.
    if let Some((array, index, old_val, op, root, elem_ty, span)) =
      self.pending_compound_array.take()
    {
      let (Some(_rhs_value), Some(_rhs_ty)) =
        (self.value_stack.pop(), self.ty_stack.pop())
      else {
        return;
      };
      let rhs_sir = self.sir_values.pop();

      let is_mutable = self
        .locals
        .iter()
        .rev()
        .find(|l| l.name == root)
        .is_some_and(|l| l.mutability == Mutability::Yes);

      if !is_mutable {
        self.report(ErrorKind::ImmutableVariable, span);

        return;
      }

      if let Some(rhs_s) = rhs_sir {
        let new_val = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        self.sir.emit(Insn::BinOp {
          dst: new_val,
          op,
          lhs: old_val,
          rhs: rhs_s,
          ty_id: elem_ty,
        });

        self.sir.emit(Insn::ArrayStore {
          array,
          index,
          value: new_val,
          ty_id: elem_ty,
          owner: Some(root),
        });
      }

      return;
    }

    // Nested field compound assign recovered its field read
    // up front; combine with the RHS and store through the
    // base pointer directly.
    if let Some((base, field_idx, field_ty, old_val, op, root, span)) =
      self.pending_compound_field.take()
    {
      let (Some(_rhs_value), Some(_rhs_ty)) =
        (self.value_stack.pop(), self.ty_stack.pop())
      else {
        return;
      };
      let rhs_sir = self.sir_values.pop();

      let is_mutable = self
        .locals
        .iter()
        .rev()
        .find(|l| l.name == root)
        .is_some_and(|l| l.mutability == Mutability::Yes);

      if !is_mutable {
        self.report(ErrorKind::ImmutableVariable, span);

        return;
      }

      if let Some(rhs_s) = rhs_sir {
        let new_val = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        self.sir.emit(Insn::BinOp {
          dst: new_val,
          op,
          lhs: old_val,
          rhs: rhs_s,
          ty_id: field_ty,
        });

        self.sir.emit(Insn::FieldStore {
          base,
          index: field_idx,
          value: new_val,
          ty_id: field_ty,
        });
      }

      return;
    }

    let (name, op, span) = match self.pending_compound.take() {
      Some(c) => c,
      None => return,
    };

    // Pop the RHS value (processed by the main loop).
    let (Some(_rhs_value), Some(rhs_ty)) =
      (self.value_stack.pop(), self.ty_stack.pop())
    else {
      return;
    };
    let rhs_sir = self.sir_values.pop();

    // Find the mutable variable. For field access
    // (`self.x += 1`), `name` is the field — look up
    // the receiver (`self`) and check its mutability.
    let local = self
      .lookup_local_idx(name)
      .and_then(|i| self.locals.get_mut(i as usize));

    let Some(local) = local else {
      // Not a direct local — field compound assign
      // (e.g., `self.x += 1`). Emit SIR for:
      //   TupleIndex (read) + BinOp + FieldStore (write).
      let recv_sym = match self.pending_compound_receiver.take() {
        Some(s) => s,
        None => return,
      };

      // Check receiver mutability and local kind.
      let recv_info = self
        .locals
        .iter()
        .rev()
        .find(|l| l.name == recv_sym)
        .map(|l| (l.ty_id, l.mutability, l.local_kind));

      let Some((recv_ty, recv_mut, recv_kind)) = recv_info else {
        return;
      };

      if recv_mut != Mutability::Yes {
        self.report(ErrorKind::ImmutableVariable, span);
        return;
      }

      // Resolve field index from the struct type.
      let field_info = if let Ty::Struct(sid) = self.ty_checker.kind_of(recv_ty)
      {
        if let Some(st) = self.ty_checker.ty_table.struct_ty(sid) {
          let st = *st;
          let fields = self.ty_checker.ty_table.struct_fields(&st).to_vec();

          fields
            .iter()
            .enumerate()
            .find(|(_, f)| f.name == name)
            .map(|(i, f)| (i as u32, f.ty_id))
        } else {
          None
        }
      } else {
        None
      };

      let Some((field_idx, field_ty)) = field_info else {
        return;
      };

      if let Some(rhs_s) = rhs_sir {
        // Load receiver pointer. Use Param source for
        // parameters (e.g., self) so the codegen reads
        // from the param spill slot, not mutable_slots.
        let recv_src = if recv_kind == LocalKind::Parameter {
          let param_idx = self
            .current_function
            .as_ref()
            .and_then(|ctx| {
              self
                .find_fun(ctx.name)
                .and_then(|f| f.params.iter().position(|(n, _)| *n == recv_sym))
            })
            .unwrap_or(0) as u32;

          LoadSource::Param(param_idx)
        } else {
          LoadSource::Local(recv_sym)
        };

        let recv_dst = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        self.sir.emit(Insn::Load {
          dst: recv_dst,
          src: recv_src,
          ty_id: recv_ty,
        });

        // Read current field value.
        let old_val = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        self.sir.emit(Insn::TupleIndex {
          dst: old_val,
          tuple: recv_dst,
          index: field_idx,
          ty_id: field_ty,
        });

        // Compute new value.
        let new_val = ValueId(self.sir.next_value_id);
        self.sir.next_value_id += 1;

        self.sir.emit(Insn::BinOp {
          dst: new_val,
          op,
          lhs: old_val,
          rhs: rhs_s,
          ty_id: field_ty,
        });

        // Write back to field.
        self.sir.emit(Insn::FieldStore {
          base: recv_dst,
          index: field_idx,
          value: new_val,
          ty_id: field_ty,
        });
      }
      return;
    };

    if local.mutability != Mutability::Yes {
      self.report(ErrorKind::ImmutableVariable, span);
      return;
    }

    let Some(unified_ty) = self.ty_checker.unify(local.ty_id, rhs_ty, span)
    else {
      return;
    };

    // Emit Load(x) + BinOp(op, loaded, rhs) + Store(x).
    if let Some(rhs_s) = rhs_sir {
      let load_dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      self.sir.emit(Insn::Load {
        dst: load_dst,
        src: LoadSource::Local(name),
        ty_id: unified_ty,
      });

      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      let result_sir = self.sir.emit(Insn::BinOp {
        dst,
        op,
        lhs: load_dst,
        rhs: rhs_s,
        ty_id: unified_ty,
      });

      self.sir.emit(Insn::Store {
        name,
        value: result_sir,
        ty_id: unified_ty,
      });

      local.value_id = self.values.store_runtime(0);
    }
  }

  // ===== STRUCTURED CONCURRENCY =====

  /// Opens a `nursery { body }` scope. Mints a unique label,
  /// pushes it plus the body's closing RBrace index onto
  /// `nursery_stack`, and emits `Insn::NurseryBegin`. The
  /// matching `NurseryEnd` is emitted by
  /// `close_nursery_at_rbrace` when the walker reaches the
  /// recorded RBrace index.
  fn execute_nursery(&mut self, _idx: usize, header: &NodeHeader) {
    let children_end = (header.child_start + header.child_count()) as usize;
    // The body block sits at `idx + 1` and closes at
    // `children_end - 1` (inclusive of the RBrace).
    let rbrace_idx = children_end.saturating_sub(1);
    let label = self.sir.next_label();

    self.nursery_stack.push((label, rbrace_idx));
    self.sir.emit(Insn::NurseryBegin {
      label,
      kind: NurseryKind::Scoped,
    });
  }

  /// Same shape as [`execute_nursery`] but emits a
  /// `Supervised`-kind `NurseryBegin`. The runtime
  /// uses the kind to decide whether a panic cascades
  /// past the scope into the enclosing task.
  fn execute_supervise(&mut self, _idx: usize, header: &NodeHeader) {
    let children_end = (header.child_start + header.child_count()) as usize;
    let rbrace_idx = children_end.saturating_sub(1);
    let label = self.sir.next_label();

    self.nursery_stack.push((label, rbrace_idx));
    self.sir.emit(Insn::NurseryBegin {
      label,
      kind: NurseryKind::Supervised,
    });
  }

  /// If `rbrace_idx` matches the top of `nursery_stack`, pop
  /// and emit the matching `Insn::NurseryEnd`. Called from
  /// the RBrace dispatch path before the normal block-close
  /// handling runs.
  fn close_nursery_at_rbrace(&mut self, rbrace_idx: usize) {
    if let Some(&(_, expected)) = self.nursery_stack.last()
      && expected == rbrace_idx
    {
      let (label, _) = self.nursery_stack.pop().unwrap();

      self.sir.emit(Insn::NurseryEnd { label });
    }
  }

  /// Opens a `spawn callee(args)` site. Refuses any
  /// spawn not lexically inside a `nursery { }` — no
  /// orphan tasks. On success, records
  /// `pending_spawn = (spawn_idx, rparen_idx, kind)`
  /// so the call-emit path can redirect the upcoming
  /// `Call` into a `TaskSpawn` with the correct kind.
  /// A leading `Token::Thread` marker in the Spawn's
  /// children signals the OS-thread variant.
  fn execute_spawn(&mut self, idx: usize, header: &NodeHeader) {
    if self.nursery_stack.is_empty() {
      let span = self.tree.spans[idx];

      self.report(ErrorKind::SpawnOutsideNursery, span);

      return;
    }

    let children_end = (header.child_start + header.child_count()) as usize;

    // Kind detection — if the first child is a
    // synthetic `Token::Thread` marker, this is a
    // `spawn thread fn()` (OS-thread spawn). The
    // parser emits that marker only when it
    // contextually recognized the `thread` modifier
    // between `spawn` and the callee ident.
    let kind = if idx + 1 < children_end
      && self.tree.nodes[idx + 1].token == Token::Thread
    {
      SpawnKind::Thread
    } else {
      SpawnKind::Green
    };

    // The Spawn's body is a call expression. Its trailing
    // `Semicolon` may or may not be a child (depending on
    // the statement shape), so scan backwards from the end
    // of the child range for the first `RParen` — that's
    // the call's closing paren that the call-emit path
    // will use as its match key.
    let mut rparen_idx = None;

    for i in (idx + 1..children_end).rev() {
      if self.tree.nodes[i].token == Token::RParen {
        rparen_idx = Some(i);

        break;
      }
    }

    if let Some(rp) = rparen_idx {
      self.pending_spawn = Some((idx, rp, kind));
    }
  }

  /// Finalizes an `await expr` — the operand has already
  /// pushed its `Ty::Task(T)` value onto the three stacks,
  /// so this arm pops the task handle, emits `TaskAwait`
  /// binding `dst` to `T`, and pushes `dst` back as the
  /// unwrapped value.
  fn execute_await(&mut self, idx: usize) {
    let task_ty = match self.ty_stack.last().copied() {
      Some(ty) => ty,
      None => return,
    };

    // Unwrap `Ty::Task(T)` → `T`. Anything else is a hard
    // error; the operand wasn't a task handle.
    let inner_ty = match self.ty_checker.kind_of(task_ty) {
      Ty::Task(t) => t,
      _ => {
        let span = self.tree.spans[idx];

        self.report(ErrorKind::AwaitOnNonTask, span);

        return;
      }
    };

    let task_sir = match self.sir_values.pop() {
      Some(v) => v,
      None => return,
    };

    self.value_stack.pop();
    self.ty_stack.pop();

    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let dst_sir = self.sir.emit(Insn::TaskAwait {
      dst,
      task: task_sir,
      ty_id: inner_ty,
    });

    // Push the unwrapped value back onto the stacks.
    let slot = self.values.store_runtime(0);

    self.value_stack.push(slot);
    self.ty_stack.push(inner_ty);
    self.sir_values.push(dst_sir);
  }

  /// Executes a `select { chan_expr => fn(p: T) => body, ... }`
  /// scope end-to-end. Drives arm collection, SIR
  /// emission, and the dispatch ladder that routes
  /// control into the arm whose channel fired.
  ///
  /// Pipeline:
  ///
  /// 1. Walk the body tree splitting arms on top-level
  ///    `Comma`, each arm on its top-level `FatArrow`
  ///    (`chan_expr => arm_body`).
  /// 2. Evaluate every chan expression sub-tree through
  ///    `execute_node` to harvest its `ValueId` and
  ///    derive the shared `elem_ty` from the first
  ///    `Rx<T>` / `Tx<T>`.
  /// 3. Emit one `SelectWait { chans, out_which,
  ///    out_value, elem_ty }` carrying every chan.
  ///    Codegen lowers this to a `BL _zo_select_wait`
  ///    with the on-stack chans array + output buffer.
  /// 4. For each arm index `i`, emit
  ///    `BinOp Eq(out_which, i) -> cmp;
  ///     BranchIfNot(cmp, next)` before executing the
  ///    arm body; jump to `end` after the body. A per-
  ///    arm scope binds the closure parameter's symbol
  ///    to `out_value` (via a `Store`) so references to
  ///    it inside the body lower to `Load
  ///    LoadSource::Local(sym)` reading the runtime-
  ///    written slot.
  fn execute_select(&mut self, _idx: usize, header: &NodeHeader) {
    let children_start = header.child_start as usize;
    let children_end = (header.child_start + header.child_count()) as usize;

    // Prevent the main loop from walking any of the
    // select body — `execute_select` owns the traversal
    // so arm bodies land in the right dispatch position.
    self.skip_until = children_end;

    // Locate the body's `LBrace`. Every other child is
    // trivia (whitespace/Comment never reach here).
    let lbrace_idx = match (children_start..children_end)
      .find(|&i| self.tree.nodes[i].token == Token::LBrace)
    {
      Some(i) => i,
      None => return,
    };

    let lb = self.tree.nodes[lbrace_idx];
    let body_first = lb.child_start as usize;
    let body_last_excl = (lb.child_start + lb.child_count()) as usize;

    // The trailing `RBrace` is the last child of
    // `LBrace`; carve it out so arm scanning stops
    // before the closer.
    let body_end = if body_last_excl > body_first
      && self.tree.nodes[body_last_excl - 1].token == Token::RBrace
    {
      body_last_excl - 1
    } else {
      body_last_excl
    };

    // Scan the body splitting arms on top-level `Comma`.
    // Each arm carries its `FatArrow` position so we
    // can slice chan expression vs. arm body.
    //
    // Depth tracks nested `(...)`, `[...]`, `{...}` so
    // an inner closure's commas/fat arrows do not leak
    // into the outer arm boundary.
    let mut arms: Vec<(usize, usize, usize)> = Vec::new();
    let mut arm_start = body_first;
    let mut fat_arrow: Option<usize> = None;
    let mut depth: i32 = 0;

    let mut j = body_first;

    while j < body_end {
      let tok = self.tree.nodes[j].token;

      match tok {
        Token::LParen | Token::LBracket | Token::LBrace => depth += 1,
        Token::RParen | Token::RBracket | Token::RBrace => depth -= 1,
        Token::FatArrow if depth == 0 && fat_arrow.is_none() => {
          fat_arrow = Some(j);
        }
        Token::Comma if depth == 0 => {
          if let Some(fa) = fat_arrow.take() {
            arms.push((arm_start, fa, j));
          }

          arm_start = j + 1;
        }
        _ => {}
      }

      j += 1;
    }

    // Trailing arm (no trailing comma).
    if let Some(fa) = fat_arrow
      && arm_start < body_end
    {
      arms.push((arm_start, fa, body_end));
    }

    if arms.is_empty() {
      return;
    }

    // Allocate the two ValueIds the runtime writes into
    // before the arms materialize.
    let out_which = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let out_value = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    // Evaluate every chan expression, collect ValueIds
    // and the shared element type.
    let mut chans: Vec<ValueId> = Vec::with_capacity(arms.len());
    let mut elem_ty = self.ty_checker.fresh_var();

    for &(chan_start, fa, _body_end) in &arms {
      let saved_skip = self.skip_until;

      self.skip_until = 0;

      let mut k = chan_start;

      while k < fa {
        if k < self.skip_until {
          k = self.skip_until;
          continue;
        }

        let h = self.tree.nodes[k];

        self.execute_node(&h, k);

        k += 1;
      }

      self.skip_until = saved_skip;

      let chan_vid = self.sir_values.pop().unwrap_or(ValueId(u32::MAX));

      self.value_stack.pop();

      let chan_ty = self.ty_stack.pop().unwrap_or(self.ty_checker.unit_type());

      // Derive `elem_ty` from `Rx<T>` / `Tx<T>`. Either
      // half is accepted — the runtime reads whichever
      // chan handle the user passed.
      match self.ty_checker.kind_of(chan_ty) {
        Ty::ChannelRx(inner) | Ty::ChannelTx(inner) => elem_ty = inner,
        _ => {}
      }

      chans.push(chan_vid);
    }

    // Emit the wait. Codegen lowers this to the runtime
    // call and stages `out_which` into an executor-
    // visible register. The companion `SelectRecv`
    // below reads the runtime-written value out of the
    // scratch buffer into `out_value`.
    let chans_len = chans.len() as u32;

    self.sir.emit(Insn::SelectWait {
      out_which,
      chans,
      elem_ty,
    });

    self.sir.emit(Insn::SelectRecv {
      dst: out_value,
      which: out_which,
      ty_id: elem_ty,
      chans_len,
    });

    let end_label = self.sir.next_label();
    let int_ty = self.ty_checker.int_type();
    let bool_ty = self.ty_checker.bool_type();

    for (i, &(_chan_start, fa, body_end_arm)) in arms.iter().enumerate() {
      let next_label = self.sir.next_label();

      // `ConstInt(i)` — the arm-index sentinel to match
      // against `out_which`.
      let i_const = ValueId(self.sir.next_value_id);

      self.sir.next_value_id += 1;

      self.sir.emit(Insn::ConstInt {
        dst: i_const,
        value: i as u64,
        ty_id: int_ty,
      });

      // `cmp = out_which == i`.
      let cmp = ValueId(self.sir.next_value_id);

      self.sir.next_value_id += 1;

      self.sir.emit(Insn::BinOp {
        dst: cmp,
        op: zo_sir::BinOp::Eq,
        lhs: out_which,
        rhs: i_const,
        ty_id: bool_ty,
      });

      // Fall through to next arm if this one didn't fire.
      self.sir.emit(Insn::BranchIfNot {
        cond: cmp,
        target: next_label,
      });

      // Walk the arm body with the closure parameter
      // bound to `out_value` for the duration of the
      // arm's scope.
      self.execute_select_arm_body(fa + 1, body_end_arm, out_value, elem_ty);

      self.sir.emit(Insn::Jump { target: end_label });
      self.sir.emit(Insn::Label { id: next_label });
    }

    self.sir.emit(Insn::Label { id: end_label });

    self.skip_until = children_end;
  }

  /// Emit the body of a single `select` arm.
  ///
  /// Handles two surface forms:
  ///
  /// - `chan => fn(p: T) => body` — the closure wraps
  ///   the body and names the received value as `p`.
  ///   The closure param is bound to the shared
  ///   `out_value` via a `Store` so body `Ident(p)`
  ///   loads lower naturally through `LoadSource::
  ///   Local(sym)` — no ad-hoc substitution pass.
  ///
  /// - `chan => stmt` — direct statement arm (no value
  ///   binding). Walked linearly through `execute_node`.
  fn execute_select_arm_body(
    &mut self,
    body_start: usize,
    body_end: usize,
    out_value: ValueId,
    param_ty: TyId,
  ) {
    self.push_scope();

    // Arms run for side effects — the select's value comes
    // from the runtime `SelectRecv`, not an arm body's stack
    // value. Snapshot the stacks so any value the body leaves
    // (e.g. a `showln` unit result, or an unresolved channel
    // element) is dropped instead of leaking past the select.
    let stack_base = (
      self.value_stack.len(),
      self.ty_stack.len(),
      self.sir_values.len(),
    );

    let first_tok = self.tree.nodes.get(body_start).map(|n| n.token);

    if first_tok == Some(Token::Fn) {
      let fn_hdr = self.tree.nodes[body_start];
      let fn_children_start = fn_hdr.child_start as usize;
      let fn_children_end =
        (fn_hdr.child_start + fn_hdr.child_count()) as usize;

      // Scan the closure header for its first
      // parameter name and the position of the body
      // separator (`=>` or `{`). `paren_depth` gates
      // identifier capture so only tokens inside
      // `(...)` count as param names.
      let mut param_name: Option<Symbol> = None;
      let mut body_walk_start: Option<usize> = None;
      let mut paren_depth: i32 = 0;

      let mut k = fn_children_start;

      while k < fn_children_end {
        match self.tree.nodes[k].token {
          Token::LParen => paren_depth += 1,
          Token::RParen => paren_depth -= 1,
          Token::Ident if paren_depth > 0 && param_name.is_none() => {
            param_name = self.node_value(k).and_then(|v| match v {
              NodeValue::Symbol(s) => Some(s),
              _ => None,
            });
          }
          Token::FatArrow | Token::LBrace
            if paren_depth == 0 && body_walk_start.is_none() =>
          {
            body_walk_start = Some(k);
            break;
          }
          _ => {}
        }

        k += 1;
      }

      // Bind the closure param to `out_value` so body
      // identifier references resolve to a real stack
      // slot. `Store` allocates the slot; `Load` in the
      // body reads it. Skipped when the arm has no
      // parameter (rare — `fn() => ...`).
      if let Some(sym) = param_name {
        self.sir.emit(Insn::Store {
          name: sym,
          value: out_value,
          ty_id: param_ty,
        });

        let value_id = self.values.store_runtime(0);

        self.push_local(Local {
          name: sym,
          ty_id: param_ty,
          value_id,
          pubness: Pubness::No,
          mutability: Mutability::No,
          sir_value: Some(out_value),
          local_kind: LocalKind::Variable,
          auto_drop: AutoDrop::No,
          owning_pack: None,
          span: Span::ZERO,
        });

        if let Some(frame) = self.scope_stack.last_mut() {
          frame.count += 1;
        }
      }

      // Walk the closure body. `FatArrow` is a no-op in
      // the main dispatch and `LBrace` drives its own
      // scope through `execute_node`, so starting at
      // the separator keeps scoping balanced.
      if let Some(start) = body_walk_start {
        let saved_skip = self.skip_until;

        self.skip_until = 0;

        let mut k = start;

        while k < fn_children_end {
          if k < self.skip_until {
            k = self.skip_until;
            continue;
          }

          let h = self.tree.nodes[k];

          self.execute_node(&h, k);

          k += 1;
        }

        self.skip_until = saved_skip;
      }
    } else {
      // Direct statement arm — walk linearly.
      let saved_skip = self.skip_until;

      self.skip_until = 0;

      let mut k = body_start;

      while k < body_end {
        if k < self.skip_until {
          k = self.skip_until;
          continue;
        }

        let h = self.tree.nodes[k];

        self.execute_node(&h, k);

        k += 1;
      }

      self.skip_until = saved_skip;
    }

    self.value_stack.truncate(stack_base.0);
    self.ty_stack.truncate(stack_base.1);
    self.sir_values.truncate(stack_base.2);

    self.pop_scope();
  }

  /// Executes return statement - acts as an introducer.
  fn execute_return(&mut self, _node_idx: usize) {
    // Only process return if we're in a function body.
    let ret_ty = match self.current_function.as_mut() {
      Some(ctx) => {
        ctx.pending_return = true;
        ctx.has_explicit_return = true;
        ctx.return_ty
      }
      None => return,
    };

    // Steer the return expression toward the fn's declared
    // return type so bare literals (`return 42;` in
    // `fn() -> s64`) adopt it. Paired pop in
    // `check_pending_return` at the matching emit site.
    self.expected_ty_stack.push(Some(ret_ty));
  }

  /// Check if we have a pending return and emit it with the current stack value
  fn check_pending_return(&mut self) {
    // Inside a ternary, the Colon and RBrace handlers
    // emit per-arm Returns instead. Pop the return-site
    // expected-type frame here so the stack stays balanced
    // even on the ternary early return — each arm's
    // literals were already evaluated with the frame live.
    if self
      .branch_stack
      .last()
      .is_some_and(|c| c.kind == BranchKind::Ternary)
    {
      if let Some(ref mut ctx) = self.current_function
        && ctx.pending_return
      {
        self.expected_ty_stack.pop();
        ctx.pending_return = false;
      }

      return;
    }

    if self
      .current_function
      .as_ref()
      .is_some_and(|c| c.pending_return)
    {
      // We have a pending return and a value on the stack
      let (return_value, return_ty) =
        if !self.sir_values.is_empty() && !self.ty_stack.is_empty() {
          let ty = self
            .ty_stack
            .last()
            .copied()
            .unwrap_or(self.ty_checker.unit_type());

          let sir_value = self.sir_values.last().copied();

          (sir_value, ty)
        } else {
          (None, self.ty_checker.unit_type())
        };

      // The name is primary, the value secondary: ariadne
      // splits an out-of-order pair into two boxes, so the
      // earlier span must come first.
      let unit_ty = self.ty_checker.unit_type();
      let (fn_is_unit, no_annotation, name_span) = self
        .current_function
        .as_ref()
        .map(|c| {
          (
            c.return_ty == unit_ty,
            !c.has_return_type_annotation,
            c.name_span,
          )
        })
        .unwrap_or((true, true, Span::ZERO));

      if return_ty != unit_ty && fn_is_unit && no_annotation {
        let value_span = return_value
          .and_then(|v| self.span_of_value(v))
          .unwrap_or(name_span);

        // With the name captured, point primary at it and the
        // value second; without it, a single caret on the value.
        let (primary, secondary) = if name_span == Span::ZERO {
          (value_span, Span::ZERO)
        } else {
          (name_span, value_span)
        };

        let error = self.type_mismatch_error(primary, secondary);

        report_error_with_detail(
          error,
          Detail::DiscardedValue {
            found: self.ty_display_name(return_ty).into(),
          },
        );
      }

      // Emit the Return instruction
      self.emit_return_drops();

      self.sir.emit(Insn::Return {
        value: return_value,
        ty_id: return_ty,
      });

      // Pop the return value from stacks so it doesn't
      // leak into subsequent code (e.g. `if x <= 1 {
      // return 1; } return x * fact(x-1);` — the stale
      // `1` from the if body must not become an operand
      // for the `*` in the recursive case).
      if return_value.is_some() {
        self.value_stack.pop();
        self.ty_stack.pop();
        self.sir_values.pop();
      }

      // Clear the pending flag
      if let Some(ctx) = &mut self.current_function {
        ctx.pending_return = false;
      }

      // Matching pop for the push in `execute_return`.
      self.expected_ty_stack.pop();
    }
  }

  /// Returns true if `dot_idx` is part of a pack-dotted
  /// chain (`pack.fn()`, `outer.inner.fn()`). Walks back
  /// through alternating `Ident`/`Dot` in postfix order
  /// until it reaches the root ident — if that root is a
  /// declared pack name (`self.pack_names`), this Dot is
  /// a namespace-qualification dot, not a field access.
  fn is_pack_chain_dot(&self, dot_idx: usize) -> bool {
    let Some(root_idx) = self.pack_chain_root(dot_idx) else {
      return false;
    };

    // Pack name shadowed by a local binding — defer to the
    // local. Without this, `load core::c::*;` makes the
    // single-letter local `imu c: Shape = ...; c.to_json()`
    // route through the pack-chain branch (`c.to_json` as
    // `c::to_json`) and skip the dot-method dispatch. The
    // local shadow is a syntactic resolution rule: any
    // ident that names a live local must read the local,
    // even when an outer scope (here, the prelude pack)
    // exports the same name.
    let Some(NodeValue::Symbol(root_sym)) = self.node_value(root_idx) else {
      return true;
    };

    self.lookup_local(root_sym).is_none()
  }

  /// Walks an `Ident :: Ident :: ...` chain backwards
  /// from `start_idx` and returns every segment symbol
  /// in root-to-leaf order. `None` when the start isn't
  /// an `Ident` or when no `Symbol` sits on the path.
  fn walk_colon_chain(&self, start_idx: usize) -> Option<Vec<Symbol>> {
    if self.tree.nodes[start_idx].token != Token::Ident {
      return None;
    }

    let mut segments = Vec::new();
    let mut cursor = start_idx;

    loop {
      let sym = match self.node_value(cursor) {
        Some(NodeValue::Symbol(s)) => s,
        _ => return None,
      };

      segments.push(sym);

      if cursor < 2
        || self.tree.nodes[cursor - 1].token != Token::ColonColon
        || self.tree.nodes[cursor - 2].token != Token::Ident
      {
        break;
      }

      cursor -= 2;
    }

    segments.reverse();

    Some(segments)
  }

  /// `true` when the `Ident` at `idx` is an interior /
  /// trailing segment of a `pack::sub::leaf` chain whose
  /// leftmost segment is a declared pack name (and not
  /// shadowed by a live local). Symmetric to
  /// `is_pack_chain_dot` for `Token::Dot` chains —
  /// suppresses `UndefinedVariable` on middle segments
  /// that the analyzer wouldn't otherwise recognize
  /// (e.g. `info` in `sys::info::cpu_count()` when only
  /// `sys` is loaded). Genuine typos (`Bad::field` where
  /// `Bad` is neither a pack nor an enum nor a struct)
  /// keep firing the diagnostic because their chain
  /// root fails the pack-membership check.
  fn is_pack_chain_segment(&self, idx: usize) -> bool {
    let Some(segments) = self.walk_colon_chain(idx) else {
      return false;
    };

    if segments.len() < 2 {
      return false;
    }

    let root_sym = segments[0];

    self.pack_names.contains(&root_sym) && self.lookup_local(root_sym).is_none()
  }

  /// Walk back the pack-dot chain ending at `dot_idx` and
  /// return the tree index of the root Ident (the pack
  /// name) if the chain roots in a declared pack. Used by
  /// `is_pack_chain_dot` and the dot-call resolver.
  fn pack_chain_root(&self, dot_idx: usize) -> Option<usize> {
    let mut i = dot_idx;

    loop {
      if i < 2 || self.tree.nodes[i].token != Token::Dot {
        return None;
      }

      if self.tree.nodes[i - 1].token != Token::Ident {
        return None;
      }

      // Nested chain: another Dot before the Ident.
      if i >= 3 && self.tree.nodes[i - 2].token == Token::Dot {
        i -= 2;
        continue;
      }

      // Reached the root.
      if i < 2 || self.tree.nodes[i - 2].token != Token::Ident {
        return None;
      }

      let root_sym = match self.node_value(i - 2) {
        Some(NodeValue::Symbol(s)) => s,
        _ => return None,
      };

      if self.pack_names.contains(&root_sym) {
        return Some(i - 2);
      }

      return None;
    }
  }

  /// Walks a postfix dot chain whose last token is at
  /// `end_idx` (which may be an `Ident` leaf or a `Dot`
  /// interior node) and appends every Ident symbol it
  /// passes into `parts`, in root-to-leaf order. Returns
  /// `false` if the shape is malformed.
  ///
  /// Postfix encoding:
  /// - `a.b`     → `a b .`     → [a, b]
  /// - `a.b.c`   → `a b . c .` → [a, b, c]
  /// - `a.b.c.d` → `a b . c . d .`
  fn collect_dot_chain(&self, end_idx: usize, parts: &mut Vec<Symbol>) -> bool {
    match self.tree.nodes[end_idx].token {
      Token::Ident => match self.node_value(end_idx) {
        Some(NodeValue::Symbol(s)) => {
          parts.push(s);

          true
        }
        _ => false,
      },
      Token::Dot => {
        if end_idx < 2 {
          return false;
        }

        let method_idx = end_idx - 1;
        let recv_end = end_idx - 2;

        if self.tree.nodes[method_idx].token != Token::Ident {
          return false;
        }

        // Recurse into receiver first so parts stay in
        // root-to-leaf order.
        if !self.collect_dot_chain(recv_end, parts) {
          return false;
        }

        match self.node_value(method_idx) {
          Some(NodeValue::Symbol(s)) => {
            parts.push(s);

            true
          }
          _ => false,
        }
      }
      _ => false,
    }
  }

  /// Resolves a pack-dotted call `pack.fn(...)` or
  /// `outer.inner.fn(...)` to its fully-qualified mangled
  /// callee symbol (`pack::fn`, `outer::inner::fn`) if
  /// the tree at `lparen_idx` has that shape AND the
  /// mangled name resolves to a declared function.
  fn resolve_pack_dotted_call(&self, lparen_idx: usize) -> Option<Symbol> {
    if lparen_idx < 3 {
      return None;
    }

    // Must be `... . ( ...`.
    if self.tree.nodes[lparen_idx - 1].token != Token::Dot {
      return None;
    }

    let leaf_dot = lparen_idx - 1;

    // Verify this dot's chain roots in a declared pack.
    let root_idx = self.pack_chain_root(leaf_dot)?;

    // Same shadowing rule as `is_pack_chain_dot`: a live
    // local with the pack's name wins. Without this,
    // `c.to_json()` with `c: Shape` and `core::c` loaded
    // would resolve to `c::to_json` and miss the method.
    if let Some(NodeValue::Symbol(root_sym)) = self.node_value(root_idx)
      && self.lookup_local(root_sym).is_some()
    {
      return None;
    }

    let mut parts: Vec<Symbol> = Vec::new();

    if !self.collect_dot_chain(leaf_dot, &mut parts) {
      return None;
    }

    if parts.len() < 2 {
      return None;
    }

    self.resolve_chain_to_fun(&parts)
  }

  /// Resolve a pack path's segments (root..=leaf, e.g.
  /// `[inner, inner2, hello]`) to the fully-qualified mangled
  /// callee symbol, trying the path as written and then under
  /// each enclosing pack-context prefix. Shared by the `.` and
  /// `::` call resolvers so both reach locally-declared nested
  /// packs, whose funs register in `fun_by_name` under the full
  /// `a::b::c` mangling rather than in `pack_fun_by_name`.
  fn resolve_chain_to_fun(&self, parts: &[Symbol]) -> Option<Symbol> {
    if parts.len() < 2 {
      return None;
    }

    let raw_parts: Vec<String> = parts
      .iter()
      .map(|s| self.interner.get(*s).to_owned())
      .collect();

    // Resolution order mirrors name lookup in other
    // languages: first try the path as written (absolute
    // from any pack we've seen), then try prefixing with
    // the enclosing pack context (so `inner2.hello()`
    // inside `pack inner { fun h() { ... } }` binds to
    // `inner::inner2::hello`).
    let as_written = raw_parts.join("::");

    if let Some(sym) = self.interner.symbol(&as_written)
      && self.has_fun(sym)
    {
      return Some(sym);
    }

    for prefix_len in (1..=self.pack_context.len()).rev() {
      let mut prefixed: Vec<String> = self.pack_context[..prefix_len]
        .iter()
        .map(|(s, _)| self.interner.get(*s).to_owned())
        .collect();

      prefixed.extend(raw_parts.iter().cloned());

      let mangled = prefixed.join("::");

      if let Some(sym) = self.interner.symbol(&mangled)
        && self.has_fun(sym)
      {
        return Some(sym);
      }
    }

    None
  }

  /// Resolves a pack-qualified double-colon call
  /// (`sys::info::cpu_count(...)`,
  /// `core::sys::info::cpu_count(...)`) to its
  /// `(callee_pack, fn_name)` pair so codegen routes
  /// through the disambiguated `pack_fun_by_name` table.
  ///
  /// Symmetric to `resolve_pack_dotted_call` for `.`
  /// chains, with one structural difference: `::` is an
  /// infix operator in zo's tree (`<Ident> :: <Ident>`),
  /// so the rightmost token before `(` is the fn ident
  /// (NOT the `::` itself). The walker collects every
  /// `Ident :: Ident :: ... :: fn` segment, joins all
  /// but the leaf into the compound pack symbol, and
  /// looks it up against `pack_fun_by_name`.
  ///
  /// Longest-suffix matching strips leading segments
  /// when the full chain doesn't resolve — so
  /// `core::sys::info::cpu_count()` finds
  /// `(sys::info, cpu_count)` even though
  /// `implicit_pack_for` strips the search-root name
  /// (`core`) from the file's owning pack.
  ///
  /// Returns `None` for chains that fail to resolve OR
  /// for single-segment chains (`info::cpu_count()`) —
  /// the existing line-18666 path handles those via
  /// `pack_names` + bare-name fallback.
  fn resolve_pack_colon_colon_call(
    &self,
    lparen_idx: usize,
  ) -> Option<(Symbol, Symbol)> {
    if lparen_idx < 3 {
      return None;
    }

    // Leaf fn ident sits immediately before `(`. The
    // `::` operator precedes it in tree order.
    if self.tree.nodes[lparen_idx - 1].token != Token::Ident {
      return None;
    }

    if self.tree.nodes[lparen_idx - 2].token != Token::ColonColon {
      return None;
    }

    let fn_name = match self.node_value(lparen_idx - 1) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return None,
    };

    // Walk back through `<Ident> :: <Ident> :: ...`
    // collecting every namespace segment in root-to-leaf
    // order, starting at the ident BEFORE the rightmost
    // `::`.
    let pack_parts = self.walk_colon_chain(lparen_idx - 3)?;

    // Single-segment `info::cpu_count` — defer to the
    // existing path so apply-mangled lookups +
    // pack_names + bare fallback all still apply.
    if pack_parts.len() < 2 {
      return None;
    }

    let raw_parts: Vec<String> = pack_parts
      .iter()
      .map(|s| self.interner.get(*s).to_owned())
      .collect();

    // Try the full compound first, then progressively
    // strip leading segments. This handles writers that
    // include the search-root name as a leading segment
    // (`core::sys::info::cpu_count`) — the owning pack
    // recorded by `implicit_pack_for` drops the search
    // root, so the full literal won't match; the
    // skip-1 variant will.
    for skip in 0..pack_parts.len() {
      let tail = raw_parts[skip..].join("::");

      if let Some(pack_sym) = self.interner.symbol(&tail)
        && self.has_fun_in_pack(pack_sym, fn_name)
      {
        return Some((pack_sym, fn_name));
      }
    }

    None
  }

  /// Given a `LParen` tree index, returns the tree index of
  /// the function/closure Ident if this paren starts a call.
  ///
  /// Handles two layouts:
  ///   - `Ident LParen` → direct (idx - 1)
  ///   - `Ident Op LParen` → operator between (idx - 2),
  ///     validated by checking the Ident is a known function
  ///     or closure to avoid false positives like `a * (b)`.
  fn resolve_call_target(&mut self, lparen_idx: usize) -> Option<usize> {
    if lparen_idx == 0 {
      return None;
    }

    // Direct: Ident immediately before LParen.
    let prev = self.tree.nodes[lparen_idx - 1].token;

    if prev == Token::Ident {
      // A `::`-path (method/variant), `Dot`-path
      // (`pack.fn()`), or `@`-modifier (`check@eq(`)
      // before the Ident is always a call site — skip
      // the fun/closure validation.
      let has_path_prefix = lparen_idx >= 2
        && matches!(
          self.tree.nodes[lparen_idx - 2].token,
          Token::ColonColon | Token::Dot | Token::At
        );

      if has_path_prefix {
        return Some(lparen_idx - 1);
      }

      // Otherwise rule out variables: if the Ident
      // resolves to a known NON-closure local AND its type
      // isn't a `Fn`, the adjacent `(` is a group, not a
      // call (e.g. `low + (high - low)` where the parser
      // now emits `low` adjacent to `(`). A `Fn`-typed
      // runtime param (`pred: Fn($T) -> bool` inside an
      // `apply []$T { fun any }` body) carries
      // `Value::Runtime` at re-execute time but is still
      // callable — without the Fn gate, the call dispatch
      // collapses to a grouping expression and the body's
      // `pred(self[i])` evaluates `(self[i])` directly,
      // crashing the produced binary when `$T = str`.
      if let Some(NodeValue::Symbol(sym)) = self.node_value(lparen_idx - 1) {
        let local_info = self.lookup_local(sym).map(|l| {
          let vi = l.value_id.0 as usize;
          let value_is_closure = vi < self.values.kinds.len()
            && matches!(self.values.kinds[vi], Value::Closure);

          (l.ty_id, value_is_closure)
        });

        if let Some((ty_id, value_is_closure)) = local_info {
          let ty_is_fn = matches!(self.ty_checker.kind_of(ty_id), Ty::Fun(_));

          if !value_is_closure && !ty_is_fn {
            return None;
          }
        }
      }

      return Some(lparen_idx - 1);
    }

    // Operator between: Ident Op LParen. Two tokens in that place
    // are not operators. A `(` is the call's own parenthesis,
    // which makes this one a group opening its first argument:
    // `f((a + b) * c)`. A `.` makes the identifier a method name:
    // `value.name()` calls the method, whatever local or function
    // shares that name.
    if lparen_idx >= 2 && !matches!(prev, Token::LParen | Token::Dot) {
      let prev2 = self.tree.nodes[lparen_idx - 2].token;

      if prev2 == Token::Ident {
        // Validate: the Ident must be a known function or
        // closure. Otherwise it's a variable and the paren
        // is grouping (e.g. `a * (b + c)`).
        if let Some(NodeValue::Symbol(sym)) = self.node_value(lparen_idx - 2) {
          let is_fun = self.has_fun(sym);

          let is_closure = self.lookup_local(sym).is_some_and(|l| {
            let vi = l.value_id.0 as usize;

            vi < self.values.kinds.len()
              && matches!(self.values.kinds[vi], Value::Closure)
          });

          if is_fun || is_closure {
            return Some(lparen_idx - 2);
          }
        }
      }
    }

    None
  }

  /// Returns true if the Ident at `ident_idx` is the callee
  /// of an imminent call — direct (`f(`), operator-separated
  /// (`a + f(`), or modifier (`check@eq(`). Mirrors
  /// `resolve_call_target`'s logic from the LParen side, but
  /// looking forward from the Ident. Used by the Ident
  /// handler to decide whether to push a `Value::Closure`
  /// (first-class fun reference) vs skip pushing (callee
  /// about to be consumed by RParen).
  fn ident_is_call_target(&self, ident_idx: usize) -> bool {
    let n = self.tree.nodes.len();

    if ident_idx + 1 >= n {
      return false;
    }

    // Direct: `Ident (`. Validate the Ident is a function
    // or closure — otherwise the adjacent `(` is a group
    // (`x + (1)` emits `x, LParen` but `x` is a variable,
    // not a callee). Mirrors `resolve_call_target`.
    if self.tree.nodes[ident_idx + 1].token == Token::LParen {
      // `::`/`.`/`@` before the ident is always a call
      // site (`Point::new(`, `pack.fn(`, `check@eq(`).
      let has_path_prefix = ident_idx >= 1
        && matches!(
          self.tree.nodes[ident_idx - 1].token,
          Token::ColonColon | Token::Dot | Token::At
        );

      if has_path_prefix {
        return true;
      }

      // Mirror `resolve_call_target`: only REJECT the
      // call interpretation if the ident is a known
      // non-closure local. Otherwise (fun, closure, or
      // external) treat as a call site.
      if let Some(NodeValue::Symbol(sym)) = self.node_value(ident_idx) {
        let is_plain_local = self.lookup_local(sym).is_some_and(|l| {
          let vi = l.value_id.0 as usize;

          vi < self.values.kinds.len()
            && !matches!(self.values.kinds[vi], Value::Closure)
        });

        return !is_plain_local;
      }

      return true;
    }

    // Operator-separated: `Ident Op (` — mirror the LParen
    // prev2 branch of `resolve_call_target`. A `.` there makes
    // this identifier a method name, not a callee.
    if ident_idx + 2 < n
      && self.tree.nodes[ident_idx + 2].token == Token::LParen
      && self.tree.nodes[ident_idx + 1].token != Token::Dot
    {
      return true;
    }

    // Modifier call: `Ident @ Ident (`. The base ident is
    // still the callee; the middle ident is the modifier.
    if ident_idx + 3 < n
      && self.tree.nodes[ident_idx + 1].token == Token::At
      && self.tree.nodes[ident_idx + 2].token == Token::Ident
      && self.tree.nodes[ident_idx + 3].token == Token::LParen
    {
      return true;
    }

    false
  }

  /// Returns true if `rparen_idx` closes an `(...)` whose
  /// LParen is a call site (i.e. `f(` / `Type::m(`). Used at
  /// the RParen dispatcher to pick the call path before the
  /// tuple/grouping path — otherwise a call's closing `)`
  /// inside a tuple literal (`(f(x), g(y))`) would pop the
  /// surrounding tuple_ctx and silently drop the call.
  fn rparen_closes_call(&mut self, rparen_idx: usize) -> bool {
    let mut depth = 1i32;
    let mut idx = rparen_idx;

    while idx > 0 && depth > 0 {
      idx -= 1;

      match self.tree.nodes[idx].token {
        Token::RParen => depth += 1,
        Token::LParen => depth -= 1,
        _ => {}
      }
    }

    if depth != 0 {
      return false;
    }

    self.resolve_call_target(idx).is_some()
      || self.resolve_pack_dotted_call(idx).is_some()
  }

  /// Returns true if `rparen_idx` closes a `recv.method(..)`
  /// dot-call.
  ///
  /// `rparen_closes_call` only recognizes the direct (`f(`)
  /// and pack-dotted (`pack.fn(`) shapes — a dot-method
  /// call's LParen sits behind a `Dot`, so it slips through.
  /// Without this check, a method call nested inside an outer
  /// grouping (`(recv.method(x)) - y`) reaches the
  /// tuple-close branch first, which pops the *outer*
  /// `tuple_ctx` and rebuilds the un-consumed receiver + args
  /// into a bogus `TupleLiteral` — dropping the call entirely.
  ///
  /// Keyed on `dot_method_recv_ty`: the Dot handler stashes
  /// an entry there only after `is_dot_method_call` classifies
  /// the dot as a method call, so this confirms the dispatch
  /// rather than re-deriving it.
  fn rparen_closes_dot_method_call(&self, rparen_idx: usize) -> bool {
    let Some(lparen_idx) = self.find_matching_lparen(rparen_idx) else {
      return false;
    };

    lparen_idx >= 1
      && self.tree.nodes[lparen_idx - 1].token == Token::Dot
      && self.dot_method_recv_ty.contains_key(&(lparen_idx - 1))
  }

  /// Checks if RParen closes a function call and executes it.
  fn execute_potential_call(&mut self, rparen_idx: usize) {
    // Look back to find matching LParen
    let mut depth = 1;
    let mut lparen_idx = None;
    let mut idx = rparen_idx;

    while idx > 0 && depth > 0 {
      idx -= 1;

      match self.tree.nodes[idx].token {
        Token::RParen => depth += 1,
        Token::LParen => {
          depth -= 1;

          if depth == 0 {
            lparen_idx = Some(idx);
          }
        }
        _ => {}
      }
    }

    if let Some(lparen_idx) = lparen_idx {
      // Pack-dotted call (`pack.fn(...)`,
      // `outer.inner.fn(...)`). Walk back through the
      // chain, mangle to `outer::inner::fn`, emit the
      // call directly — none of the receiver-as-`self`
      // paths apply, there is no implicit argument.
      if let Some(mangled) = self.resolve_pack_dotted_call(lparen_idx) {
        // `pack.fn()` reaches a pack item through `.`. The
        // grammar resolves a pack path only with `::` — a
        // pack is a namespace, not a value — so report at the
        // offending dot. Still execute the resolved call to
        // keep the value stack balanced while we collect
        // further diagnostics; the reported error fails the
        // compile before codegen.
        self.report(ErrorKind::PackDotAccess, self.tree.spans[lparen_idx - 1]);
        self.execute_call(mangled, lparen_idx, rparen_idx);

        return;
      }

      // Pack-qualified `::` chain
      // (`sys::info::cpu_count(...)`,
      // `core::graphics::misato::scene(...)`). The
      // resolver returns `(callee_pack, fn_name)` — we
      // stash the pack as the one-shot hint so
      // `execute_call` picks the right FunDef out of
      // `pack_fun_by_name`, then dispatches with the
      // bare leaf name (the same shape the existing
      // line-18666 single-segment path uses for
      // intra-module qualified calls).
      if let Some((callee_pack, fn_name)) =
        self.resolve_pack_colon_colon_call(lparen_idx)
      {
        self.pending_callee_pack = Some(callee_pack);
        self.execute_call(fn_name, lparen_idx, rparen_idx);

        return;
      }

      // Check if there's an identifier before LParen.
      // Also check idx-2 via resolve_call_target for the
      // `1 + f(x)` pattern where an operator intervenes.
      if lparen_idx > 0 {
        let fun_idx = self
          .resolve_call_target(lparen_idx)
          .unwrap_or(lparen_idx - 1);

        if let Token::Ident = self.tree.nodes[fun_idx].token {
          // Check for modifier pattern: Ident @ Ident LParen
          // e.g., check@lt(a, b)
          let (base_idx, modifier) = if fun_idx >= 2
            && self.tree.nodes[fun_idx - 1].token == Token::At
            && self.tree.nodes[fun_idx - 2].token == Token::Ident
          {
            // fun_idx-2 = base ident, fun_idx-1 = @, fun_idx = modifier
            let mod_sym = self.node_value(fun_idx).and_then(|v| match v {
              NodeValue::Symbol(s) => Some(s),
              _ => None,
            });

            (fun_idx - 2, mod_sym)
          } else {
            (fun_idx, None)
          };

          // Check if this is a function declaration (has 'fun'
          // before the identifier)
          let is_declaration = if base_idx > 0 {
            matches!(self.tree.nodes[base_idx - 1].token, Token::Fun)
          } else {
            false
          };

          // Only execute call if it's not a declaration
          if !is_declaration
            && let Some(NodeValue::Symbol(fun_name)) = self.node_value(base_idx)
          {
            if let Some(mod_sym) = modifier {
              self.execute_check_modifier(
                fun_name, mod_sym, lparen_idx, rparen_idx,
              );
            } else {
              // Check for Type::method() / pack::fn() pattern.
              // Resolve in two passes:
              //   1. Try the mangled `Type::method` first.
              //      Inline packs (`pack p { fun h }`) and
              //      `apply Type` blocks register FunDefs
              //      under the mangled symbol — common case.
              //   2. Fall back to the bare `method` when
              //      `Type` is a known pack name. Pack files
              //      that declare FFI signatures keep their
              //      *bare* names so unqualified globbed
              //      calls (`load core::io::*;` →
              //      `showln(x)`) bind directly. Without
              //      this fallback the qualified form
              //      (`io::showln(x)`) interns a symbol no
              //      FunDef matches and codegen emits an
              //      unresolved call — which links into a
              //      stub the binary spins on at runtime.
              let call_name = if fun_idx >= 2
                && self.tree.nodes[fun_idx - 1].token == Token::ColonColon
                && matches!(
                  self.tree.nodes[fun_idx - 2].token,
                  Token::Ident | Token::SelfUpper,
                ) {
                // Full-chain resolution FIRST, to reach a fun in a
                // locally-declared nested pack
                // (`inner::inner2::hello()`). Unlike the dot
                // resolver, the adjacent-pair logic below only ever
                // sees the immediate parent (`inner2`), so it mangles
                // `inner2::hello` and misses the real symbol the fun
                // registered under — the full `inner::inner2::hello`
                // in `fun_by_name`. `walk_colon_chain` rebuilds the
                // whole root-to-leaf chain; `resolve_chain_to_fun`
                // then matches it (as written, then under each
                // enclosing pack-context prefix). It returns `None`
                // for `Self::method` (the chain root is `SelfUpper`,
                // not an `Ident`) and for loaded packs whose full
                // `a::b` isn't in `fun_by_name`, so both correctly
                // fall through to the adjacent-pair logic.
                if let Some(parts) = self.walk_colon_chain(fun_idx)
                  && let Some(mangled) = self.resolve_chain_to_fun(&parts)
                {
                  mangled
                } else {
                  // `Self::method(..)` inside an `apply Type {}`
                  // block resolves to the same `Type::method` symbol
                  // as the explicit form. The first segment is `Self`
                  // when the prior token is `SelfUpper`; substitute
                  // the apply'd type's symbol before mangling.
                  let type_sym = match self.tree.nodes[fun_idx - 2].token {
                    Token::SelfUpper => self.apply_context,
                    _ => match self.node_value(fun_idx - 2) {
                      Some(NodeValue::Symbol(s)) => Some(s),
                      _ => None,
                    },
                  };

                  if let Some(type_sym) = type_sym {
                    // Cross-module qualified call first:
                    // `alpha::process()` lands in
                    // `pack_fun_by_name` keyed by
                    // `(alpha, process)` so two modules
                    // can declare the same bare name
                    // without the last-write-wins
                    // collapse the bare `fun_by_name`
                    // would otherwise force. The hint
                    // rides one call deep into
                    // `execute_call` to stamp
                    // `Insn::Call.callee_pack` for
                    // codegen label disambiguation.
                    if self.has_fun_in_pack(type_sym, fun_name) {
                      self.pending_callee_pack = Some(type_sym);
                      fun_name
                    } else {
                      let ts = self.interner.get(type_sym).to_owned();
                      let ms = self.interner.get(fun_name).to_owned();
                      let mangled = format!("{ts}::{ms}");
                      let mangled_sym = self.interner.intern(&mangled);

                      if self.has_fun(mangled_sym) {
                        mangled_sym
                      } else if self.pack_names.contains(&type_sym)
                        && self.has_fun(fun_name)
                      {
                        fun_name
                      } else {
                        mangled_sym
                      }
                    }
                  } else {
                    fun_name
                  }
                }
              } else if fun_idx >= 2
                && self.tree.nodes[fun_idx - 1].token == Token::Dot
              {
                // Channel built-in methods — intercepted
                // before `resolve_dot_call` because there's
                // no user-defined `Tx::send` / `Rx::recv`
                // FunDef to match against. `send` is only
                // valid on `Ty::ChannelTx(_)`, `recv` only
                // on `Ty::ChannelRx(_)`. Crossed calls
                // (`rx.send()` / `tx.recv()`) report a
                // hard `InvalidMethodCall` — otherwise
                // the fall-through path would silently
                // treat the method name as an unresolved
                // external function.
                let name_str = self.interner.get(fun_name);

                if name_str == "send"
                  && let Some(recv_ty) = self
                    .ty_stack
                    .get(self.ty_stack.len().saturating_sub(2))
                    .copied()
                {
                  match self.ty_checker.kind_of(recv_ty) {
                    Ty::ChannelTx(_) => {
                      self.execute_channel_send(lparen_idx, rparen_idx);

                      return;
                    }
                    Ty::ChannelRx(_) => {
                      let span = self.tree.spans[fun_idx];

                      self.report(ErrorKind::InvalidMethodCall, span);

                      return;
                    }
                    _ => {}
                  }
                }

                if name_str == "recv"
                  && let Some(recv_ty) = self.ty_stack.last().copied()
                {
                  match self.ty_checker.kind_of(recv_ty) {
                    Ty::ChannelRx(_) => {
                      self.execute_channel_recv(lparen_idx, rparen_idx);

                      return;
                    }
                    Ty::ChannelTx(_) => {
                      let span = self.tree.spans[fun_idx];

                      self.report(ErrorKind::InvalidMethodCall, span);

                      return;
                    }
                    _ => {}
                  }
                }

                // `tx.close()` / `rx.close()` — closing
                // a channel wakes every parked sender
                // and receiver so they observe the
                // closed state. Either half can close;
                // the convention is usually the writer.
                if name_str == "close"
                  && let Some(recv_ty) = self.ty_stack.last().copied()
                  && matches!(
                    self.ty_checker.kind_of(recv_ty),
                    Ty::ChannelTx(_) | Ty::ChannelRx(_)
                  )
                {
                  self.execute_channel_close(lparen_idx, rparen_idx);

                  return;
                }

                // `t.cancelled()` / `t.cancel()` on a
                // `Task<T>` handle — the reader / writer
                // of the shared cancel flag. Mirrors the
                // channel-method shape above: pop the
                // receiver, emit the corresponding insn,
                // no runtime args beyond the handle.
                if (name_str == "cancelled" || name_str == "cancel")
                  && let Some(recv_ty) = self.ty_stack.last().copied()
                  && matches!(self.ty_checker.kind_of(recv_ty), Ty::Task(_))
                {
                  if name_str == "cancelled" {
                    self.execute_task_cancelled();
                  } else {
                    self.execute_task_cancel();
                  }

                  return;
                }

                // Dot-call: tree [recv, ., method, (, )].
                // Dot is at fun_idx - 1.
                let dot_idx = fun_idx - 1;
                let mangled = self.resolve_dot_call(dot_idx, fun_name);

                if mangled != fun_name {
                  self.execute_dot_method_call(
                    mangled, dot_idx, lparen_idx, rparen_idx,
                  );

                  return;
                }

                fun_name
              } else if lparen_idx >= 2
                && self.tree.nodes[lparen_idx - 1].token == Token::Dot
              {
                // Dot-call: tree [recv, method, ., (, )].
                // Dot is at lparen_idx - 1.
                let dot_idx = lparen_idx - 1;
                let mangled =
                  self.resolve_dot_call_with_receiver(dot_idx, fun_name);

                if mangled != fun_name {
                  self.execute_dot_method_call(
                    mangled, dot_idx, lparen_idx, rparen_idx,
                  );

                  return;
                }

                fun_name
              } else {
                fun_name
              };

              self.execute_call(call_name, lparen_idx, rparen_idx);
            }
          }
        } else if self.tree.nodes[fun_idx].token == Token::Dot && fun_idx >= 2 {
          // Postfix dot-call: `receiver method . ( )`
          // fun_idx is `.`, method is at fun_idx-1,
          // receiver before that.
          let method_idx = fun_idx;
          let method_name_idx = fun_idx - 1;

          if self.tree.nodes[method_name_idx].token == Token::Ident
            && let Some(NodeValue::Symbol(method_sym)) =
              self.node_value(method_name_idx)
          {
            // Array builtin methods.
            let ms = self.interner.get(method_sym).to_owned();

            // Receiver type lives one slot below the call's
            // arguments on `ty_stack`. `.map` / `.filter` /
            // `.any` / `.all` take one arg (the closure), so
            // `len - 2` is the receiver. `.fold` takes two
            // (`init`, closure) → `len - 3`. `.push` takes
            // one (value) → `len - 2`. `.pop` takes none →
            // `len - 1`. Compute the offset per method so
            // each branch sees the array, not the args.
            let recv_offset = match ms.as_str() {
              "pop" => 1,
              "fold" => 3,
              _ => 2,
            };

            if let Some(recv_ty) = self
              .ty_stack
              .get(self.ty_stack.len().saturating_sub(recv_offset))
              .copied()
              && matches!(self.ty_checker.kind_of(recv_ty), Ty::Array(_))
            {
              if ms == "push" {
                let owner = self
                  .dot_method_recv_ty
                  .get(&method_idx)
                  .and_then(|(_, sym)| *sym);

                self.execute_array_push(lparen_idx, rparen_idx, owner);

                return;
              }

              if ms == "pop" {
                self.execute_array_pop(lparen_idx, rparen_idx);

                return;
              }

              if ms == "remove" {
                let owner = self
                  .dot_method_recv_ty
                  .get(&method_idx)
                  .and_then(|(_, sym)| *sym);

                self.execute_array_remove(lparen_idx, rparen_idx, owner);

                return;
              }
            }

            // Channel built-in methods: `tx.send(value)` /
            // `rx.recv()`. Crossed calls (`rx.send()` /
            // `tx.recv()`) get a hard `InvalidMethodCall`
            // diagnostic instead of falling through
            // silently.
            if ms == "send"
              && let Some(recv_ty) = self
                .ty_stack
                .get(self.ty_stack.len().saturating_sub(2))
                .copied()
            {
              match self.ty_checker.kind_of(recv_ty) {
                Ty::ChannelTx(_) => {
                  self.execute_channel_send(lparen_idx, rparen_idx);

                  return;
                }
                Ty::ChannelRx(_) => {
                  let span = self.tree.spans[method_idx];

                  self.report(ErrorKind::InvalidMethodCall, span);

                  return;
                }
                _ => {}
              }
            }

            if ms == "recv"
              && let Some(recv_ty) = self.ty_stack.last().copied()
            {
              match self.ty_checker.kind_of(recv_ty) {
                Ty::ChannelRx(_) => {
                  self.execute_channel_recv(lparen_idx, rparen_idx);

                  return;
                }
                Ty::ChannelTx(_) => {
                  let span = self.tree.spans[method_idx];

                  self.report(ErrorKind::InvalidMethodCall, span);

                  return;
                }
                _ => {}
              }
            }

            // `t.cancelled()` / `t.cancel()` on a
            // `Task<T>` handle — the reader / writer of
            // the shared cancel flag. Postfix dot-call
            // shape `[recv, method, ., (, )]` hits this
            // branch (the receiver is still on the
            // stack; `execute_task_cancel*` pops it).
            if (ms == "cancelled" || ms == "cancel")
              && let Some(recv_ty) = self.ty_stack.last().copied()
              && matches!(self.ty_checker.kind_of(recv_ty), Ty::Task(_))
            {
              if ms == "cancelled" {
                self.execute_task_cancelled();
              } else {
                self.execute_task_cancel();
              }

              return;
            }

            let mangled = self.resolve_dot_call(method_idx, method_sym);

            if mangled != method_sym {
              self.execute_dot_method_call(
                mangled, method_idx, lparen_idx, rparen_idx,
              );
            }
          }
        }
      }
    }
  }

  /// Resolves a closure variable to its FunDef + capture count.
  /// Returns `(Some(func), capture_count)` if found, else `(None, 0)`.
  fn resolve_closure_call(&self, name: Symbol) -> (Option<FunDef>, u32) {
    let local = match self.lookup_local(name) {
      Some(l) => l,
      None => return (None, 0),
    };

    let idx = local.value_id.0 as usize;

    if idx >= self.values.kinds.len() {
      return (None, 0);
    }

    if !matches!(self.values.kinds[idx], Value::Closure) {
      return (None, 0);
    }

    let ci = self.values.indices[idx] as usize;
    let cv = &self.values.closures[ci];
    let maybe_fun = self.find_fun(cv.fun_name).cloned();

    match maybe_fun {
      Some(f) => {
        let cc = match f.kind {
          FunctionKind::Closure { capture_count } => capture_count,
          _ => 0,
        };

        (Some(f), cc)
      }
      None => (None, 0),
    }
  }

  /// Checks if the call has a single InterpString argument.
  fn is_single_interp_arg(&self, lparen_idx: usize, rparen_idx: usize) -> bool {
    // Single arg: exactly one non-comma token between parens.
    let arg_idx = lparen_idx + 1;

    arg_idx + 1 == rparen_idx
      && self.tree.nodes[arg_idx].token == Token::InterpString
  }

  /// Desugars `showln("{x}, {y}")` into a sequence of
  /// typed show() calls. Compile-time interpolation.
  ///
  /// Segments are pre-parsed by the tokenizer and stored
  /// in LiteralStore. The executor reads them and emits
  /// one show/showln Call per segment.
  fn execute_interp_call(
    &mut self,
    fun_name: Symbol,
    lparen_idx: usize,
    rparen_idx: usize,
  ) {
    let name_str = self.interner.get(fun_name);
    let wants_newline = name_str == "showln" || name_str == "eshowln";
    let is_stderr = name_str.starts_with('e');

    // Resolve the "show"/"eshow" symbol for intermediate
    // calls. Intern if not yet present.
    let base_name = if is_stderr { "eshow" } else { "show" };
    let show_sym = self.interner.intern(base_name);

    // Pop the already-pushed ConstString arg from stacks.
    self.value_stack.pop();
    self.ty_stack.pop();
    self.sir_values.pop();

    // Get pre-parsed segments from LiteralStore.
    // The tree node stores the index of the segment list.
    let arg_idx = lparen_idx + 1;

    let interp_id = match self.tree.value(arg_idx as u32) {
      Some(NodeValue::Literal(interp_id)) => interp_id,
      _ => return,
    };

    let segments = self.literals.interp_segs(interp_id);

    let unit_ty = self.ty_checker.unit_type();
    let str_ty = self.ty_checker.str_type();
    let n = segments.len();
    let span = self.tree.spans[rparen_idx];

    // Collect segments into a local vec to avoid borrow
    // issues with self.literals.
    let segments = segments.to_vec();

    for (si, seg) in segments.iter().enumerate() {
      let is_last = si == n - 1;

      let call_name = if is_last && wants_newline {
        fun_name
      } else {
        show_sym
      };

      match seg {
        InterpSegment::Literal(sym) => {
          let str_dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          let sir_val = self.sir.emit(Insn::ConstString {
            dst: str_dst,
            symbol: *sym,
            ty_id: str_ty,
          });

          let call_dst = ValueId(self.sir.next_value_id);
          self.sir.next_value_id += 1;

          self.sir.emit(Insn::Call {
            dst: call_dst,
            name: call_name,
            callee_pack: self.callee_pack_of(call_name),
            args: vec![sir_val],
            ty_id: unit_ty,
          });
        }
        InterpSegment::Variable(sym) => {
          // Resolve variable from scope.
          let local_info = self.lookup_local(*sym).map(|l| l.ty_id);

          if let Some(var_ty) = local_info {
            // Always emit a Load — the value may have
            // changed since init (e.g. after a for loop).
            // Use same src encoding as regular variable
            // references: 100 + symbol id.
            let dst = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            let sir_val = self.sir.emit(Insn::Load {
              dst,
              src: LoadSource::Local(*sym),
              ty_id: var_ty,
            });

            let call_dst = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            self.sir.emit(Insn::Call {
              dst: call_dst,
              name: call_name,
              callee_pack: self.callee_pack_of(call_name),
              args: vec![sir_val],
              ty_id: unit_ty,
            });
          } else {
            // Undefined variable in interpolation.
            self.report(ErrorKind::UndefinedVariable, span);
          }
        }
      }
    }
  }

  /// Emits `Insn::ChannelCreate` for a `channel()` or
  /// `channel(N)` built-in call, then a `TupleLiteral`
  /// wrapping the two handles so the surface destructure
  /// `imu (tx, rx) := channel()` reads them via the
  /// existing tuple path. `N` must be an integer literal.
  fn execute_channel_builtin(&mut self, lparen_idx: usize, rparen_idx: usize) {
    // Parse the capacity. Only raw `Token::Int` literals
    // between the parens are legal.
    let capacity = self
      .extract_literal_capacity(lparen_idx, rparen_idx)
      .unwrap_or(0);

    // The capacity is read from the literal token, not the
    // stack — so the value the main loop already evaluated for
    // the argument is vestigial. Drop it, or it leaks past the
    // call as a stray value.
    if lparen_idx + 1 < rparen_idx {
      self.value_stack.pop();
      self.ty_stack.pop();
      self.sir_values.pop();
    }

    // Element type is a fresh inference var; concrete T
    // flows in from the first `send` / `recv` unification.
    let elem_ty = self.ty_checker.fresh_var();
    // Tuple halves are typed distinctly — `(Tx<T>, Rx<T>)`
    // — so `.send()` is statically rejected on the rx
    // handle and vice versa. Runtime ABI is unchanged;
    // both halves still point at the same `ZoChan`.
    let tx_ty = self.ty_checker.channel_tx_type(elem_ty);
    let rx_ty = self.ty_checker.channel_rx_type(elem_ty);

    // Single chan handle — the runtime returns one
    // pointer; the `Tx`/`Rx` distinction is ty-level
    // only. Both tuple slots alias the same `dst`
    // ValueId, so register allocation tracks it once
    // and both halves share the storage.
    let chan = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let chan_sir = self.sir.emit(Insn::ChannelCreate {
      dst: chan,
      elem_ty,
      capacity,
    });

    // Pair the chan handle with itself into a
    // heterogeneous tuple — tx_ty / rx_ty give the
    // send / recv halves distinct statically-typed
    // field views over the same runtime pointer.
    let elem_tys = vec![tx_ty, rx_ty];
    let tuple_ty_id = self.ty_checker.ty_table.intern_tuple(elem_tys);
    let ty_id = self.ty_checker.intern_ty(Ty::Tuple(tuple_ty_id));
    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let sv = self.sir.emit(Insn::TupleLiteral {
      dst,
      elements: vec![chan_sir, chan_sir],
      ty_id,
    });

    let slot = self.values.store_runtime(0);

    self.value_stack.push(slot);
    self.ty_stack.push(ty_id);
    self.sir_values.push(sv);
  }

  /// The width in bits and the signedness of the integer type
  /// `ty_id`, when it is narrower than 64 bits. A 64-bit type
  /// holds every constant the compiler can represent.
  fn narrow_int_shape(&self, ty_id: TyId) -> Option<(u32, bool)> {
    let Ty::Int { signed, width } = self.ty_checker.resolve_ty(ty_id) else {
      return None;
    };

    let bits = match width {
      IntWidth::S8 | IntWidth::U8 => 8,
      IntWidth::S16 | IntWidth::U16 => 16,
      IntWidth::S32 | IntWidth::U32 => 32,
      IntWidth::S64 | IntWidth::U64 | IntWidth::Arch => return None,
    };

    Some((bits, signed))
  }

  /// Whether the constant `value` is a value of the integer type
  /// `ty_id`. A signed constant is held sign-extended to 64 bits.
  fn int_fits_ty(&self, value: u64, ty_id: TyId) -> bool {
    match self.narrow_int_shape(ty_id) {
      Some((bits, true)) => {
        let half = 1i64 << (bits - 1);

        (-half..half).contains(&(value as i64))
      }
      Some((bits, false)) => value < 1u64 << bits,
      None => true,
    }
  }

  /// Settle each doubtful constant that still does not fit its
  /// type. The backend holds a narrow integer extended to the
  /// register, and a constant outside its type would break that
  /// for every later operation.
  ///
  /// A hexadecimal, octal or binary literal spells the bits of
  /// its type, so `0xFFF5F5F5` is an `int` with its top bit set:
  /// it is rewritten sign-extended. Any other constant reports
  /// `IntegerOverflow`.
  fn settle_doubtful_int_consts(&mut self) {
    let doubtful = std::mem::take(&mut self.doubtful_int_consts);

    for vid in doubtful {
      let found = self.sir.definition(vid).filter(|&index| {
        matches!(self.sir.instructions[index], Insn::ConstInt { .. })
      });

      let Some(position) = found else {
        continue;
      };

      let Insn::ConstInt { value, ty_id, .. } = self.sir.instructions[position]
      else {
        continue;
      };

      if self.int_fits_ty(value, ty_id) {
        continue;
      }

      let bit_pattern = self
        .narrow_int_shape(ty_id)
        .filter(|(bits, _)| {
          self.radix_int_consts.contains(&vid) && value < 1u64 << bits
        })
        .map(|(bits, _)| value | !((1u64 << bits) - 1));

      match bit_pattern {
        Some(extended) => {
          if let Insn::ConstInt { value, .. } =
            &mut self.sir.instructions[position]
          {
            *value = extended;
          }
        }
        None => {
          self.report(ErrorKind::IntegerOverflow, self.sir.spans[position]);
        }
      }
    }
  }

  /// The integer literal `lit_idx` as a `u32`, for the positions
  /// that hold one: an array length, an enum discriminant, a
  /// channel capacity. A larger literal reports `IntegerOverflow`
  /// at the node `node_idx` and reads as 0. Truncating it would
  /// build a different, smaller value without a word.
  fn int_literal_as_u32(&mut self, lit_idx: u32, node_idx: usize) -> u32 {
    let raw = self.literals.int_literals[lit_idx as usize];

    match u32::try_from(raw) {
      Ok(value) => value,
      Err(_) => {
        let span = self.tree.spans[node_idx];

        self.report(ErrorKind::IntegerOverflow, span);

        0
      }
    }
  }

  /// Returns the integer-literal capacity for a `channel(N)`
  /// call, or `Some(0)` if the arg list is empty. Anything
  /// else — variable reference, binop, grouped expression —
  /// reports `ChannelCapacityNotLiteral` and falls back to
  /// `0` so downstream emission still produces SIR.
  fn extract_literal_capacity(
    &mut self,
    lparen_idx: usize,
    rparen_idx: usize,
  ) -> Option<u32> {
    // Empty arg list `channel()` — unbuffered.
    if lparen_idx + 1 >= rparen_idx {
      return Some(0);
    }

    // Exactly one node between parens, and that node must
    // be a `Token::Int`. Anything else is illegal in MVP.
    if lparen_idx + 2 == rparen_idx
      && self.tree.nodes[lparen_idx + 1].token == Token::Int
      && let Some(NodeValue::Literal(lit_idx)) = self.node_value(lparen_idx + 1)
    {
      return Some(self.int_literal_as_u32(lit_idx, lparen_idx + 1));
    }

    let span = self.tree.spans[lparen_idx + 1];

    self.report(ErrorKind::ChannelCapacityNotLiteral, span);

    Some(0)
  }

  /// Executes a function call.
  fn execute_call(
    &mut self,
    fun_name: Symbol,
    lparen_idx: usize,
    rparen_idx: usize,
  ) {
    // Interpolation desugaring: showln("{x}, {y}") →
    // show(x) + show(", ") + showln(y)
    let name_str = self.interner.get(fun_name);

    if matches!(name_str, "show" | "showln" | "eshow" | "eshowln")
      && self.is_single_interp_arg(lparen_idx, rparen_idx)
    {
      self.execute_interp_call(fun_name, lparen_idx, rparen_idx);

      return;
    }

    // Built-in `channel()` / `channel(N)`. Recognized
    // here — before normal function lookup — because
    // `channel` is a compiler intrinsic that emits
    // `Insn::ChannelCreate` directly rather than being
    // defined as a user function.
    if name_str == "channel" {
      self.execute_channel_builtin(lparen_idx, rparen_idx);

      return;
    }

    // Drain the one-shot pack hint left by the
    // qualified-call resolution (`alpha::process()`).
    // When set, prefer the pack-keyed table so two
    // modules with the same bare name stay
    // disambiguated; otherwise fall back to the
    // last-write-wins bare index every intra-module /
    // FFI / preload call already uses.
    let callee_pack_hint = self.pending_callee_pack.take();
    let fun_def = if let Some(pack) = callee_pack_hint {
      self
        .find_fun_in_pack(pack, fun_name)
        .or_else(|| self.find_fun(fun_name))
        .cloned()
    } else {
      self.find_fun(fun_name).cloned()
    };
    let (func, capture_count) = if let Some(func) = fun_def {
      let cc = match func.kind {
        FunctionKind::Closure { capture_count } => capture_count,
        _ => 0,
      };

      (Some(func), cc)
    } else {
      // Check if fun_name is a local holding a closure value.
      self.resolve_closure_call(fun_name)
    };

    // A CAPTURING closure is a first-class boxed value (env-last
    // ABI). Its captures live in the env box, not in prepended
    // params, so route the call through the box pointer
    // (`CallIndirect`) instead of the obsolete capture-prepend
    // path below. The local holds the box; the `Fn` signature
    // gives the user-param arity.
    if capture_count > 0 {
      let fn_sig = self.lookup_local(fun_name).and_then(|l| {
        match self.ty_checker.resolve_ty(l.ty_id) {
          Ty::Fun(fid) => self.ty_checker.ty_table.fun(&fid).map(|ft| {
            (
              self.ty_checker.ty_table.fun_params(ft).to_vec(),
              ft.return_ty,
            )
          }),
          _ => None,
        }
      });

      if let Some((param_tys, return_ty)) = fn_sig {
        let arg_count = self.count_call_args(lparen_idx, rparen_idx);

        self.execute_indirect_call(IndirectCall {
          callee: IndirectCallee::Local(fun_name),
          arg_count,
          param_tys,
          return_ty,
          lparen_idx,
          rparen_idx,
        });

        return;
      }
    }

    if let Some(func) = func {
      // Count arguments by commas at depth 0; a trailing
      // comma closes the last arg rather than adding one.
      let arg_count = self.count_call_args(lparen_idx, rparen_idx);

      // Type check: correct number of arguments.
      // For closures, user args = total params - capture_count.
      let expected_args = func.params.len() - capture_count as usize;

      if func.kind != FunctionKind::Intrinsic && arg_count != expected_args {
        let span = self.tree.spans[rparen_idx];

        let error = Error::with_file(
          ErrorKind::ArgumentCountMismatch,
          span,
          self.current_file_id,
        );

        report_error_with_detail(
          error,
          Detail::ArgCount {
            callee: self.interner.get(func.name).into(),
            expected: expected_args as u16,
            given: arg_count as u16,
            signature: self.render_signature(&func).into(),
          },
        );

        return;
      }

      // Pop user arguments from stack (they're in reverse order).
      let mut args = Vec::with_capacity(arg_count);
      let mut arg_types = Vec::with_capacity(arg_count);
      let mut arg_sirs = Vec::with_capacity(arg_count);

      for _ in 0..arg_count {
        if let (Some(val), Some(ty)) =
          (self.value_stack.pop(), self.ty_stack.pop())
        {
          args.push(val);
          arg_types.push(ty);

          if let Some(sir) = self.sir_values.pop() {
            arg_sirs.push(sir);
          }
        }
      }

      // Arguments were in reverse order, fix that.
      args.reverse();
      arg_types.reverse();
      arg_sirs.reverse();

      // An FFI declaration is a C-ABI boundary (registered as an
      // `Intrinsic` `FunDef`). A `Fn` value handed to one is
      // forced to a bare function pointer, so:
      //   - a `Fn`-typed parameter forwarded here taints its
      //     `(function, index)` — every call site of that wrapper
      //     (e.g. `Pool::run` feeding `zo_pool_spawn`) then
      //     rejects capturing closures;
      //   - a directly-passed capturing closure is rejected now.
      // A free function has no receiver, so arg `i` binds
      // `func.params[i]`.
      let callee_is_ffi = matches!(func.kind, FunctionKind::Intrinsic);

      for (i, arg) in args.iter().enumerate() {
        // An imported origin (`fun_at_mut` → `None`) already
        // carries its taint in the exported mask — its defining
        // module executed this same body; only own records
        // learn here.
        if callee_is_ffi
          && let Some(&(origin_fn, origin_idx)) =
            self.fn_typed_param_loads.get(arg)
          && let Some(idx) = self.fun_by_name.get(origin_fn)
          && let Some(fd) = self.fun_at_mut(idx)
        {
          fd.bare_fn_param_mask |= 1u64 << origin_idx;
        }

        let bare = func.bare_fn_param_mask & (1u64 << i) != 0;
        let rejected =
          (callee_is_ffi || bare) && self.is_capturing_closure(*arg);

        if rejected {
          self.report_capturing_closure_arg(i, lparen_idx);
        }
      }

      // For closures, prepend capture values before user args.
      // By-copy: use the SIR values stored at closure
      // creation time, not a fresh Load (which would read
      // the current/mutated value — by-reference).
      if capture_count > 0 {
        let mut full_sirs =
          Vec::with_capacity(capture_count as usize + arg_sirs.len());

        // Look up the ClosureValue for stored capture SIR.
        let closure_captures = self
          .lookup_local(fun_name)
          .and_then(|l| {
            let vi = l.value_id.0 as usize;

            if vi < self.values.kinds.len()
              && matches!(self.values.kinds[vi], Value::Closure)
            {
              let ci = self.values.indices[vi] as usize;

              Some(self.values.closures[ci].captures.clone())
            } else {
              None
            }
          })
          .unwrap_or_default();

        for (i, &(cap_name, cap_ty)) in
          func.params.iter().enumerate().take(capture_count as usize)
        {
          // Use stored SIR value if available (by-copy).
          // Fall back to Load (by-reference) if not stored.
          let sv = closure_captures
            .get(i)
            .filter(|c| c.sir_value.0 != u32::MAX)
            .map(|c| c.sir_value)
            .unwrap_or_else(|| {
              let dst = ValueId(self.sir.next_value_id);

              self.sir.next_value_id += 1;

              self.sir.emit(Insn::Load {
                dst,
                src: LoadSource::Local(cap_name),
                ty_id: cap_ty,
              })
            });

          full_sirs.push(sv);
        }

        full_sirs.extend_from_slice(&arg_sirs);

        arg_sirs = full_sirs;
      }

      // For generic functions, create fresh inference vars
      // at each call site so different calls can use
      // different types.
      let mut return_ty = func.return_ty;
      let mut param_types: Vec<TyId> =
        func.params.iter().map(|(_, ty)| *ty).collect();

      let mut subs: Vec<(TyId, TyId)> = Vec::new();

      if !func.type_params.is_empty() {
        // Build substitution: old var → fresh var.
        subs = func
          .type_params
          .iter()
          .map(|old| (*old, self.ty_checker.fresh_var()))
          .collect();

        // Substitute in param types.
        for pty in param_types.iter_mut() {
          for (old, new) in &subs {
            if *pty == *old {
              *pty = *new;
            }
          }
        }

        // Substitute in return type.
        for (old, new) in &subs {
          if return_ty == *old {
            return_ty = *new;
          }
        }
      }

      // Type check user arguments against user parameter types.
      // Skip captures (first capture_count params).
      if func.kind != FunctionKind::Intrinsic {
        let capture_count = capture_count as usize;
        let user_param_count = param_types.len().saturating_sub(capture_count);
        let arg_check_count = user_param_count.min(arg_types.len());

        // F32 → F64 widening at the call boundary: same
        // policy as binop / assignment. Rewrite the arg's
        // SIR slot to the Cast'd value, update the per-arg
        // ty, then strict-`unify` so any remaining
        // mismatch (incompatible widths in the other
        // direction, non-float kinds) still surfaces.
        // Narrowing stays explicit (`expr as f32`).
        // Index-based loop avoids overlapping immutable /
        // mutable borrows of `arg_types` / `param_types`.
        for i in 0..arg_check_count {
          let param_ty = param_types[capture_count + i];
          let sir_slot = capture_count + i;

          if sir_slot < arg_sirs.len() {
            let (new_sir, new_ty) = self.try_widen_f32_to_f64(
              arg_sirs[sir_slot],
              arg_types[i],
              param_ty,
            );

            arg_sirs[sir_slot] = new_sir;
            arg_types[i] = new_ty;
          }

          let span = self.tree.spans[lparen_idx + 1 + i * 2];

          // Dyn coercion at the call boundary: when the
          // callee expects `any <Abstract>` and the
          // caller's arg is a concrete nominal type with
          // a matching `apply Abstract for ConcreteType`
          // impl, materialise a `CoerceToDyn` so the SIR
          // slot carries a fat pointer downstream. Mirror
          // shape to the F32→F64 widen above: rewrite
          // `arg_sirs[slot]` + `arg_types[i]` in place so
          // the subsequent `unify` sees matching `Ty::Dyn`
          // types. If the bound is unsatisfied, raise
          // `BoundNotSatisfied` at the call span and bail
          // — `unify` would otherwise emit a less precise
          // `TypeMismatch`.
          if let Ty::Dyn(abs_sym) = self.ty_checker.kind_of(param_ty)
            && sir_slot < arg_sirs.len()
          {
            let resolved_arg = self.ty_checker.resolve_id(arg_types[i]);
            let concrete_name = match self.ty_checker.kind_of(resolved_arg) {
              Ty::Struct(sid) => {
                self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
              }
              Ty::Enum(eid) => {
                self.ty_checker.ty_table.enum_ty(eid).map(|e| e.name)
              }
              kind => Self::primitive_ty_name_str(&kind)
                .map(|s| self.interner.intern(s)),
            };

            if let Some(concrete) = concrete_name {
              if self.abstract_impls.contains_key(&(abs_sym, concrete)) {
                let dst = ValueId(self.sir.next_value_id);
                self.sir.next_value_id += 1;
                let coerce_sv = self.sir.emit(Insn::CoerceToDyn {
                  dst,
                  src: arg_sirs[sir_slot],
                  abstract_name: abs_sym,
                  concrete_ty: resolved_arg,
                });

                arg_sirs[sir_slot] = coerce_sv;
                arg_types[i] = param_ty;
              } else {
                self.report_secondary(
                  ErrorKind::BoundNotSatisfied,
                  span,
                  func.span,
                );
                return;
              }
            }
          }

          if self
            .ty_checker
            .unify_silent(param_ty, arg_types[i])
            .is_none()
          {
            // Argument type doesn't match the parameter. Point
            // at the argument value, name both types, and
            // remind the caller of the signature.
            let arg_span = self
              .span_of_value(arg_sirs[capture_count + i])
              .unwrap_or(span);

            let error = Error::with_file(
              ErrorKind::TypeMismatch,
              arg_span,
              self.current_file_id,
            );

            report_error_with_detail(
              error,
              Detail::ArgType {
                callee: self.interner.get(func.name).into(),
                found: self.ty_display_name(arg_types[i]).into(),
                expected: self.ty_display_name(param_ty).into(),
                signature: self.render_signature(&func).into(),
              },
            );

            return;
          }
        }
      }

      // Resolve return type after unification.
      let resolved_ret = self.ty_checker.resolve_id(return_ty);

      // For generic functions, mangle the call name with
      // resolved types so each instantiation gets its own
      // function copy (monomorphization).
      let call_name = if func.type_params.is_empty() {
        func.name
      } else {
        self.register_mono_instantiation(
          func.name,
          &func,
          &subs,
          None,
          MethodReceiver {
            apply_ctx: None,
            field_tys: Vec::new(),
          },
          self.tree.spans[lparen_idx],
        )
      };

      // Closure param monomorphization: when a closure is
      // passed to a Fn-typed parameter, create a specialized
      // copy of the function where `Call { name: param }` is
      // replaced with the concrete closure function name.
      // This enables direct BL without indirect dispatch.
      let call_name = {
        // Build substitution: param_name → closure_fun_name.
        let mut closure_subs: Vec<(Symbol, Symbol)> = Vec::new();

        for (i, arg_val) in args.iter().enumerate() {
          let vi = arg_val.0 as usize;

          if vi < self.values.kinds.len()
            && matches!(self.values.kinds[vi], Value::Closure)
          {
            let ci = self.values.indices[vi] as usize;
            let cv = &self.values.closures[ci];
            let param_name =
              func.params.get(capture_count as usize + i).map(|(n, _)| *n);

            if let Some(name) = param_name {
              closure_subs.push((name, cv.fun_name));
            }
          }
        }

        if !closure_subs.is_empty() {
          // Mangle name with closure identifiers.
          let base = self.interner.get(call_name).to_owned();
          let mut mangled = base;

          for (_, closure_name) in &closure_subs {
            mangled = format!("{mangled}__cl{}", closure_name.as_u32());
          }

          let mono_sym = self.interner.intern(&mangled);

          // Register monomorphized FunDef if not already.
          if !self.has_fun(mono_sym) {
            let mut mono_def = func.clone();

            mono_def.name = mono_sym;

            // Replace Fn-typed params with the concrete
            // closure's params (keeping captures out).
            for (param_name, closure_fn) in &closure_subs {
              for p in mono_def.params.iter_mut() {
                if p.0 == *param_name {
                  // Change the param name to the closure
                  // function name so resolve_closure_call
                  // or direct lookup works.
                  p.0 = *closure_fn;
                }
              }
            }

            self.push_fun(mono_def);

            // Queue a re-execution request with closure
            // substitutions — the instantiation pass binds
            // each `param_sym` to a `Value::Closure`
            // pointing at the concrete `closure_fn_sym`
            // before the body runs, so emitted Calls name
            // the concrete closure directly (no post-hoc
            // Call-name rewrite). No type substitutions
            // here — closure-param mono is orthogonal to
            // generic-type mono.
            self.pending_instantiations.push(Instantiation {
              mangled: mono_sym,
              generic: call_name,
              concretes: Vec::new(),
              closure_subs: closure_subs.clone(),
              apply_ctx: None,
              self_field_tys: Vec::new(),
            });
          }

          mono_sym
        } else {
          call_name
        }
      };

      // Template pretty-print: when showln/show is called
      // with a template argument, replace with a ConstString.
      let call_name_str = self.interner.get(call_name);

      if matches!(call_name_str, "showln" | "show" | "eshowln" | "eshow")
        && args.len() == 1
      {
        // Template pretty-print: trace the SIR Load arg
        // back to its local, check if it's a template, and
        // if so find the Template instruction and format it.
        if let Some(text) = self.resolve_template_text(arg_sirs.first()) {
          let sym = self.interner.intern(&text);
          let str_ty = self.ty_checker.str_type();

          // Use a fresh SIR value id that doesn't collide
          // with template ids (which use value storage
          // indices in a separate numbering space).
          let fresh_id =
            self.sir.next_value_id.max(self.values.kinds.len() as u32);

          let str_dst = ValueId(fresh_id);
          self.sir.next_value_id = fresh_id + 1;

          let str_sir = self.sir.emit(Insn::ConstString {
            dst: str_dst,
            symbol: sym,
            ty_id: str_ty,
          });

          arg_sirs = vec![str_sir];
        }
      }

      // Show abstract dispatch: when showln/show is called
      // with a struct arg that implements Show, insert a
      // Call to Type::show(arg) and use the returned string
      // as the showln argument.
      let call_name_str2 = self.interner.get(call_name);

      if matches!(call_name_str2, "showln" | "show" | "eshowln" | "eshow")
        && arg_types.len() == 1
      {
        let arg_ty = arg_types[0];
        let resolved = self.ty_checker.kind_of(arg_ty);

        let type_name = match resolved {
          Ty::Struct(sid) => {
            self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
          }
          _ => None,
        };

        if let Some(tname) = type_name {
          let show_sym = self.interner.intern("Show");

          if self.abstract_impls.contains_key(&(show_sym, tname)) {
            let ts = self.interner.get(tname).to_owned();
            let mangled = format!("{ts}::show");
            let show_fn = self.interner.intern(&mangled);

            if self.has_fun(show_fn) {
              let show_dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              let show_result = self.sir.emit(Insn::Call {
                dst: show_dst,
                name: show_fn,
                callee_pack: self.callee_pack_of(show_fn),
                args: arg_sirs.clone(),
                ty_id: self.ty_checker.str_type(),
              });

              arg_sirs = vec![show_result];
            }
          }
        }
      }

      // Per-call generic args for collection constructors —
      // prepend type-derived `ConstInt`s to `arg_sirs` so
      // codegen handlers (`emit_map_new`, `emit_set_new`,
      // `emit_vec_new`) read `key_kind` / `key_sz` / `val_sz`
      // (or `elem_kind` / `elem_sz`) at call-site emit time
      // instead of hardcoding. The args come from the
      // binding annotation parsed at `begin_decl` —
      // `decl_annotation_args[m] = [Ty::Str, Ty::Int]` for
      // `imu m: HashMap<str, int> = HashMap::new()`.
      let collection_kind: Option<&'static str> =
        match self.interner.get(call_name) {
          "HashMap::new" => Some("HashMap::new"),
          "HashSet::new" => Some("HashSet::new"),
          "Vec::new" => Some("Vec::new"),
          _ => None,
        };

      if let Some(kind) = collection_kind {
        // The element type comes from the binding annotation,
        // keyed by the target variable. A declaration carries the
        // target in `pending_decl`; a bare reassignment
        // (`v = Vec::new()`) carries it in `pending_assign`.
        // Without the fall-through the reassigned vec defaults to
        // a one-word element, so a struct element loses every
        // field past the first.
        let target = self
          .pending_decl
          .as_ref()
          .map(|decl| decl.name)
          .or_else(|| self.pending_assign.as_ref().map(|(name, _)| *name));

        let decl_args = target.and_then(|name| {
          self.decl_annotation_args.get(&name.as_u32()).cloned()
        });

        let prepend_args =
          self.collection_new_type_args(kind, decl_args.as_deref());

        if !prepend_args.is_empty() {
          let mut prepended: Vec<ValueId> =
            Vec::with_capacity(prepend_args.len());
          let int_ty = self.ty_checker.int_type();

          for value in prepend_args {
            let dst_id = ValueId(self.sir.next_value_id);
            self.sir.next_value_id += 1;

            let sir_id = self.sir.emit(Insn::ConstInt {
              dst: dst_id,
              value,
              ty_id: int_ty,
            });

            prepended.push(sir_id);
          }

          prepended.extend(arg_sirs);
          arg_sirs = prepended;
        }

        // Surface `HashMap<K, V>` as a `MapTyDef` so codegen
        // can route `showln(m)` through `_zo_map_show` with
        // the right per-side `MapFmt`. Without this, codegen
        // falls through to the integer pretty-printer and
        // leaks the `*mut ZoMap` pointer.
        if kind == "HashMap::new"
          && let Some(args) = decl_args.as_deref()
          && let [k, v] = args
        {
          let key_fmt = self.map_fmt_for_ty(*k);
          let val_fmt = self.map_fmt_for_ty(*v);

          self.sir.emit(Insn::MapTyDef {
            map_ty: resolved_ret,
            key_fmt,
            val_fmt,
          });
        }

        // Same shape for `Vec<$T>` and `HashSet<$K>` — the
        // pretty-printer needs the per-call-site element /
        // key kind to dispatch through the matching runtime
        // helper instead of falling through to the struct
        // walker (which would print `Vec { ptr: <int> }`).
        if kind == "Vec::new"
          && let Some(args) = decl_args.as_deref()
          && let [t] = args
        {
          let elem_fmt = self.map_fmt_for_ty(*t);

          self.sir.emit(Insn::VecTyDef {
            vec_ty: resolved_ret,
            elem_fmt,
          });
        }

        if kind == "HashSet::new"
          && let Some(args) = decl_args.as_deref()
          && let [k] = args
        {
          let key_fmt = self.map_fmt_for_ty(*k);

          self.sir.emit(Insn::SetTyDef {
            set_ty: resolved_ret,
            key_fmt,
          });
        }
      }

      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      // `spawn callee(args)` redirect — if the pending spawn's
      // RParen matches this call's RParen, emit `TaskSpawn`
      // instead of `Call` and wrap the handle in `Ty::Task`.
      // The call's own arg/type resolution has already run
      // above; we only swap the emission tail.
      // Extract the pending-spawn kind if its rparen
      // matches this call's rparen. `Some(kind)` means
      // redirect `Call` → `TaskSpawn` with that kind;
      // `None` means emit the normal `Call`.
      let spawned = match self.pending_spawn {
        Some((spawn_idx, rp, kind)) if rp == rparen_idx => {
          Some((spawn_idx, kind))
        }
        _ => None,
      };

      let result_sir = if let Some((spawn_idx, kind)) = spawned {
        self.pending_spawn = None;

        // A spawned callee starts with its arguments already in
        // the argument registers. A ninth parameter is read from
        // the caller's stack frame, and a task has no caller.
        if arg_sirs.len() > SPAWN_REGISTER_ARGS {
          self.report(
            ErrorKind::SpawnTooManyArguments,
            self.tree.spans[spawn_idx],
          );
        }

        let task_ty = self.ty_checker.task_type(resolved_ret);

        let sir = self.sir.emit(Insn::TaskSpawn {
          dst,
          callee: call_name,
          callee_pack: func.owning_pack,
          args: arg_sirs,
          ty_id: task_ty,
          kind,
        });

        let result_val = self.values.store_runtime(0);

        self.value_stack.push(result_val);
        self.ty_stack.push(task_ty);
        self.sir_values.push(sir);

        sir
      } else {
        let sir = self.sir.emit(Insn::Call {
          dst,
          name: call_name,
          callee_pack: func.owning_pack,
          args: arg_sirs,
          ty_id: resolved_ret,
        });

        // Push return value.
        if resolved_ret != self.ty_checker.unit_type() {
          let result_val = self.values.store_runtime(0);

          self.value_stack.push(result_val);
          self.ty_stack.push(resolved_ret);
          self.sir_values.push(sir);
        }

        sir
      };

      // Suppress the unused-variable warning when the
      // spawn path returns early; in the normal call path
      // `result_sir` is inherited by the ext-type args
      // logic below.
      let _ = result_sir;

      // For ext functions with parameterized return types,
      // stash the type args so the match handler can use
      // them for binding types instead of the enum's
      // unresolved generic field vars.
      if !func.return_type_args.is_empty() {
        // Store under the variable name (if pending decl)
        // AND under the enum type name for match lookup.
        if let Some(ref decl) = self.pending_decl {
          self
            .var_return_type_args
            .insert(decl.name.as_u32(), func.return_type_args.clone());
        }

        // Also store under the return type's enum name
        // so `match` can find it when scrutinee_sym is None.
        if let Ty::Enum(eid) = self.ty_checker.kind_of(func.return_ty)
          && let Some(et) = self.ty_checker.ty_table.enum_ty(eid)
        {
          self
            .var_return_type_args
            .insert(et.name.as_u32(), func.return_type_args.clone());
        }
      }
    } else {
      // Function not found in definitions - might be external/builtin
      // Count arguments between LParen and RParen
      let mut arg_count = 0;
      let mut idx = lparen_idx + 1;

      while idx < rparen_idx {
        let token = &self.tree.nodes[idx].token;

        match token {
          Token::Comma => {}
          Token::LParen | Token::RParen => {
            // Skip nested parens
            let mut depth = 1;

            if *token == Token::LParen {
              idx += 1;

              while idx < rparen_idx && depth > 0 {
                match self.tree.nodes[idx].token {
                  Token::LParen => depth += 1,
                  Token::RParen => depth -= 1,
                  _ => {}
                }

                idx += 1;
              }

              continue;
            }
          }
          _ => {
            // This is an argument
            arg_count += 1;
          }
        }

        idx += 1;
      }

      // A local whose resolved type is `Fn(...)` holds a
      // function-pointer value, not a function symbol. The
      // call must branch through the pointer (`CallIndirect`)
      // — naming the local as a `Call` target resolves to a
      // bogus symbol at link time. Detected before popping so
      // the arg types are retained for the signature check.
      let fn_sig = self.lookup_local(fun_name).and_then(|l| {
        match self.ty_checker.resolve_ty(l.ty_id) {
          Ty::Fun(fid) => self.ty_checker.ty_table.fun(&fid).map(|ft| {
            (
              self.ty_checker.ty_table.fun_params(ft).to_vec(),
              ft.return_ty,
            )
          }),
          _ => None,
        }
      });

      if let Some((param_tys, return_ty)) = fn_sig {
        self.execute_indirect_call(IndirectCall {
          callee: IndirectCallee::Local(fun_name),
          arg_count,
          param_tys,
          return_ty,
          lparen_idx,
          rparen_idx,
        });

        return;
      }

      // Genuine external / builtin / undefined name: pop the
      // args (values + types discarded — the callee is opaque)
      // and emit a direct `Call` to the symbol.
      let mut arg_sirs = Vec::with_capacity(arg_count);

      for _ in 0..arg_count {
        self.value_stack.pop();
        self.ty_stack.pop();

        if let Some(sir) = self.sir_values.pop() {
          arg_sirs.push(sir);
        }
      }

      arg_sirs.reverse();

      let return_ty = self.ty_checker.unit_type();

      let dst = ValueId(self.sir.next_value_id);
      self.sir.next_value_id += 1;

      let result_sir = self.sir.emit(Insn::Call {
        dst,
        name: fun_name,
        callee_pack: self.callee_pack_of(fun_name),
        args: arg_sirs,
        ty_id: return_ty,
      });

      // Push return value if non-unit.
      if return_ty != self.ty_checker.unit_type() {
        let result_val = self.values.store_runtime(0);

        self.value_stack.push(result_val);
        self.ty_stack.push(return_ty);
        self.sir_values.push(result_sir);
      }
    }
  }

  /// Emit an indirect call through a `Fn`-typed local — the
  /// local holds a code pointer (from `FnAddr` or a returned
  /// function value), so the call branches through the value
  /// (`Insn::CallIndirect`) instead of naming a symbol.
  ///
  /// Pops and type-checks the call args against the `Fn`
  /// signature, loads the local to materialize the callee
  /// pointer as an SSA value, then pushes the result.
  fn execute_indirect_call(&mut self, call: IndirectCall) {
    let IndirectCall {
      callee,
      arg_count,
      param_tys,
      return_ty,
      lparen_idx,
      rparen_idx,
    } = call;

    let callee_name = match callee {
      IndirectCallee::Local(name) => self.interner.get(name).to_string(),
      IndirectCallee::Value => {
        self.render_fn_ty_signature(&param_tys, return_ty)
      }
    };

    // Arg-count check mirrors the direct-call path.
    if arg_count != param_tys.len() {
      let span = self.tree.spans[rparen_idx];

      let error = Error::with_file(
        ErrorKind::ArgumentCountMismatch,
        span,
        self.current_file_id,
      );

      report_error_with_detail(
        error,
        Detail::ArgCount {
          callee: callee_name.as_str().into(),
          expected: param_tys.len() as u16,
          given: arg_count as u16,
          signature: self.render_fn_ty_signature(&param_tys, return_ty).into(),
        },
      );

      return;
    }

    // Pop args (in reverse order) retaining their types so
    // they can be checked against the `Fn` param types.
    let mut arg_sirs = Vec::with_capacity(arg_count);
    let mut arg_types = Vec::with_capacity(arg_count);

    for _ in 0..arg_count {
      let ty = self.ty_stack.pop();
      self.value_stack.pop();
      let sir = self.sir_values.pop();

      if let (Some(ty), Some(sir)) = (ty, sir) {
        arg_types.push(ty);
        arg_sirs.push(sir);
      }
    }

    arg_sirs.reverse();
    arg_types.reverse();

    // Type-check each arg against the matching param type.
    for (i, param_ty) in param_tys.iter().enumerate() {
      let Some(&arg_ty) = arg_types.get(i) else {
        continue;
      };

      if self.ty_checker.unify_silent(*param_ty, arg_ty).is_none() {
        let arg_span = arg_sirs
          .get(i)
          .and_then(|sir| self.span_of_value(*sir))
          .unwrap_or_else(|| self.tree.spans[lparen_idx + 1 + i * 2]);

        let error = Error::with_file(
          ErrorKind::TypeMismatch,
          arg_span,
          self.current_file_id,
        );

        report_error_with_detail(
          error,
          Detail::ArgType {
            callee: callee_name.as_str().into(),
            found: self.ty_display_name(arg_ty).into(),
            expected: self.ty_display_name(*param_ty).into(),
            signature: self
              .render_fn_ty_signature(&param_tys, return_ty)
              .into(),
          },
        );

        return;
      }
    }

    let resolved_ret = self.ty_checker.resolve_id(return_ty);

    let callee = match callee {
      IndirectCallee::Local(name) => self.emit_callee_load(name, return_ty),
      IndirectCallee::Value => {
        self.value_stack.pop();
        self.ty_stack.pop();

        match self.sir_values.pop() {
          Some(callee) => callee,
          None => return,
        }
      }
    };

    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    let result_sir = self.sir.emit(Insn::CallIndirect {
      dst,
      callee,
      args: arg_sirs,
      ty_id: resolved_ret,
    });

    if resolved_ret != self.ty_checker.unit_type() {
      let result_val = self.values.store_runtime(0);

      self.value_stack.push(result_val);
      self.ty_stack.push(resolved_ret);
      self.sir_values.push(result_sir);
    }
  }

  /// Loads the code pointer held by the local `name`, the same
  /// `Load` every other read of a local emits.
  fn emit_callee_load(&mut self, name: Symbol, fallback_ty: TyId) -> ValueId {
    let dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let ty_id = self
      .lookup_local(name)
      .map(|l| l.ty_id)
      .unwrap_or(fallback_ty);

    // A closure may call a closure it captured: that callee lives
    // in the environment box.
    let src = match self.active_closure_captures.get(&name) {
      Some(&capture_idx) => LoadSource::Capture(capture_idx),
      None => LoadSource::Local(name),
    };

    self.sir.emit(Insn::Load { dst, src, ty_id })
  }

  /// The `Fn` signature of the value an opening paren calls, when
  /// the paren follows a closing paren and the value that paren
  /// left on the stack is a function: `pick()(5)`, `(f)(5)`.
  ///
  /// Operators come after their operands in the tree, so
  /// `f(a) * (b)` also puts `)` next to `(`. The type tells the
  /// two apart: no operator takes a function as its left operand.
  fn value_callee_signature(
    &self,
    lparen_idx: usize,
  ) -> Option<(Vec<TyId>, TyId)> {
    if lparen_idx == 0
      || self.tree.nodes[lparen_idx - 1].token != Token::RParen
      || self.sir_values.is_empty()
    {
      return None;
    }

    let Ty::Fun(fun_id) = self.ty_checker.resolve_ty(*self.ty_stack.last()?)
    else {
      return None;
    };

    let fun_ty = self.ty_checker.ty_table.fun(&fun_id)?;

    Some((
      self.ty_checker.ty_table.fun_params(fun_ty).to_vec(),
      fun_ty.return_ty,
    ))
  }

  /// Removes and returns the open value call that the closing paren
  /// at `rparen_idx` ends, if it ends one.
  fn take_value_call(&mut self, rparen_idx: usize) -> Option<ValueCall> {
    let lparen_idx = self.value_calls.last()?.lparen_idx;

    if self.find_matching_lparen(rparen_idx) != Some(lparen_idx) {
      return None;
    }

    self.value_calls.pop()
  }

  /// Executes a modified check call: check@op(lhs, rhs).
  /// Desugars to: BinOp(lhs, op, rhs) -> Call("check", [bool]).
  fn execute_check_modifier(
    &mut self,
    fun_name: Symbol,
    modifier: Symbol,
    lparen_idx: usize,
    rparen_idx: usize,
  ) {
    let base_name = self.interner.get(fun_name);

    if base_name != "check" {
      // Only check supports modifiers for now.
      self.execute_call(fun_name, lparen_idx, rparen_idx);

      return;
    }

    let mod_name = self.interner.get(modifier);

    let op = match mod_name {
      "lt" => zo_sir::BinOp::Lt,
      "le" => zo_sir::BinOp::Lte,
      "gt" => zo_sir::BinOp::Gt,
      "ge" => zo_sir::BinOp::Gte,
      "eq" => zo_sir::BinOp::Eq,
      "ne" => zo_sir::BinOp::Neq,
      _ => {
        let span = self.tree.spans[rparen_idx];

        self.report(ErrorKind::UnexpectedToken, span);

        return;
      }
    };

    // Pop 2 arguments from stack (reversed order).
    let (rhs_val, rhs_ty, rhs_sir) = match (
      self.value_stack.pop(),
      self.ty_stack.pop(),
      self.sir_values.pop(),
    ) {
      (Some(v), Some(t), Some(s)) => (v, t, s),
      _ => return,
    };

    let (_lhs, lhs_ty, lhs_sir) = match (
      self.value_stack.pop(),
      self.ty_stack.pop(),
      self.sir_values.pop(),
    ) {
      (Some(v), Some(t), Some(s)) => (v, t, s),
      _ => {
        // Restore rhs if lhs pop failed.
        self.value_stack.push(rhs_val);
        self.ty_stack.push(rhs_ty);
        self.sir_values.push(rhs_sir);

        return;
      }
    };

    // If lhs is a template, resolve to string for comparison.
    let (lhs_ty, lhs_sir) = if let Some(text) =
      self.resolve_template_text(Some(&lhs_sir))
    {
      let sym = self.interner.intern(&text);
      let str_ty = self.ty_checker.str_type();

      let fresh_id = self.sir.next_value_id.max(self.values.kinds.len() as u32);
      let str_dst = ValueId(fresh_id);

      self.sir.next_value_id = fresh_id + 1;

      let str_sir = self.sir.emit(Insn::ConstString {
        dst: str_dst,
        symbol: sym,
        ty_id: str_ty,
      });

      (str_ty, str_sir)
    } else {
      (lhs_ty, lhs_sir)
    };

    // Narrow default-typed numeric literals (int or float)
    // to the other operand's type. Handles `check@eq(x,
    // 10)` where `x: u16` as well as `check@eq(y, 1.0)`
    // where `y: f32`.
    let (lhs_ty, rhs_ty) = {
      let mut lt = lhs_ty;
      let mut rt = rhs_ty;

      if self.narrow_literal(rhs_sir, rt, lt) {
        rt = lt;
      } else if self.narrow_literal(lhs_sir, lt, rt) {
        lt = rt;
      }

      (lt, rt)
    };

    // Unify operand types.
    let span = self.tree.spans[lparen_idx];

    let ty_id = match self.ty_checker.unify(lhs_ty, rhs_ty, span) {
      Some(t) => t,
      None => return, // `unify` already reported the mismatch.
    };

    // Emit comparison BinOp.
    let cmp_dst = ValueId(self.sir.next_value_id);

    self.sir.next_value_id += 1;

    let cmp_sir = self.sir.emit(Insn::BinOp {
      dst: cmp_dst,
      op,
      lhs: lhs_sir,
      rhs: rhs_sir,
      ty_id,
    });

    // Emit Call("check", [cmp_result]).
    let check_func = self.find_fun(fun_name).cloned();

    let return_ty = check_func
      .map(|f| f.return_ty)
      .unwrap_or_else(|| self.ty_checker.unit_type());

    let dst = ValueId(self.sir.next_value_id);
    self.sir.next_value_id += 1;

    self.sir.emit(Insn::Call {
      dst,
      name: fun_name,
      callee_pack: self.callee_pack_of(fun_name),
      args: vec![cmp_sir],
      ty_id: return_ty,
    });
  }

  /// Executes a `$: { ... }` or `pub $: { ... }` style block.
  ///
  /// Walks the tree children to extract style rules, builds
  /// a `zo_styler::StyleSheet`, compiles it to CSS, and pushes
  /// `UiCommand::StyleSheet` to `pending_styles`.
  fn execute_style_block(&mut self, start_idx: usize, end_idx: usize) {
    let scope = if self.is_pub(start_idx) {
      StyleScope::Global
    } else {
      StyleScope::Scoped
    };

    let mut rules = Vec::new();
    let mut idx = start_idx + 1; // skip Dollar

    // Skip Colon.
    if idx < end_idx && self.tree.nodes[idx].token == Token::Colon {
      idx += 1;
    }

    // Skip outer LBrace.
    if idx < end_idx && self.tree.nodes[idx].token == Token::LBrace {
      idx += 1;
    }

    // Parse rules until outer RBrace.
    while idx < end_idx {
      if self.tree.nodes[idx].token == Token::RBrace {
        break;
      }

      // Collect selector tokens until LBrace.
      let mut selector = String::new();

      while idx < end_idx {
        let t = self.tree.nodes[idx].token;

        if t == Token::LBrace {
          break;
        }

        match t {
          Token::Dot => selector.push('.'),
          Token::Hash => selector.push('#'),
          Token::Comma => selector.push_str(", "),
          Token::Colon => selector.push(':'),
          Token::Ident => {
            if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
              if !selector.is_empty()
                && !selector.ends_with('.')
                && !selector.ends_with('#')
                && !selector.ends_with(':')
                && !selector.ends_with(' ')
              {
                selector.push(' ');
              }

              selector.push_str(self.interner.get(sym));
            }
          }
          _ => {}
        }

        idx += 1;
      }

      // Skip inner LBrace.
      if idx < end_idx && self.tree.nodes[idx].token == Token::LBrace {
        idx += 1;
      }

      // Parse property declarations until RBrace.
      let mut props = Vec::new();

      while idx < end_idx {
        let t = self.tree.nodes[idx].token;

        if t == Token::RBrace {
          idx += 1;
          break;
        }

        if t == Token::Ident {
          let name = self.symbol_str(idx);

          idx += 1;

          // Colon.
          if idx < end_idx && self.tree.nodes[idx].token == Token::Colon {
            idx += 1;
          }

          // StyleValue.
          let value = if idx < end_idx
            && self.tree.nodes[idx].token == Token::StyleValue
          {
            let v = self.symbol_str(idx);

            idx += 1;
            v
          } else {
            String::new()
          };

          // Semicolon.
          if idx < end_idx && self.tree.nodes[idx].token == Token::Semicolon {
            idx += 1;
          }

          props.push(zo_styler::StyleProp { name, value });
        } else {
          idx += 1;
        }
      }

      rules.push(zo_styler::StyleRule { selector, props });
    }

    // Generate scope hash for scoped stylesheets.
    // Use the span start as a unique-enough seed — each
    // style block has a distinct position in the source.
    let scope_hash = if scope == StyleScope::Scoped {
      let span = self.tree.spans[start_idx];
      let mut seed = [0u8; 6];

      seed[0..4].copy_from_slice(&span.start.to_le_bytes());
      seed[4..6].copy_from_slice(&span.len.to_le_bytes());

      Some(zo_styler::scope_hash(&seed))
    } else {
      None
    };

    let sheet = zo_styler::StyleSheet {
      rules,
      scope_hash: scope_hash.clone(),
    };

    let css = zo_styler::compile(&sheet);

    // Emit to SIR for the canonical IR record.
    self.sir.emit(Insn::StyleSheet {
      css: css.clone(),
      scope: scope.clone(),
      scope_hash: scope_hash.clone(),
    });

    // Push to pending_styles for injection into the next
    // template's UiCommand list.
    self.pending_styles.push(UiCommand::StyleSheet {
      css,
      scope,
      scope_hash,
    });
  }

  /// Returns `Some(skip_until)` when the directive owns
  /// its own `{...}` block (e.g. `#link`) and needs to
  /// bound the main loop's resume point by the matching
  /// `}` instead of the parser's greedy `end_idx`. Most
  /// directives return `None` and let the caller fall
  /// back to `children_end`.
  /// Look up a buffered attribute by name and consume
  /// it. Returns `None` when not present. Caller drains
  /// the rest of `pending_attributes` after item emit.
  fn take_pending_attribute(&mut self, name: &str) -> Option<Symbol> {
    let target = self.interner.symbol(name)?;

    self
      .pending_attributes
      .iter()
      .position(|(n, _)| *n == target)
      .and_then(|i| self.pending_attributes.remove(i).1)
  }

  /// Consume a parameterless pending attribute (`%% name.`).
  /// Returns `true` when the attribute was present (and
  /// drops it from the queue), `false` otherwise. Distinct
  /// from `take_pending_attribute` which can't separate
  /// "absent" from "present without value".
  fn has_pending_attribute(&mut self, name: &str) -> bool {
    let Some(target) = self.interner.symbol(name) else {
      return false;
    };

    if let Some(i) = self
      .pending_attributes
      .iter()
      .position(|(n, _)| *n == target)
    {
      self.pending_attributes.remove(i);
      return true;
    }

    false
  }

  /// Extract `(name, value)` from a `%% name [= value |
  /// (value)].` attribute node and push it onto
  /// `pending_attributes`. The next item the executor
  /// emits (e.g. `FunDef`) reads + drains this buffer.
  ///
  /// Tree layout (set by `Parser::handle_attribute`):
  /// children = `Ident(name), [Eq, literal | LParen,
  /// literal, RParen], Dot`. The string-valued literal
  /// is already interned by the tokenizer, so we just
  /// store the Symbol.
  fn execute_attribute(&mut self, start_idx: usize, end_idx: usize) {
    // Children layout (per `Parser::handle_attribute`):
    // per field — `Ident [+ Eq, literal | LParen,
    // literal, RParen]`, separated by `Comma`,
    // terminated by `Dot`. Walk left-to-right pushing
    // every (name, value?) pair onto
    // `pending_attributes`.
    let mut i = start_idx + 1;

    while i < end_idx {
      let tok = self.tree.nodes[i].token;

      // Skip separators / terminator we already know
      // about — Comma between fields, Dot at the end.
      if matches!(tok, Token::Comma | Token::Dot) {
        i += 1;
        continue;
      }

      if tok != Token::Ident {
        i += 1;
        continue;
      }

      let Some(NodeValue::Symbol(name)) = self.node_value(i) else {
        i += 1;
        continue;
      };

      // Look one ahead for the optional value shape.
      let next = i + 1;
      let mut value: Option<Symbol> = None;
      let mut field_end = next;

      if next < end_idx {
        match self.tree.nodes[next].token {
          Token::Eq => {
            // `name = literal` — literal at next + 1.
            if let Some(NodeValue::Symbol(sym)) = self.node_value(next + 1) {
              value = Some(sym);
            }
            field_end = next + 2;
          }
          Token::LParen => {
            // `name(literal)` — literal at next + 1,
            // RParen at next + 2.
            if let Some(NodeValue::Symbol(sym)) = self.node_value(next + 1) {
              value = Some(sym);
            }
            field_end = next + 3;
          }
          _ => {} // parameterless field — `name`.
        }
      }

      self.pending_attributes.push((name, value));
      i = field_end;
    }
  }

  fn execute_directive(
    &mut self,
    start_idx: usize,
    end_idx: usize,
  ) -> Option<usize> {
    // Directives: #identifier [expression]
    // Children come after Hash in the tree. We skip
    // them in the main loop (skip_until) and execute
    // the argument nodes here.

    if start_idx + 1 >= end_idx {
      return None;
    }

    // First child is the directive name.
    let dir_idx = start_idx + 1;

    if dir_idx >= self.tree.nodes.len()
      || self.tree.nodes[dir_idx].token != Token::Ident
    {
      return None;
    }

    let sym = match self.node_value(dir_idx) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return None,
    };

    let dir_name = self.interner.get(sym).to_owned();

    // `#render <ident>`: resolve the identifier directly to
    // its local's `value_id`. For a template local, that
    // value IS the `Insn::Template { id, .. }` id, which
    // both codegen (`emit_render_call`) and the driver
    // (component-aware template selection) rely on.
    //
    // Executing the Ident through `execute_node` would
    // emit an `Insn::Load` whose fresh dst is unrelated
    // to the template id — the driver would then fail to
    // match the directive to a template, and would render
    // nothing (or, before this fix, silently fell back to
    // rendering every template in the SIR).
    if zo_ui_protocol::is_render_directive(&dir_name) {
      let target_idx = ((dir_idx + 1)..end_idx)
        .find(|&i| self.tree.nodes[i].token == Token::Ident);

      if let Some(ti) = target_idx
        && let Some(NodeValue::Symbol(target_sym)) = self.node_value(ti)
        && let Some(local) = self.lookup_local(target_sym)
      {
        self.sir.emit(Insn::Directive {
          name: sym,
          value: local.value_id,
          ty_id: local.ty_id,
        });
      }

      return None;
    }

    // `#link { macos: "...", linux: "...", windows: "..." }`
    // attaches per-platform dylib paths to the enclosing
    // pack. The body is NOT a normal expression block —
    // `macos`/`linux`/`windows` are policy keys, not idents
    // to resolve — so we walk the brace block by hand
    // instead of calling `execute_node` on the children.
    // String values are already interned at tokenization.
    if dir_name == "link" {
      let lb = ((dir_idx + 1)..end_idx)
        .find(|&i| self.tree.nodes[i].token == Token::LBrace)?;

      // Bound iteration by the matching `}` of THIS
      // `#link { ... }` block — the parser's `end_idx`
      // greedily extends past the directive when there's
      // no Semicolon terminator (the trailing `fun main`
      // gets folded under the Hash node). Without this,
      // the caller's `skip_until = end_idx` would skip
      // past every following item in the file.
      let block_end = self.find_matching_rbrace(lb, end_idx)?;
      // Build the skip-until override eagerly. Even if we
      // bail (no enclosing pack), the caller must resume
      // AT the token after our matching `}`, not at the
      // parser's greedy `end_idx` (which silently swallows
      // every following item).
      let resume_at = Some(block_end + 1);

      let Some(pack_sym) = self.top_pack else {
        return resume_at;
      };
      let mut spec = LinkSpec::default();
      let mut i = lb + 1;

      while i < block_end {
        let tok = self.tree.nodes[i].token;

        if tok == Token::Comma {
          i += 1;
          continue;
        }
        if tok != Token::Ident {
          i += 1;
          continue;
        }

        let Some(NodeValue::Symbol(key_sym)) = self.node_value(i) else {
          i += 1;
          continue;
        };
        let key = self.interner.get(key_sym).to_owned();

        // Expect `key : <value>`; skip malformed entries.
        // A `<value>` is either a String literal (bare
        // path → folds into `LinkEntry { system: Some,
        // vendor: None }`) OR a nested `{ system: "...",
        // vendor: "..." }` block.
        let colon_idx = i + 1;

        if colon_idx >= block_end
          || self.tree.nodes[colon_idx].token != Token::Colon
        {
          i = colon_idx + 1;
          continue;
        }
        let val_idx = colon_idx + 1;

        if val_idx >= block_end {
          break;
        }

        let (entry_opt, after) = self.parse_link_value(val_idx, block_end);

        if let Some(entry) = entry_opt {
          match key.as_str() {
            "macos" => spec.macos = Some(entry),
            "linux" => spec.linux = Some(entry),
            "windows" => spec.windows = Some(entry),
            _ => {}
          }
        }

        i = after;
      }

      // Pre-resolve the host's `#link` chain at executor
      // time so codegen stays a pure data transform. The
      // `LinkResolutionFailed` diagnostic is deferred to
      // `report_used_link_failures` (post-execution
      // walk) — a pack declaring a broken `#link` for a
      // library it doesn't actually use shouldn't fail
      // the build.
      let resolution = match spec.host_entry() {
        None => LinkResolution::Skipped,
        Some(entry) => self
          .resolve_link_entry(entry)
          .map(LinkResolution::Resolved)
          .unwrap_or(LinkResolution::Failed),
      };

      self.sir.emit(Insn::PackLink {
        pack: pack_sym,
        spec,
        resolution,
      });

      // Bound the caller's `skip_until` by THIS block's
      // matching `}` instead of the parser's greedy
      // `end_idx` — without this, trailing items
      // (`fun main`, sibling `pub ffi`) get silently
      // skipped because the directive's child range
      // absorbs them.
      return Some(block_end + 1);
    }

    // Execute argument children (after the name).
    // Skip Semicolon — it's syntactic, not a statement
    // terminator inside a directive.
    for i in (dir_idx + 1)..end_idx {
      let node = self.tree.nodes[i];

      if node.token == Token::Semicolon {
        continue;
      }

      self.execute_node(&node, i);
    }

    match dir_name.as_str() {
      "run" => {}
      "inline" => {}
      _ => {}
    }

    None
  }

  /// Find the `}` that matches the `{` at `lbrace_idx`,
  /// bounded by `end_idx` (exclusive). Returns `None` if
  /// the brace is unmatched within the range — callers
  /// treat that as a parse abort.
  /// Scan backward from `rparen_idx` to find its matching LParen.
  fn find_matching_lparen(&self, rparen_idx: usize) -> Option<usize> {
    let mut depth = 1i32;
    let mut cursor = rparen_idx;

    while cursor > 0 {
      cursor -= 1;

      match self.tree.nodes[cursor].token {
        Token::RParen => depth += 1,
        Token::LParen => {
          depth -= 1;

          if depth == 0 {
            return Some(cursor);
          }
        }
        _ => {}
      }
    }

    None
  }

  fn find_matching_rbrace(
    &self,
    lbrace_idx: usize,
    end_idx: usize,
  ) -> Option<usize> {
    let mut depth = 1_i32;
    let mut j = lbrace_idx + 1;

    while j < end_idx {
      match self.tree.nodes[j].token {
        Token::LBrace => depth += 1,
        Token::RBrace => {
          depth -= 1;

          if depth == 0 {
            return Some(j);
          }
        }
        _ => {}
      }

      j += 1;
    }

    None
  }

  /// Span of the first staged path in `entry` that carries a
  /// directory part: a `system` path under `@executable_path/`
  /// or a `vendor` name. `resolve_link_entry` refuses such an
  /// entry, and this tells the user why.
  fn staged_link_path_with_directory(&self, entry: &LinkEntry) -> Option<Span> {
    let staged_system = entry.system.and_then(|path| {
      self
        .interner
        .get(path.value)
        .strip_prefix(EXECUTABLE_PATH_PREFIX)
        .map(|name| (name, path.span))
    });
    let vendor = entry
      .vendor
      .map(|path| (self.interner.get(path.value), path.span));

    [staged_system, vendor]
      .into_iter()
      .flatten()
      .find(|(name, _)| !is_library_file_name(name))
      .map(|(_, span)| span)
  }

  /// Walk a `LinkEntry`'s `system → vendor → None`
  /// resolution chain. Caller emits a diagnostic on
  /// `None` when at least one of system / vendor was
  /// declared — pre-resolving at executor time keeps
  /// codegen as a pure data transform.
  ///
  /// `system` paths starting with `@executable_path/`
  /// skip the on-disk check (staged later, not present
  /// at compile time). Vendor wins get rewritten to
  /// `@executable_path/<basename>` because Mach-O's
  /// load-command region is fixed at 1 KiB and absolute
  /// vendor paths overflow it.
  fn resolve_link_entry(&mut self, entry: &LinkEntry) -> Option<Symbol> {
    if let Some(LinkPath { value, .. }) = entry.system {
      let path = self.interner.get(value);

      let resolves = match path.strip_prefix(EXECUTABLE_PATH_PREFIX) {
        Some(name) => is_library_file_name(name),
        None => {
          std::path::Path::new(path).exists()
            || is_dyld_resolvable_system_path(path)
        }
      };

      if resolves {
        return Some(value);
      }
    }

    if let Some(LinkPath { value, .. }) = entry.vendor {
      let vendor_dir = self.vendor_dir.as_ref()?;
      let name = self.interner.get(value);

      if !is_library_file_name(name) {
        return None;
      }

      let candidate = vendor_dir.join(name);

      if candidate.exists() {
        let resolved = format!("{EXECUTABLE_PATH_PREFIX}{name}");

        return Some(self.interner.intern(&resolved));
      }
    }

    None
  }

  /// Parse one platform-slot value inside a `#link {
  /// macos: <value>, ... }` block. `<value>` is either:
  /// - a String literal — bare path, folds into
  ///   `LinkEntry { system: Some(..), vendor: None }`;
  /// - a `{ system: "...", vendor: "..." }` block — full
  ///   nested form.
  ///
  /// Returns `(parsed_entry, next_idx)`. `next_idx` is
  /// always strictly greater than `start` so the caller
  /// makes progress even on malformed input.
  fn parse_link_value(
    &self,
    start: usize,
    block_end: usize,
  ) -> (Option<LinkEntry>, usize) {
    if start >= block_end {
      return (None, block_end);
    }

    let tok = self.tree.nodes[start].token;

    // Bare-string form.
    if matches!(tok, Token::String | Token::RawString) {
      if let Some(NodeValue::Symbol(sym)) = self.node_value(start) {
        return (
          Some(LinkEntry {
            system: Some(LinkPath {
              value: sym,
              span: self.tree.spans[start],
            }),
            vendor: None,
          }),
          start + 1,
        );
      }

      return (None, start + 1);
    }

    // Nested `{ system: "...", vendor: "..." }`.
    if tok != Token::LBrace {
      return (None, start + 1);
    }

    let Some(inner_end) = self.find_matching_rbrace(start, block_end) else {
      return (None, block_end);
    };
    let mut entry = LinkEntry::default();
    let mut j = start + 1;

    while j < inner_end {
      let t = self.tree.nodes[j].token;

      if t == Token::Comma {
        j += 1;
        continue;
      }
      if t != Token::Ident {
        j += 1;
        continue;
      }

      let Some(NodeValue::Symbol(key_sym)) = self.node_value(j) else {
        j += 1;
        continue;
      };
      let key = self.interner.get(key_sym).to_owned();
      let colon = j + 1;

      if colon >= inner_end || self.tree.nodes[colon].token != Token::Colon {
        j = colon + 1;
        continue;
      }
      let val = colon + 1;

      if val >= inner_end
        || !matches!(
          self.tree.nodes[val].token,
          Token::String | Token::RawString
        )
      {
        j = val + 1;
        continue;
      }

      if let Some(NodeValue::Symbol(val_sym)) = self.node_value(val) {
        let path = LinkPath {
          value: val_sym,
          span: self.tree.spans[val],
        };

        match key.as_str() {
          "system" => entry.system = Some(path),
          "vendor" => entry.vendor = Some(path),
          _ => {}
        }
      }

      j = val + 1;
    }

    (Some(entry), inner_end + 1)
  }

  /// Mangles `base_name` by appending `__<ty_name>` per
  /// substitution entry, registers the monomorphized
  /// `FunDef` (cloning `func` with the mangled name and
  /// optional `override_return`), and queues the
  /// instantiation for re-execution. Idempotent: when a
  /// function with the mangled symbol is already known,
  /// no new FunDef is pushed and no instantiation queued.
  ///
  /// Both `execute_call` (generic functions) and
  /// `execute_dot_method_call` (apply methods) share this
  /// pipeline — the only data-flow difference is the base
  /// name (`func.name` vs the resolved method name) and
  /// `apply_ctx` (None vs the receiver's struct symbol).
  fn register_mono_instantiation(
    &mut self,
    base_name: Symbol,
    func: &FunDef,
    subs: &[(TyId, TyId)],
    override_return: Option<TyId>,
    receiver: MethodReceiver,
    call_site: Span,
  ) -> Symbol {
    // Bound enforcement: for each substitution position
    // whose corresponding `FunDef.type_param_bounds[i]`
    // lists abstracts, verify the concrete type has an
    // `apply <Abstract> for <ConcreteType>` impl. Fail
    // closed — on any unsatisfied bound, raise
    // `BoundNotSatisfied` at the call site and bail
    // BEFORE pushing the mono FunDef (the body would
    // emit cascading errors against the un-impl'd type).
    for (idx, (_, fresh)) in subs.iter().enumerate() {
      let bounds = match func.type_param_bounds.get(idx) {
        Some(bs) if !bs.is_empty() => bs,
        _ => continue,
      };

      let resolved = self.ty_checker.resolve_id(*fresh);
      let concrete_name = match self.ty_checker.kind_of(resolved) {
        Ty::Struct(sid) => {
          self.ty_checker.ty_table.struct_ty(sid).map(|s| s.name)
        }
        Ty::Enum(eid) => self.ty_checker.ty_table.enum_ty(eid).map(|e| e.name),
        kind => {
          Self::primitive_ty_name_str(&kind).map(|s| self.interner.intern(s))
        }
      };

      let Some(concrete) = concrete_name else {
        // Concrete type isn't a nameable nominal — can't
        // look up an `apply` impl. Treated as an
        // inference-hole rather than a bound failure; the
        // mono pass will likely fail downstream with a
        // clearer diagnostic against the missing type
        // resolution.
        continue;
      };

      for &bound in bounds {
        if !self.abstract_impls.contains_key(&(bound, concrete)) {
          self.report_secondary(
            ErrorKind::BoundNotSatisfied,
            call_site,
            func.span,
          );
          return base_name;
        }
      }
    }

    let mut mangled = self.interner.get(base_name).to_owned();

    for (_, fresh) in subs {
      let resolved = self.ty_checker.resolve_id(*fresh);
      let ty = self.ty_checker.resolve_ty(resolved);
      let ty_name_owned: String;

      let ty_name = match ty {
        Ty::Int { .. } => "int",
        Ty::Float(_) => "float",
        Ty::Bool => "bool",
        Ty::Str => "str",
        Ty::Char => "char",
        Ty::Struct(sid) => {
          ty_name_owned = self
            .ty_checker
            .ty_table
            .struct_ty(sid)
            .map(|s| self.interner.get(s.name).to_owned())
            .unwrap_or_else(|| "unknown".into());
          &ty_name_owned
        }
        Ty::Enum(eid) => {
          ty_name_owned = self
            .ty_checker
            .ty_table
            .enum_ty(eid)
            .map(|e| self.interner.get(e.name).to_owned())
            .unwrap_or_else(|| "unknown".into());
          &ty_name_owned
        }
        _ => "unknown",
      };

      mangled.push_str("__");
      mangled.push_str(ty_name);
    }

    let sym = self.interner.intern(&mangled);

    if !self.has_fun(sym) {
      let mut mono_def = func.clone();

      mono_def.name = sym;
      mono_def.type_params = Vec::new();

      if let Some(rt) = override_return {
        mono_def.return_ty = rt;
      }

      self.push_fun(mono_def);

      // Snapshot concretes here — substitutions can shift
      // later as new constraints flow through the
      // ty_checker; freezing per-position concrete TyIds
      // means the re-execution pass binds parameters from a
      // stable view of the call site.
      let concretes: Vec<TyId> = subs
        .iter()
        .map(|(_, fresh)| self.ty_checker.resolve_id(*fresh))
        .collect();

      self.pending_instantiations.push(Instantiation {
        mangled: sym,
        generic: func.name,
        concretes,
        closure_subs: Vec::new(),
        apply_ctx: receiver.apply_ctx,
        self_field_tys: receiver.field_tys,
      });
    }

    sym
  }

  /// Re-execute the Tree subtree of each generic function
  /// once per concrete-type instantiation.
  ///
  /// Instead of cloning the generic's already-emitted SIR
  /// and rewriting `ty_id` fields through substitutions,
  /// this pass replays the Tree range recorded in
  /// `generic_tree_ranges` with the freshly-parsed `$T`
  /// inference vars bound to concrete `TyId`s. The body
  /// then emits fresh SIR as if a hand-written `sum__int`
  /// had been declared — every `ty_id`, every `ValueId`,
  /// every abstract method resolution falls out naturally.
  ///
  /// Carbon-aligned: semantic analysis IS execution
  /// (manifesto line 176). Generics aren't a rewrite
  /// problem — they're a "run the body again with a
  /// different type environment" problem.
  fn reexecute_generic_instantiations(&mut self) {
    let pending = std::mem::take(&mut self.pending_instantiations);

    for inst in pending {
      let Instantiation {
        mangled,
        generic: generic_name,
        concretes,
        closure_subs,
        apply_ctx,
        self_field_tys,
      } = inst;
      // Skip duplicates (can arise from repeated call sites
      // with the same concrete types, or recursive generics).
      if self.reexecuted_instantiations.contains(&mangled) {
        continue;
      }

      let Some(&(range_start, range_end)) =
        self.generic_tree_ranges.get(&generic_name)
      else {
        // No recorded tree range — the generic was defined
        // in a context we don't track yet (e.g. imported
        // from another module's preload). Fall back to the
        // legacy clone path for this one by leaving
        // `reexecuted_instantiations` unmodified.
        continue;
      };

      let fun_idx = range_start as usize;
      let end_idx = range_end as usize;

      // --- Save executor state --------------------------------
      //
      // The re-execution runs `execute_fun` and the body
      // handlers against the SAME tree range that was already
      // executed in the outer pass. Every piece of mutable
      // state those handlers touch must be snapshotted so
      // the outer execution sees no side effects when we're
      // done.
      let saved_skip = self.skip_until;
      let saved_pending_decl = self.pending_decl.take();
      let saved_pending_function = self.pending_function.take();
      let saved_pending_fn_has_return = self.pending_fn_has_return_annotation;
      let saved_current_function = self.current_function.take();
      let saved_value_stack = std::mem::take(&mut self.value_stack);
      let saved_ty_stack = std::mem::take(&mut self.ty_stack);
      let saved_sir_values = std::mem::take(&mut self.sir_values);
      let saved_type_params = std::mem::take(&mut self.type_params);
      let saved_type_constraints = std::mem::take(&mut self.type_constraints);
      let saved_array_ctx = std::mem::take(&mut self.array_ctx);
      let saved_tuple_ctx = std::mem::take(&mut self.tuple_ctx);
      let saved_direct_call_depth = self.direct_call_depth;
      self.direct_call_depth = 0;
      let saved_branch_stack = std::mem::take(&mut self.branch_stack);
      let saved_locals_len = self.locals.len();
      let saved_scope_len = self.scope_stack.len();
      let saved_apply_ctx = self.apply_context;
      let saved_top_pack = self.top_pack;

      // Restore the generic's source pack as `top_pack`
      // for the re-execution window. Without this swap,
      // re-executing inside `array_map_int.zo` would tag
      // the monomorphized FunDef with the user module's
      // pack — but `value::FunDef.owning_pack` was cloned
      // from the generic original (declared in `arr`),
      // and every cross-module call site computes
      // `Insn::Call.callee_pack` via
      // `callee_pack_of(mono_sym) = arr`. Codegen's
      // `(name, owning_pack)` lookup needs both sides to
      // agree on the source pack — otherwise the FunDef
      // lives at `(mono_sym, array_map_int)` and the
      // call at `(mono_sym, arr)` misses, BL patches to
      // offset 0, infinite loop.
      self.top_pack = self
        .find_fun(generic_name)
        .and_then(|f| f.owning_pack)
        .or(saved_top_pack);

      // Restore the apply context so that `$T` (and any
      // other generics scoped to the surrounding `apply
      // Type<$T>` block) resolve while the body re-executes.
      // Without this, identifier lookups for the receiver's
      // type parameters fail with "Add `$T` to the type
      // parameter list" during re-execution.
      self.apply_context = apply_ctx;

      // Pre-install the apply block's type-param fresh
      // vars as the outer scope — `execute_fun` does
      // `take()` then restores outer when the function
      // declared no params of its own, so the body's `$T`
      // references resolve through these vars before the
      // substitution-install step binds them to the call-
      // site concretes.
      if let Some(ctx) = apply_ctx {
        let count = self
          .apply_type_params
          .get(&ctx)
          .map_or(0, |names| names.len());

        for i in 0..count {
          let sym = self.apply_type_params[&ctx][i];
          let var = self.ty_checker.fresh_var();

          self.type_params.push((sym, var));
        }
      }

      // Mark this instantiation as emitted BEFORE the body
      // runs — if the body contains a recursive call that
      // lands back in this pass, the duplicate-skip above
      // bails out instead of looping forever.
      self.reexecuted_instantiations.insert(mangled);

      // Remove the call-site's mono FunDef entry from
      // `self.funs` — re-execution will push a fresh one.
      // Rebuild `fun_by_name` since `retain` shifts every
      // index past the removed entry.
      self.funs.retain(|f| f.name != mangled);
      self.fun_by_name.clear();

      for (i, def) in self.imported_funs.iter().enumerate() {
        self.fun_by_name.insert(def.name, FunIdx(i as u32));
      }

      let imported_len = self.imported_funs_len();

      for (i, def) in self.funs.iter().enumerate() {
        self
          .fun_by_name
          .insert(def.name, FunIdx(imported_len + i as u32));
      }

      // Tell the next `execute_fun` to emit the mangled
      // name instead of the tree's literal generic name.
      self.mono_name_override = Some(mangled);

      // Replay the receiver's concrete field types under `self`,
      // so a `self.field` access in the body resolves to this
      // instantiation's type instead of the struct's shared
      // `Ty::Infer` declaration var. A nested method's replay saves
      // and restores the prior entry.
      let self_sym = self.interner.intern("self");
      let stashed_self = !self_field_tys.is_empty();
      let prev_self_field_tys = if stashed_self {
        self
          .local_struct_field_tys
          .insert(self_sym.as_u32(), self_field_tys)
      } else {
        None
      };

      // Snapshot the SIR boundary so we know which range to
      // rewrite-for-concretization after the body runs.
      let sir_boundary = self.sir.instructions.len();

      // --- Drive the sub-loop -------------------------------
      //
      // First node is `Fun`: execute it to parse the
      // signature. That populates `self.type_params` with
      // freshly-minted inference vars for each `$T`.
      self.skip_until = 0;

      let fun_header = self.tree.nodes[fun_idx];

      self.execute_node(&fun_header, fun_idx);

      // Bind each freshly-parsed `$T` fresh var to its
      // concrete type for this instantiation. `kind_of`
      // (and `resolve_id`) now return the concrete type for
      // any `ty_id` that flows through the body — no
      // placeholder `__abstract::` tricks needed.
      let installed: Vec<TyId> = self
        .type_params
        .iter()
        .map(|(_, ty)| *ty)
        .zip(concretes.iter())
        .map(|(fresh, concrete)| {
          self.ty_checker.install_substitution(fresh, *concrete);

          fresh
        })
        .collect();

      // Closure-param substitution: rewrite each
      // `Fn`-typed parameter local from its runtime
      // placeholder to a `Value::Closure` that references
      // the concrete closure function. When the body
      // later says `f(x)`, the Ident lookup picks up the
      // closure binding and the call emits
      // `Call { name: closure_fn }` directly — no
      // `Call { name: param_sym }` + post-hoc rewrite.
      for (param_sym, closure_fn_sym) in &closure_subs {
        if let Some(local) = self
          .lookup_local_idx(*param_sym)
          .and_then(|i| self.locals.get_mut(i as usize))
        {
          let cv = ClosureValue {
            fun_name: *closure_fn_sym,
            captures: Vec::new(),
          };

          local.value_id = self.values.store_closure(cv);
        }
      }

      // Walk the rest of the tree range exactly as the
      // main execute loop does — `execute_fun` has already
      // set `skip_until` past the signature, so the next
      // idx that actually executes is the `LBrace`.
      let mut idx = fun_idx + 1;

      while idx < end_idx {
        if idx < self.skip_until {
          idx += 1;
          continue;
        }

        let header = self.tree.nodes[idx];

        self.execute_node(&header, idx);

        if self.pending_call_rparen == Some(idx) {
          self.pending_call_rparen = None;
        }

        if self.tuple_ctx.is_empty() && self.pending_call_rparen.is_none() {
          self.apply_deferred_binop();
        }

        idx += 1;
      }

      // Concretize `ty_id` fields in the emitted body
      // BEFORE the substitutions are cleared. The SIR
      // instructions carry fresh-var `TyId`s; after the
      // substitutions are gone, `resolve_id` on those
      // TyIds would again yield `Ty::Infer(..)`. Resolving
      // them in place now bakes concrete types into the
      // emitted SIR permanently — satisfying invariant 3
      // ("ty_ids are concrete at instantiation
      // boundaries") end-to-end.
      let end_sir = self.sir.instructions.len();

      for insn in &mut self.sir.instructions[sir_boundary..end_sir] {
        insn.visit_ty_ids_mut(&mut |id| {
          *id = self.ty_checker.resolve_id(*id);
        });
      }

      // --- Tear down substitutions + restore state -----------
      for fresh in installed.iter().rev() {
        self.ty_checker.clear_substitution(*fresh, None);
      }

      if stashed_self {
        match prev_self_field_tys {
          Some(prev) => {
            self.local_struct_field_tys.insert(self_sym.as_u32(), prev);
          }
          None => {
            self.local_struct_field_tys.remove(&self_sym.as_u32());
          }
        }
      }

      self.skip_until = saved_skip;
      self.pending_decl = saved_pending_decl;
      self.pending_function = saved_pending_function;
      self.pending_fn_has_return_annotation = saved_pending_fn_has_return;
      self.current_function = saved_current_function;
      self.value_stack = saved_value_stack;
      self.ty_stack = saved_ty_stack;
      self.sir_values = saved_sir_values;
      self.type_params = saved_type_params;
      self.type_constraints = saved_type_constraints;
      self.array_ctx = saved_array_ctx;
      self.tuple_ctx = saved_tuple_ctx;
      self.direct_call_depth = saved_direct_call_depth;
      self.branch_stack = saved_branch_stack;
      self.locals.truncate(saved_locals_len);
      self.scope_stack.truncate(saved_scope_len);
      self.apply_context = saved_apply_ctx;
      self.top_pack = saved_top_pack;
    }
  }

  /// Converts a ValueId to its string representation.
  /// Used by template interpolation and showln.
  fn value_to_string(&self, value_id: ValueId) -> String {
    let vi = value_id.0 as usize;

    if vi >= self.values.kinds.len() {
      return String::new();
    }

    match self.values.kinds[vi] {
      Value::String => {
        let si = self.values.indices[vi] as usize;
        let sym = self.values.strings[si];

        self.interner.get(sym).to_string()
      }
      Value::Int => {
        let ii = self.values.indices[vi] as usize;

        self.values.ints[ii].to_string()
      }
      Value::Float => {
        let fi = self.values.indices[vi] as usize;

        self.values.floats[fi].to_string()
      }
      Value::Bool => {
        let bi = self.values.indices[vi] as usize;

        if self.values.bools[bi] {
          "true".to_string()
        } else {
          "false".to_string()
        }
      }
      Value::Char => {
        let ci = self.values.indices[vi] as usize;

        self.values.chars[ci].to_string()
      }
      Value::Template => {
        let ti = self.values.indices[vi] as usize;
        let template_ref = self.values.templates[ti];

        // Find the Template instruction in SIR and
        // pretty-print its commands.
        for insn in &self.sir.instructions {
          if let Insn::Template { id, commands, .. } = insn
            && id.0 == value_id.0
          {
            return Self::pretty_print_commands(commands);
          }
        }

        format!("<template #{template_ref}>")
      }
      _ => String::new(),
    }
  }

  /// Pretty-prints template UI commands as HTML-like text.
  /// Tracks a mini open-element stack so that `EndElement` can
  /// recover the matching tag name for the closing `</tag>`.
  fn pretty_print_commands(commands: &[UiCommand]) -> String {
    let mut out = String::new();
    let mut stack: Vec<&str> = Vec::new();

    for cmd in commands {
      match cmd {
        UiCommand::Element {
          tag,
          attrs,
          self_closing,
        } => {
          let name = tag.as_str();

          out.push('<');
          out.push_str(name);

          for attr in attrs {
            match attr {
              Attr::Prop { name, value } if !name.starts_with("data-") => {
                out.push_str(&format!(" {name}=\"{}\"", value.to_display()));
              }
              Attr::Dynamic { name, initial, .. }
                if !name.starts_with("data-") =>
              {
                out.push_str(&format!(" {name}=\"{}\"", initial.to_display()));
              }
              _ => {}
            }
          }

          if *self_closing {
            out.push_str(" />");
          } else {
            out.push('>');
            stack.push(name);
          }
        }
        UiCommand::EndElement => {
          if let Some(name) = stack.pop() {
            out.push_str(&format!("</{name}>"));
          }
        }
        UiCommand::Text(s) => {
          out.push_str(s);
        }
        UiCommand::Event { .. } | UiCommand::StyleSheet { .. } => {}
      }
    }

    out
  }

  /// Resolves a SIR argument to template text if it's a
  /// template variable. Traces Load → local → Value::Template
  /// → Insn::Template commands → pretty-print. Returns None
  /// if the argument is not a template.
  fn resolve_template_text(&self, sir_vid: Option<&ValueId>) -> Option<String> {
    let sir_vid = sir_vid?;

    // Find the Load instruction for this SIR value.
    let Insn::Load {
      src: LoadSource::Local(sym),
      ..
    } = &self.sir.instructions[self.sir.definition(*sir_vid)?]
    else {
      return None;
    };
    let sym = *sym;

    // Check if the local's value is a template.
    let local = self.lookup_local(sym)?;
    let lvi = local.value_id.0 as usize;

    if lvi >= self.values.kinds.len()
      || !matches!(self.values.kinds[lvi], Value::Template)
    {
      return None;
    }

    // Find the Template instruction matching this local's
    // ValueId — not the last one globally.
    let target_id = local.value_id;

    self.sir.instructions.iter().find_map(|i| match i {
      Insn::Template { id, commands, .. }
        if *id == target_id && !commands.is_empty() =>
      {
        Some(Self::pretty_print_commands(commands))
      }
      _ => None,
    })
  }

  fn execute_template_assign(&mut self, _start_idx: usize, _end_idx: usize) {
    // Template assignment: ::= switches parser to template mode.
    // Find the TemplateFragmentStart forward in the flat tree
    // (it's a sibling, not a child of ::=) and execute it.
    for idx in (_start_idx + 1)..self.tree.nodes.len() {
      let tok = self.tree.nodes[idx].token;

      if tok == Token::TemplateFragmentStart {
        let header = self.tree.nodes[idx];

        self.execute_node(&header, idx);

        break;
      }

      // Stop if we hit a statement boundary.
      if tok == Token::Semicolon || tok == Token::RBrace {
        break;
      }
    }
  }

  fn execute_template_fragment(&mut self, start_idx: usize, end_idx: usize) {
    let mut commands = Vec::new();

    // Walk the flat token stream with a cursor, building
    // UiCommands via tag registry + attribute extraction.
    let mut idx = start_idx + 1;

    while idx < end_idx {
      let node = &self.tree.nodes[idx];

      match node.token {
        Token::TemplateText => {
          if let Some(NodeValue::Symbol(sym)) = self.node_value(idx) {
            let text = self.interner.get(sym).to_string();

            if !text.trim().is_empty() {
              commands.push(UiCommand::Text(text));
            }
          }

          idx += 1;
        }
        Token::TemplateFragmentEnd => break,
        Token::LAngle => {
          // Opening tag or closing tag.
          idx += 1;
          if idx >= end_idx {
            break;
          }

          let next = &self.tree.nodes[idx];

          if next.token == Token::Slash2 {
            // Closing tag: </ ident >
            idx += 1; // skip slash, now at the tag name

            let mut closing_sym = None;

            if idx < end_idx && self.tree.nodes[idx].token == Token::Ident {
              closing_sym = self.node_value(idx).and_then(|v| match v {
                NodeValue::Symbol(s) => Some(s),
                _ => None,
              });
              idx += 1; // skip past ident
            }
            if idx < end_idx && self.tree.nodes[idx].token == Token::RAngle {
              idx += 1;
            }

            // A close tag matching the innermost open component
            // frame ends that component's children — instantiate
            // with the slot content instead of emitting an
            // EndElement (the open emitted nothing).
            if let Some(sym) = closing_sym
              && self.slot_frames.last().is_some_and(|f| f.name == sym)
            {
              let frame =
                self.slot_frames.pop().expect("frame presence just checked");

              self.close_component_frame(frame, &mut commands);
            } else {
              self.close_template_tag(&mut commands);
            }
          } else if next.token == Token::Ident {
            // Opening tag: < ident [attrs...] > or
            //              < ident [attrs...] / >
            let tag_name = self
              .node_value(idx)
              .and_then(|v| match v {
                NodeValue::Symbol(s) => Some(s),
                _ => None,
              })
              .map(|s| self.interner.get(s).to_string())
              .unwrap_or_default();
            let tag_span = self.tree.spans[idx];

            idx += 1;

            // Extract typed attributes until > or />
            let mut attrs = Vec::with_capacity(4);
            let mut self_closing = false;

            while idx < end_idx {
              let n = &self.tree.nodes[idx];
              match n.token {
                Token::RAngle => {
                  idx += 1;
                  break;
                }
                Token::Slash2 => {
                  self_closing = true;
                  idx += 1;
                  if idx < end_idx
                    && self.tree.nodes[idx].token == Token::RAngle
                  {
                    idx += 1;
                  }
                  break;
                }
                Token::Ident => {
                  let attr_name = self
                    .node_value(idx)
                    .and_then(|v| match v {
                      NodeValue::Symbol(s) => Some(s),
                      _ => None,
                    })
                    .map(|s| self.interner.get(s).to_string())
                    .unwrap_or_default();

                  idx += 1;

                  // name="value" pair
                  if idx < end_idx && self.tree.nodes[idx].token == Token::Eq {
                    idx += 1;
                  }

                  if idx < end_idx
                    && self.tree.nodes[idx].token == Token::String
                  {
                    let raw = self
                      .node_value(idx)
                      .and_then(|v| match v {
                        NodeValue::Symbol(s) => Some(s),
                        _ => None,
                      })
                      .map(|s| self.interner.get(s).to_string())
                      .unwrap_or_default();
                    idx += 1;
                    let value = self.normalise_attr_value(&attr_name, raw);

                    attrs.push(Attr::parse_prop(&attr_name, &value));
                  } else if idx < end_idx
                    && self.tree.nodes[idx].token == Token::InterpString
                  {
                    // Attribute value is an interpolated string
                    // literal, e.g. `alt="a picture of '{name}'"`.
                    // Walk the pre-parsed InterpSegment list from
                    // the tokenizer side-table, resolving each
                    // `Variable(sym)` segment against the local
                    // scope, and concatenate the result.
                    let resolved = self.resolve_interp_string_attr(idx);
                    let value = self.normalise_attr_value(&attr_name, resolved);

                    idx += 1;
                    attrs.push(Attr::parse_prop(&attr_name, &value));
                  } else if idx < end_idx
                    && self.tree.nodes[idx].token == Token::LBrace
                  {
                    // Attribute interpolation: attr={expr}.
                    idx += 1;

                    // Fast path: single-identifier expression
                    // resolves directly to the local for both
                    // its compile-time value AND its reactive
                    // metadata (mut → `Attr::Dynamic`).
                    let single_ident_sym = if idx < end_idx
                      && self.tree.nodes[idx].token == Token::Ident
                      && idx + 1 < end_idx
                      && self.tree.nodes[idx + 1].token == Token::RBrace
                      && let Some(NodeValue::Symbol(sym)) = self.node_value(idx)
                    {
                      Some(sym)
                    } else {
                      None
                    };

                    if let Some(sym) = single_ident_sym {
                      attrs.push(self.make_attr_from_local(&attr_name, sym));
                      idx += 1; // past ident
                    } else if idx < end_idx
                      && self.tree.nodes[idx].token == Token::Fn
                    {
                      // Callback prop: attr={fn() => …}. The
                      // closure lowers to a named handler and the
                      // attribute carries that name as a string —
                      // instantiation binds it to the component's
                      // fn-typed parameter, and the body's
                      // `@event={param}` resolves it back to the
                      // real handler.
                      let handler = self.closure_attr_handler_name(&mut idx);

                      attrs.push(Attr::Prop {
                        name: attr_name.clone(),
                        value: PropValue::Str(handler),
                      });
                    } else {
                      // General expression — eager-only, no
                      // reactive tracking.
                      while idx < end_idx
                        && self.tree.nodes[idx].token != Token::RBrace
                      {
                        let n = self.tree.nodes[idx];

                        self.execute_node(&n, idx);
                        idx += 1;
                      }

                      let val = if let Some(vid) = self.value_stack.pop() {
                        self.ty_stack.pop();
                        self.sir_values.pop();

                        self.value_to_string(vid)
                      } else {
                        String::new()
                      };
                      let resolved = self.normalise_attr_value(&attr_name, val);

                      attrs.push(Attr::parse_prop(&attr_name, &resolved));
                    }

                    if idx < end_idx
                      && self.tree.nodes[idx].token == Token::RBrace
                    {
                      idx += 1;
                    }
                  } else {
                    // Boolean attribute: <input disabled />
                    attrs.push(Attr::Prop {
                      name: attr_name,
                      value: PropValue::Bool(true),
                    });
                  }
                }
                Token::At => {
                  // @click={handler} — event binding
                  idx += 1;

                  if idx < end_idx && self.tree.nodes[idx].token == Token::Ident
                  {
                    let event_name = self
                      .node_value(idx)
                      .and_then(|v| match v {
                        NodeValue::Symbol(s) => Some(s),
                        _ => None,
                      })
                      .map(|s| self.interner.get(s).to_string())
                      .unwrap_or_default();

                    idx += 1;

                    // Expect ={handler}
                    if idx < end_idx && self.tree.nodes[idx].token == Token::Eq
                    {
                      idx += 1;
                    }

                    // { handler_ident }
                    if idx < end_idx
                      && self.tree.nodes[idx].token == Token::LBrace
                    {
                      idx += 1;
                    }

                    let handler = if idx < end_idx
                      && self.tree.nodes[idx].token == Token::Ident
                    {
                      let handler_sym =
                        self.node_value(idx).and_then(|v| match v {
                          NodeValue::Symbol(s) => Some(s),
                          _ => None,
                        });

                      // Callback-prop indirection: a fn-typed
                      // local constant (a parameter bound from
                      // `on_x={fn …}`) holds the real handler's
                      // name — dispatch to that, not to the
                      // parameter's own name.
                      let h = handler_sym
                        .and_then(|sym| {
                          let local = self.lookup_local(sym)?;
                          let is_fn = matches!(
                            self.ty_checker.resolve_ty(local.ty_id),
                            Ty::Fun(_)
                          );
                          let vi = local.value_id.0 as usize;

                          if is_fn
                            && vi < self.values.kinds.len()
                            && matches!(self.values.kinds[vi], Value::String)
                          {
                            Some(self.value_to_string(local.value_id))
                          } else {
                            None
                          }
                        })
                        // A bare reference to a top-level `fun` or a
                        // non-capturing local closure dispatches by its
                        // lowered name, not the variable's own name —
                        // else the dispatcher has no block for it.
                        .or_else(|| {
                          handler_sym.and_then(|s| self.prop_callback_name(s))
                        })
                        .or_else(|| {
                          handler_sym.map(|s| self.interner.get(s).to_string())
                        })
                        .unwrap_or_default();

                      idx += 1;
                      h
                    } else if idx < end_idx
                      && self.tree.nodes[idx].token == Token::Fn
                    {
                      // Inline closure as event handler:
                      // @click={fn() => expr}

                      // For payload-bearing events (`@input`,
                      // `@change`), synthesize a `Fn(Event) -> ?`
                      // annotation through `pending_decl` so
                      // `execute_closure`'s param-propagation
                      // step (line 5897 area) types the user
                      // param `e` as `Event` even when the
                      // closure was written `fn(e) => ...`
                      // without a type annotation. Other event
                      // kinds (`@click`, `@focus`, ...) carry no
                      // payload, leave the closure's params
                      // alone.
                      let needs_event_param =
                        EventKind::from_name(event_name.as_str())
                          .is_some_and(EventKind::has_value_payload);

                      // Outer `Some` means the synthetic was
                      // actually installed (so the outer
                      // pending_decl was taken). Inner is the
                      // saved value to restore. Outer `None`
                      // means we left pending_decl alone, so
                      // there's nothing to restore.
                      let saved_pending_decl: Option<Option<PendingDecl>> =
                        if needs_event_param {
                          let event_sym = self.interner.intern("Event");

                          self
                            .ty_checker
                            .resolve_ty_symbol(event_sym, self.interner)
                            .map(|event_ty| {
                              let span = self.tree.spans[idx];

                              self.install_synthetic_fn_pending_decl(
                                "__event_param",
                                event_ty,
                                span,
                              )
                            })
                        } else {
                          None
                        };

                      let h = self.closure_attr_handler_name(&mut idx);

                      if let Some(saved) = saved_pending_decl {
                        self.pending_decl = saved;
                      }

                      h
                    } else {
                      String::new()
                    };

                    if idx < end_idx
                      && self.tree.nodes[idx].token == Token::RBrace
                    {
                      idx += 1;
                    }
                    // Unknown event names default to `Click` —
                    // the parser already accepts arbitrary
                    // `@<ident>` so we silently bucket the rest
                    // rather than refusing to compile.
                    let event_kind = EventKind::from_name(&event_name)
                      .unwrap_or(EventKind::Click);

                    attrs.push(Attr::Event {
                      name: event_name,
                      event_kind,
                      handler,
                    });
                  }
                }
                Token::Eq => {
                  idx += 1;
                }
                // Shorthand attribute: `<tag {ident} />` — sugar
                // for `<tag ident={ident}>`. Resolves the local
                // for both its compile-time value AND reactive
                // metadata (mut → `Attr::Dynamic`).
                Token::LBrace => {
                  idx += 1;

                  if idx < end_idx
                    && self.tree.nodes[idx].token == Token::Ident
                    && let Some(NodeValue::Symbol(sym)) = self.node_value(idx)
                  {
                    let shorthand_name = self.interner.get(sym).to_string();

                    idx += 1;

                    if idx < end_idx
                      && self.tree.nodes[idx].token == Token::RBrace
                    {
                      idx += 1;
                    }

                    attrs.push(self.make_attr_from_local(&shorthand_name, sym));
                  } else {
                    // Malformed shorthand — skip to matching
                    // close brace to stay in sync with the
                    // template token stream.
                    while idx < end_idx
                      && self.tree.nodes[idx].token != Token::RBrace
                    {
                      idx += 1;
                    }

                    if idx < end_idx {
                      idx += 1;
                    }
                  }
                }
                _ => {
                  idx += 1;
                }
              }
            }

            // A non-self-closing component tag frames its
            // children: nothing is emitted now — the matching
            // close tag drains the children built in between and
            // instantiates with them as slot content.
            let component_sym = self
              .interner
              .symbol(&tag_name)
              .filter(|s| self.component_fragments.contains_key(s));

            match component_sym {
              Some(sym) if !self_closing => {
                self.slot_frames.push(ComponentUseFrame {
                  name: sym,
                  attrs,
                  tag_span,
                  commands_mark: commands.len(),
                });
              }
              _ => {
                self.emit_opening_tag(
                  &tag_name,
                  &attrs,
                  self_closing,
                  &mut commands,
                  tag_span,
                );
              }
            }
          } else {
            idx += 1;
          }
        }
        // Template interpolation: {expr}.
        // Compound expressions lower to a synthetic
        // `imu __interp_<n> := <expr>;` decl so any zo
        // expression — ternaries, if-as-expression,
        // function calls, match-as-expression — composes
        // the way it would at let-binding init position.
        // The closing `}` plays the role of `;`, closing
        // any open ternary contexts and finalizing the
        // synthetic decl. The single-ident fast path is
        // preserved: `{count}` keeps reactive `mut`
        // tracking via `template_bindings.text`.
        Token::LBrace => {
          let brace_span = self.tree.spans[idx];

          idx += 1;

          if idx < end_idx && self.tree.nodes[idx].token == Token::RBrace {
            self.report(ErrorKind::ExpectedExpression, brace_span);
            idx += 1;
            continue;
          }

          if self.try_handle_html_directive(
            &mut idx,
            end_idx,
            &mut commands,
            brace_span,
          ) {
            continue;
          }

          // A statement opening the interp (`{for t := xs {…}}`)
          // produces no template content — its inner tags would
          // leak an unconsumed fragment and die later as a
          // misattributed type error at the enclosing function.
          // Report at the statement keyword and skip the interp
          // whole; the help names the supported map form.
          if matches!(
            self.tree.nodes[idx].token,
            Token::For | Token::While | Token::Loop
          ) {
            self.report(ErrorKind::StatementInTemplate, self.tree.spans[idx]);

            let mut depth: u32 = 1;

            while idx < end_idx {
              match self.tree.nodes[idx].token {
                Token::LBrace => depth += 1,
                Token::RBrace => {
                  depth -= 1;

                  if depth == 0 {
                    break;
                  }
                }
                _ => {}
              }

              idx += 1;
            }

            idx += 1; // past the closing `}`

            continue;
          }

          // Find matching `}` with depth tracking — nested
          // braces (struct literals, closure bodies inside
          // a call arg) must not terminate the interp
          // early.
          let close_idx = {
            let mut depth: u32 = 1;
            let mut k = idx;

            while k < end_idx {
              match self.tree.nodes[k].token {
                Token::LBrace => depth += 1,
                Token::RBrace => {
                  depth -= 1;

                  if depth == 0 {
                    break;
                  }
                }
                _ => {}
              }

              k += 1;
            }

            k
          };

          // Tier-2 conditional: `{when m ? <a>…</a> : <b>…</b>}`
          // over a reactive `mut`. Both branches compile; the
          // active one inlines and the binding carries both so
          // the runtime swaps the region when the variable
          // changes. Compile-time conditions (imu/constants)
          // fall through to the general path's fold.
          if self.tree.nodes[idx].token == Token::When
            && self.try_conditional_interp(idx, close_idx, &mut commands)
          {
            idx = close_idx + 1;

            continue;
          }

          // Fast path: `{count}` (single ident) — resolves
          // the local's compile-time value directly and
          // records reactive text binding for `mut` vars.
          // Without this, `mut count: int = 0; {count}`
          // would lose its reactivity.
          let single_ident_sym = if idx + 1 == close_idx
            && self.tree.nodes[idx].token == Token::Ident
          {
            self.node_value(idx).and_then(|v| match v {
              NodeValue::Symbol(s) => Some(self.resolve_instance_alias(s)),
              _ => None,
            })
          } else {
            None
          };

          if let Some(sym) = single_ident_sym
            && let Some(local) = self.lookup_local(sym)
          {
            let text = self.value_to_string(local.value_id);
            let mutability = local.mutability;
            let is_reactive = mutability == Mutability::Yes;

            if is_reactive {
              self.template_bindings.text.push((commands.len(), sym));
            }

            // Reactive bindings MUST push a Text command
            // even when empty — the binding's `cmd_idx`
            // points here and `refresh_bindings` mutates
            // it in place. Skipping for `mut s: str = ""`
            // would slide the index onto `EndElement`.
            if is_reactive || !text.is_empty() {
              commands.push(UiCommand::Text(text));
            }

            idx = close_idx + 1;
            continue;
          }

          // List-rendering fast path:
          // `{arr.map(fn(t) => <body>)}`. Recognized
          // syntactically via token-shape match — lets us
          // keep the per-item template at compile time
          // (a `Vec<ListItemCmd>`) and the runtime simply
          // re-walks it once per element on every
          // state-cell change for `arr`.
          match self.try_extract_list_binding(idx, close_idx) {
            ListItemBinding::Lowered(items_var, item_template) => {
              self.template_bindings.list.push((
                commands.len(),
                ListBinding {
                  items_var,
                  item_template,
                },
              ));

              commands.push(UiCommand::Text(String::new()));
              idx = close_idx + 1;
              continue;
            }
            // A list map whose item shape we can't lower yet
            // (`{item.field}`, a component). Report at the
            // offending node instead of leaking an unconsumed
            // fragment into a misattributed type error.
            ListItemBinding::Unsupported(span) => {
              self.report(ErrorKind::UnsupportedListItem, span);
              idx = close_idx + 1;
              continue;
            }
            ListItemBinding::NotAList => {}
          }

          let closure_name = self.interner.intern(&format!(
            "{TEMPLATE_INTERP_PREFIX}{}",
            self.template_interp_counter
          ));

          self.template_interp_counter += 1;

          let (captures, reactive_deps) =
            self.identify_captures(idx, close_idx, &[]);
          // Foldable only when nothing reactive is referenced — a
          // reactive dep changes at runtime, so it must stay a closure.
          let all_captures_immutable = reactive_deps.is_empty()
            && captures.iter().all(|(_, _, is_mut)| !is_mut);
          let capture_count = 0u32;
          let capture_syms: Vec<Symbol> = reactive_deps;

          // Const-eval baker: replay the body in the outer
          // scope under `const_eval_mode` against a
          // throwaway `Sir`, then stringify the resulting
          // value. AOT has no dispatch path for
          // `bindings.computed`, so a fully-foldable interp
          // MUST be baked here or the `<p>{x+y}</p>` slot
          // never gets a value. Falls through to closure
          // synthesis when anything pushes `Value::Runtime`
          // (function call, struct construct).
          let baked: Option<String> = if all_captures_immutable {
            // Save every field `execute_node` (and its
            // dispatched fold/branch/binop paths) might
            // mutate, so a partial bail can't bleed
            // throwaway state into the outer template walk.
            let throwaway = Sir::new();
            let saved_sir = std::mem::replace(&mut self.sir, throwaway);
            let saved_value_stack = std::mem::take(&mut self.value_stack);
            let saved_ty_stack = std::mem::take(&mut self.ty_stack);
            let saved_sir_values = std::mem::take(&mut self.sir_values);
            let saved_deferred_binops =
              std::mem::take(&mut self.deferred_binops);
            let saved_tuple_ctx = std::mem::take(&mut self.tuple_ctx);
            let saved_expected_ty_stack =
              std::mem::take(&mut self.expected_ty_stack);
            let saved_pending_call_rparen = self.pending_call_rparen.take();
            let saved_pending_decl = self.pending_decl.take();
            let saved_current_function = self.current_function.take();
            let saved_skip_outer = self.skip_until;

            self.const_eval_mode = true;
            self.skip_until = 0;

            let mut body_idx = idx;

            while body_idx < close_idx {
              if body_idx < self.skip_until {
                body_idx += 1;
                continue;
              }

              let header = self.tree.nodes[body_idx];

              self.execute_node(&header, body_idx);

              if self.tuple_ctx.is_empty() && self.pending_call_rparen.is_none()
              {
                self.apply_deferred_binop();
              }

              body_idx += 1;
            }

            self.apply_deferred_binop();

            let baked = self
              .value_stack
              .last()
              .copied()
              .map(|vid| self.value_to_string(vid))
              .filter(|s| !s.is_empty());

            // Restore — mirrors save order above for symmetry.
            self.const_eval_mode = false;
            self.skip_until = saved_skip_outer;
            self.current_function = saved_current_function;
            self.pending_decl = saved_pending_decl;
            self.pending_call_rparen = saved_pending_call_rparen;
            self.expected_ty_stack = saved_expected_ty_stack;
            self.tuple_ctx = saved_tuple_ctx;
            self.deferred_binops = saved_deferred_binops;
            self.sir_values = saved_sir_values;
            self.ty_stack = saved_ty_stack;
            self.value_stack = saved_value_stack;
            self.sir = saved_sir;

            baked
          } else {
            None
          };

          // Baked → skip closure synthesis; the value is
          // constant for the template's lifetime.
          if let Some(text) = baked {
            commands.push(UiCommand::Text(text));
            idx = close_idx + 1;
            continue;
          }

          let str_ty = self.ty_checker.str_type();

          // Save outer state.
          let outer_value_stack = std::mem::take(&mut self.value_stack);
          let outer_ty_stack = std::mem::take(&mut self.ty_stack);
          let outer_sir_values = std::mem::take(&mut self.sir_values);
          let outer_function = self.current_function.take();
          let outer_pending_decl = self.pending_decl.take();
          let saved_skip = self.skip_until;

          // Swap SIR so the closure body emits into a
          // dedicated buffer, drained to `deferred_closures`
          // after the outer fragment finishes.
          let mut closure_sir = Sir::new();
          closure_sir.next_value_id = self.sir.next_value_id;
          // Keep label ids globally unique across closures (see the
          // note at the primary closure-emission site).
          closure_sir.next_label_id = self.sir.next_label_id;
          let outer_sir = std::mem::replace(&mut self.sir, closure_sir);

          let body_start = 1u32;
          let fundef_idx = 0;

          self.sir.emit(Insn::FunDef {
            name: closure_name,
            params: Vec::new(),
            return_ty: str_ty,
            body_start,
            kind: FunctionKind::Closure { capture_count },
            pubness: Pubness::No,
            self_kind: SelfKind::None,
            link_name: None,
            owning_pack: None,
            span: Span::ZERO,
            is_test: false,
          });

          self.push_fun(FunDef {
            name: closure_name,
            params: Vec::new(),
            return_ty: str_ty,
            body_start,
            kind: FunctionKind::Closure { capture_count },
            pubness: Pubness::No,
            type_params: Vec::new(),
            type_param_bounds: Vec::new(),
            bare_fn_param_mask: 0,
            return_type_args: Vec::new(),
            self_kind: SelfKind::None,
            owning_pack: None,
            span: Span::ZERO,
            is_test: false,
          });

          self.current_function = Some(FunCtx {
            name: closure_name,
            return_ty: str_ty,
            fundef_idx,
            has_explicit_return: false,
            has_return_type_annotation: true,
            return_ty_span: Span::ZERO,
            name_span: Span::ZERO,
            pending_return: false,
            scope_depth: self.scope_stack.len(),
            locals_base: self.locals.len(),
          });

          self.push_scope();

          // Drive brace contents through main-loop semantics.
          self.skip_until = 0;

          let mut body_idx = idx;

          while body_idx < close_idx {
            if body_idx < self.skip_until {
              body_idx += 1;
              continue;
            }

            let header = self.tree.nodes[body_idx];

            self.execute_node(&header, body_idx);

            if self.pending_call_rparen == Some(body_idx) {
              self.pending_call_rparen = None;
            }

            if self.tuple_ctx.is_empty() && self.pending_call_rparen.is_none() {
              self.apply_deferred_binop();
            }

            body_idx += 1;
          }

          // Close any ternary branch contexts opened inside
          // the brace before we read the result for Return.
          // Mirrors the `;` close path in `Token::Semicolon`.
          while self
            .branch_stack
            .last()
            .is_some_and(|c| c.kind == BranchKind::Ternary)
          {
            let ctx_idx = self.branch_stack.len() - 1;

            self.emit_branch_sink_store(ctx_idx);

            let ctx = self.branch_stack.pop().unwrap();

            self.sir.emit(Insn::Label { id: ctx.end_label });
            self.emit_branch_sink_load(&ctx);
          }

          self.apply_deferred_binop();
          self.deferred_binops.clear();

          let return_value =
            self.sir_values.last().copied().filter(|v| v.0 != u32::MAX);
          let expr_ty = self.ty_stack.last().copied().unwrap_or(str_ty);

          let str_value = match return_value {
            Some(value) if expr_ty != str_ty => {
              let dst = ValueId(self.sir.next_value_id);
              self.sir.next_value_id += 1;

              Some(self.sir.emit(Insn::ToStr {
                dst,
                src: value,
                src_ty: expr_ty,
              }))
            }
            other => other,
          };

          self.emit_return_drops();

          self.sir.emit(Insn::Return {
            value: str_value,
            ty_id: str_ty,
          });

          self.pop_scope();

          // Drain closure SIR into deferred buffer; restore
          // outer SIR.
          let closure_sir = std::mem::replace(&mut self.sir, outer_sir);

          self.sir.next_value_id = closure_sir.next_value_id;
          self.sir.next_label_id = closure_sir.next_label_id;
          self.deferred_closures.extend(closure_sir.instructions);
          self
            .deferred_closure_node_idxs
            .extend(closure_sir.node_idxs);

          // Restore outer state.
          self.current_function = outer_function;
          self.pending_decl = outer_pending_decl;
          self.skip_until = saved_skip;
          self.value_stack = outer_value_stack;
          self.ty_stack = outer_ty_stack;
          self.sir_values = outer_sir_values;

          // Reactive or non-foldable interp: placeholder
          // Text + binding entry for runtime refresh.
          self.template_bindings.computed.push((
            commands.len(),
            ComputedBinding {
              closure_name,
              captures: capture_syms,
            },
          ));

          commands.push(UiCommand::Text(String::new()));

          idx = close_idx + 1;
        }
        _ => {
          idx += 1;
        }
      }
    }

    // Run text-merging optimization and remap reactive
    // bindings through the resulting index map. Bound text
    // positions are passed through as merge barriers so the
    // runtime's full-replace patch (`*s = new_value`) only
    // overwrites the dynamic value — without that, a static
    // prefix like "clicked " would be merged into the
    // binding's text and clobbered on every update.
    let mut bindings = std::mem::take(&mut self.template_bindings);

    // Carry every reactive cell so codegen reserves a slot for it,
    // including ones no binding displays. Filtered to mutable outer
    // locals: a written `.map` row param resolves to no in-scope local
    // here and drops out, so it never gets a spurious cell.
    bindings.state_vars = self
      .reactive_cells
      .iter()
      .copied()
      .filter(|&sym| {
        self
          .lookup_local(sym)
          .is_some_and(|local| local.mutability == Mutability::Yes)
      })
      .collect();

    if !commands.is_empty() {
      let bound_indices: Vec<usize> = bindings
        .text
        .iter()
        .map(|(idx, _)| *idx)
        .chain(bindings.attrs.iter().map(|(idx, _)| *idx))
        .chain(bindings.computed.iter().map(|(idx, _)| *idx))
        .collect();

      let optimizer = TemplateOptimizer::new();
      let (opt_commands, index_map) =
        optimizer.optimize_with_indices(commands, &bound_indices);

      commands = opt_commands;

      for (cmd_idx, _) in bindings.text.iter_mut() {
        if let Some(&new_idx) = index_map.get(*cmd_idx) {
          *cmd_idx = new_idx;
        }
      }

      for (cmd_idx, _) in bindings.attrs.iter_mut() {
        if let Some(&new_idx) = index_map.get(*cmd_idx) {
          *cmd_idx = new_idx;
        }
      }

      for (cmd_idx, _) in bindings.computed.iter_mut() {
        if let Some(&new_idx) = index_map.get(*cmd_idx) {
          *cmd_idx = new_idx;
        }
      }
    }

    // Prepend any pending stylesheets so they reach the
    // runtime alongside the template's UI commands. Each
    // prepended stylesheet shifts every existing binding
    // index by one — capture the count before the move.
    if !self.pending_styles.is_empty() {
      let shift = self.pending_styles.len();
      let mut styled = std::mem::take(&mut self.pending_styles);

      styled.append(&mut commands);
      commands = styled;

      for (cmd_idx, _) in bindings.text.iter_mut() {
        *cmd_idx += shift;
      }

      for (cmd_idx, _) in bindings.attrs.iter_mut() {
        *cmd_idx += shift;
      }

      for (cmd_idx, _) in bindings.computed.iter_mut() {
        *cmd_idx += shift;
      }
    }

    let template_id = self.values.store_template(self.template_counter);

    self.template_counter += 1;

    self.value_stack.push(template_id);
    self.ty_stack.push(self.ty_checker.template_ty());

    let sir_value = self.sir.emit(Insn::Template {
      id: template_id,
      name: None,
      ty_id: self.ty_checker.template_ty(),
      commands,
      bindings,
    });

    self
      .template_insn_index
      .insert(template_id, self.sir.instructions.len() - 1);
    self.sir_values.push(sir_value);

    // An anonymous fragment that is the body value of a
    // `-> </>` function defines a component: register it so tag
    // position (`<header />`) can splice it. Last write wins —
    // branch-folded bodies leave exactly one live fragment. The
    // `instantiating` guard keeps a component that *uses* another
    // component from re-registering itself with the instance's
    // template.
    if self.instantiating == 0
      && self.pending_var_name.is_none()
      && let Some(ctx) = &self.current_function
      && ctx.return_ty == self.ty_checker.template_ty()
    {
      let name = ctx.name;
      let slot = if std::mem::take(&mut self.saw_slot_tag) {
        Slot::Yes
      } else {
        Slot::No
      };

      // Body-local `mut`s become per-instance state: each use
      // site re-materializes them under synthetic names, so two
      // instances never share a cell.
      let state: Vec<ComponentState> = self
        .current_function
        .as_ref()
        .map(|ctx| ctx.locals_base)
        .map(|base| {
          self.locals[base.min(self.locals.len())..]
            .iter()
            .filter(|local| {
              local.mutability == Mutability::Yes
                && local.local_kind == LocalKind::Variable
            })
            .map(|local| ComponentState {
              name: local.name,
              value_id: local.value_id,
              ty_id: local.ty_id,
            })
            .collect()
        })
        .unwrap_or_default();

      self.component_templates.insert(name, template_id);
      self.component_fragments.insert(
        name,
        ComponentFragment {
          range: (start_idx, end_idx),
          slot,
          state,
        },
      );

      // Export the fragment for cross-module use: a `pub`
      // component's importer re-executes this subtree from its own
      // spliced copy. Non-pub components stay module-local.
      let is_pub = self
        .find_fun(name)
        .is_some_and(|f| f.pubness == Pubness::Yes);

      if is_pub
        && let Some(slice) =
          self.export_tree_slice(start_idx as u32, end_idx as u32)
      {
        self.recorded_component_bodies.push(ExportedComponentBody {
          name,
          slice,
          slot,
        });
      }
    }

    if let Some(var_name) = self.pending_var_name.take() {
      self.sir.emit(Insn::VarDef {
        name: var_name,
        ty_id: self.ty_checker.template_ty(),
        init: Some(template_id),
        mutability: Mutability::No,
        pubness: Pubness::No,
      });

      // Register in locals so later references
      // (e.g., `#render view`) can find the variable.
      let template_ty = self.ty_checker.template_ty();

      self.push_local(Local {
        name: var_name,
        ty_id: template_ty,
        value_id: template_id,
        pubness: Pubness::No,
        mutability: Mutability::No,
        sir_value: Some(sir_value),
        local_kind: LocalKind::Variable,
        auto_drop: AutoDrop::No,
        owning_pack: None,
        span: Span::ZERO,
      });

      if let Some(frame) = self.scope_stack.last_mut() {
        frame.count += 1;
      }

      // Pop the template value from the stacks — it's now
      // stored in the local. Leaving it on the stack would
      // corrupt subsequent function call arg counts.
      self.value_stack.pop();
      self.ty_stack.pop();
      self.sir_values.pop();
    }
  }

  /// Tag registry: maps HTML tag names to UiCommand emissions.
  fn emit_opening_tag(
    &mut self,
    tag: &str,
    attrs: &[Attr],
    self_closing: bool,
    commands: &mut Vec<UiCommand>,
    tag_span: Span,
  ) {
    // An `@event` on a component tag attaches to nothing —
    // components receive events as function props (`on_click:
    // fn()`). Report instead of dropping silently.
    if self
      .interner
      .symbol(tag)
      .is_some_and(|s| self.component_fragments.contains_key(&s))
      && attrs.iter().any(|a| matches!(a, Attr::Event { .. }))
    {
      self.report(ErrorKind::EventOnComponent, tag_span);
    }

    // `<slot />` — splice the children the current instantiation
    // carried, exactly where the component body says. At
    // definition time (no instantiation in flight) it only marks
    // the component as slotted; the registration-time bake is
    // never used for slotted components.
    if tag == "slot" {
      if let Some(slot) = self.pending_slot.last_mut() {
        slot.consumed = true;

        let base = commands.len();
        let slot_cmds = slot.commands.clone();
        let slot_bindings = slot.bindings.clone();

        commands.extend(slot_cmds);
        self.merge_child_bindings(slot_bindings, base);
      } else if self.instantiating == 0 {
        self.saw_slot_tag = true;
      }
      // Instantiating with no slot content (a self-closing use,
      // `<card />`) renders an empty slot — emit nothing.

      return;
    }

    // Parametrized component: re-execute the component's body
    // with this tag's attributes bound to its parameters.
    // Checked before the baked-template path so a component
    // *with* parameters never silently splices its (empty-
    // interp) registration-time bake.
    if let Some((child_cmds, child_bindings)) =
      self.try_instantiate_component(tag, attrs, tag_span)
    {
      let base = commands.len();

      commands.extend(child_cmds);
      self.merge_child_bindings(child_bindings, base);
      return;
    }

    // Component resolution: if the tag name is a local template
    // variable (or a parameter-less component function), inline
    // its commands directly (no wrapping element). Short-circuit
    // before any classification.
    if let Some((child_cmds, child_bindings)) =
      self.try_resolve_template_component(tag)
    {
      let base = commands.len();

      commands.extend(child_cmds);
      self.merge_child_bindings(child_bindings, base);
      return;
    }

    let element_tag = tag_to_element(tag);
    let mut out_attrs: Vec<Attr> = Vec::with_capacity(attrs.len() + 1);

    // Interactive elements get an auto-assigned widget id for
    // event routing; the id goes into the attrs vec as a
    // `data-id` Prop so the DOM bridge (bridge.js) can read it
    // via `e.target.dataset.id` and forward clicks/input
    // events back to the runtime.
    let widget_id: String = match &element_tag {
      ElementTag::Button
      | ElementTag::Input
      | ElementTag::Textarea
      | ElementTag::Select => {
        let wid = self.next_widget_id();

        out_attrs.push(Attr::parse_prop("data-id", &wid.to_string()));

        wid.to_string()
      }
      ElementTag::Img => {
        let id = format!("img_{}", self.template_counter);

        out_attrs.push(Attr::str_prop("data-id", &id));
        id
      }
      _ => {
        let id = format!("{tag}_{}", self.template_counter);

        out_attrs.push(Attr::str_prop("data-id", &id));
        id
      }
    };

    // Copy through Prop/Style/Dynamic attributes. Events are
    // pulled into separate UiCommand::Event commands below.
    for attr in attrs {
      match attr {
        Attr::Prop { .. } | Attr::Style { .. } | Attr::Dynamic { .. } => {
          out_attrs.push(attr.clone());
        }
        Attr::Event { .. } => {}
      }
    }

    // Force self-closing for HTML5 void elements so the renderer
    // doesn't expect an EndElement for them.
    let final_self_closing =
      self_closing || element_tag.is_self_closing_default();

    // Record reactive attribute bindings against the element's
    // command index BEFORE pushing the command (so cmd_idx =
    // commands.len() points at the Element we're about to push).
    let element_cmd_idx = commands.len();

    for attr in &out_attrs {
      if matches!(attr, Attr::Dynamic { .. }) {
        self
          .template_bindings
          .attrs
          .push((element_cmd_idx, attr.clone()));
      }
    }

    commands.push(UiCommand::Element {
      tag: element_tag,
      attrs: out_attrs,
      self_closing: final_self_closing,
    });

    // Emit UiCommand::Event for each @event attribute, routed
    // to the widget id we just assigned.
    for attr in attrs {
      if let Attr::Event {
        event_kind,
        handler,
        ..
      } = attr
      {
        commands.push(UiCommand::Event {
          widget_id: widget_id.clone(),
          event_kind: *event_kind,
          handler: handler.clone(),
        });
      }
    }
  }

  /// If `tag` names a local variable bound to a template value,
  /// return that template's commands for inlining. Otherwise
  /// returns None. Preserves the component-resolution behavior
  /// from the legacy `TagKind::Unknown` path.
  /// Recognize and compile a tier-2 conditional interp. Returns
  /// `false` when the shape doesn't match (not a single reactive
  /// `mut` condition, or no template branches) — the caller falls
  /// through to the general expression path, which folds
  /// compile-time conditions exactly as before.
  fn try_conditional_interp(
    &mut self,
    when_idx: usize,
    close_idx: usize,
    commands: &mut Vec<UiCommand>,
  ) -> bool {
    // Shape: When Ident Question TemplateFragmentStart …
    let cond_idx = when_idx + 1;

    if cond_idx + 2 >= close_idx
      || self.tree.nodes[cond_idx].token != Token::Ident
      || self.tree.nodes[cond_idx + 1].token != Token::Question
      || self.tree.nodes[cond_idx + 2].token != Token::TemplateFragmentStart
    {
      return false;
    }

    let Some(NodeValue::Symbol(var)) = self.node_value(cond_idx) else {
      return false;
    };

    // Only a reactive `mut` swaps at runtime; everything else
    // keeps the compile-time fold.
    let Some(local) = self.lookup_local(var) else {
      return false;
    };

    if local.mutability != Mutability::Yes {
      return false;
    }

    // Conditions are `bool` — no truthiness. An int/str condition
    // is a type error at the condition's span, exactly as in any
    // other condition position.
    let local_ty = local.ty_id;
    let local_value = local.value_id;

    if !matches!(self.ty_checker.resolve_ty(local_ty), Ty::Bool) {
      let span = self.tree.spans[cond_idx];
      let error = self.type_mismatch_error(span, Span::ZERO);

      report_error_with_types(
        error,
        TyNames {
          primary: self.ty_display_name(local_ty).into(),
          secondary: "bool".into(),
        },
      );

      return true;
    }

    let active_is_true = {
      let value_idx = local_value.0 as usize;

      matches!(
        self.values.kinds.get(value_idx),
        Some(Value::Bool)
          if self.values.bools
            [self.values.indices[value_idx] as usize]
      )
    };

    // Split the fragment at the root-level `:` — element depth
    // via open/close tag pairs (`<x>` opens, `</x` and `/>`
    // close).
    let body_start = cond_idx + 3;
    let mut split = None;
    let mut depth = 0i32;
    let mut k = body_start;

    while k < close_idx {
      match self.tree.nodes[k].token {
        Token::LAngle => {
          if self
            .tree
            .nodes
            .get(k + 1)
            .is_some_and(|n| n.token == Token::Slash2)
          {
            depth -= 1;
          } else {
            depth += 1;
          }
        }
        Token::Slash2 if self.tree.nodes[k - 1].token != Token::LAngle => {
          // Self-closing `<x />`.
          depth -= 1;
        }
        Token::Colon if depth == 0 => {
          split = Some(k);

          break;
        }
        _ => {}
      }

      k += 1;
    }

    // `when` always takes both branches — a missing `:` is an
    // error, never an implicit empty branch. An intentionally
    // empty branch is written explicitly (`: <></>`).
    let Some(colon) = split else {
      let span = self.tree.spans[close_idx.min(self.tree.spans.len() - 1)];

      self.report(ErrorKind::ExpectedExpression, span);

      return true;
    };

    let (true_range, false_range) =
      ((body_start, colon), (colon + 1, close_idx));

    let (on_true, true_text) =
      self.capture_conditional_branch(true_range.0, true_range.1);
    let (on_false, false_text) =
      self.capture_conditional_branch(false_range.0, false_range.1);

    let active = if active_is_true { &on_true } else { &on_false };
    let cmd_idx = commands.len();
    let len = active.len();

    commands.extend(active.iter().cloned());
    self.template_bindings.conditional.push(ConditionalBinding {
      cmd_idx,
      len,
      var,
      on_true,
      true_text,
      on_false,
      false_text,
    });

    true
  }

  /// Execute one conditional branch into its own command blob,
  /// rolled back from SIR exactly like a component instantiation
  /// — the blob lives in the binding, not the instruction stream.
  fn capture_conditional_branch(
    &mut self,
    start: usize,
    end: usize,
  ) -> (Vec<UiCommand>, Vec<(usize, Symbol)>) {
    let saved_pending_var = self.pending_var_name.take();
    let saved_styles = std::mem::take(&mut self.pending_styles);
    let saved_bindings = std::mem::take(&mut self.template_bindings);
    let sir_len = self.sir.instructions.len();

    self.instantiating += 1;
    self.execute_template_fragment(start, end);
    self.instantiating -= 1;

    self.value_stack.pop();
    self.ty_stack.pop();
    self.sir_values.pop();

    let mut branch_commands = Vec::new();

    for insn in &self.sir.instructions[sir_len..] {
      if let Insn::Template { commands, .. } = insn {
        branch_commands = commands.clone();
      }
    }

    let captured =
      std::mem::replace(&mut self.template_bindings, saved_bindings);

    self.sir.truncate(sir_len);
    self.pending_var_name = saved_pending_var;
    self.pending_styles = saved_styles;

    (branch_commands, captured.text)
  }

  /// Finish a component used with children: drain the children
  /// stream (and its bindings) built since the opening tag,
  /// instantiate the component with that slot content, and splice
  /// the instance where the component opened. Children are never
  /// silently dropped — unconsumed slot content (a slotless
  /// component, or an instantiation refused by the cycle guard)
  /// appends after whatever the component produced.
  fn close_component_frame(
    &mut self,
    frame: ComponentUseFrame,
    commands: &mut Vec<UiCommand>,
  ) {
    if frame.attrs.iter().any(|a| matches!(a, Attr::Event { .. })) {
      self.report(ErrorKind::EventOnComponent, frame.tag_span);
    }

    let children = commands.split_off(frame.commands_mark);
    let children_bindings = self.drain_children_bindings(frame.commands_mark);
    let tag = self.interner.get(frame.name).to_string();

    self.pending_slot.push(SlotContent {
      commands: children,
      bindings: children_bindings,
      consumed: false,
    });

    let instance =
      self.try_instantiate_component(&tag, &frame.attrs, frame.tag_span);

    let slot = self
      .pending_slot
      .pop()
      .expect("slot stack balanced around instantiation");

    if let Some((child_cmds, child_bindings)) = instance {
      let base = commands.len();

      commands.extend(child_cmds);
      self.merge_child_bindings(child_bindings, base);
    }

    if !slot.consumed && !slot.commands.is_empty() {
      let base = commands.len();

      commands.extend(slot.commands);
      self.merge_child_bindings(slot.bindings, base);
    }
  }

  /// Split the bindings recorded past `commands_mark` out of the
  /// in-progress collection and rebase them to the drained
  /// children stream (index 0 = `commands_mark`).
  fn drain_children_bindings(
    &mut self,
    commands_mark: usize,
  ) -> TemplateBindings {
    let mut children = TemplateBindings::default();

    let text = std::mem::take(&mut self.template_bindings.text);

    for (idx, sym) in text {
      if idx >= commands_mark {
        children.text.push((idx - commands_mark, sym));
      } else {
        self.template_bindings.text.push((idx, sym));
      }
    }

    let attrs = std::mem::take(&mut self.template_bindings.attrs);

    for (idx, attr) in attrs {
      if idx >= commands_mark {
        children.attrs.push((idx - commands_mark, attr));
      } else {
        self.template_bindings.attrs.push((idx, attr));
      }
    }

    let computed = std::mem::take(&mut self.template_bindings.computed);

    for (idx, cb) in computed {
      if idx >= commands_mark {
        children.computed.push((idx - commands_mark, cb));
      } else {
        self.template_bindings.computed.push((idx, cb));
      }
    }

    let list = std::mem::take(&mut self.template_bindings.list);

    for (idx, lb) in list {
      if idx >= commands_mark {
        children.list.push((idx - commands_mark, lb));
      } else {
        self.template_bindings.list.push((idx, lb));
      }
    }

    children
  }

  /// Instantiate a parametrized component for one use site: bind
  /// the tag's attributes to the function's parameters as
  /// compile-time constants, re-execute the body fragment (each
  /// instance draws fresh widget ids), extract the instance's
  /// commands, and roll back everything the instantiation emitted
  /// — the instance lives inline in the parent's stream, never in
  /// SIR. `None` when the tag is not a parametrized component.
  fn try_instantiate_component(
    &mut self,
    tag: &str,
    attrs: &[Attr],
    tag_span: Span,
  ) -> Option<(Vec<UiCommand>, TemplateBindings)> {
    let sym = self.interner.symbol(tag)?;
    let fragment = self.component_fragments.get(&sym)?.clone();
    let (frag_start, frag_end) = fragment.range;

    // Instantiating a component already on the stack (or past the
    // depth cap) can only expand forever — report the cycle with
    // its path and emit nothing for this tag. The error blocks the
    // build, so the dropped instance is never observable.
    if self.instantiation_stack.contains(&sym)
      || self.instantiation_stack.len() >= MAX_COMPONENT_DEPTH
    {
      let chain: Vec<&str> = self
        .instantiation_stack
        .iter()
        .chain(std::iter::once(&sym))
        .map(|s| self.interner.get(*s))
        .collect();

      zo_reporter::report_error_with_detail(
        Error::with_file(
          ErrorKind::CircularComponent,
          tag_span,
          self.current_file_id,
        ),
        zo_reporter::Detail::Cycle(chain.join(" → ").into()),
      );

      return None;
    }

    let params = self.find_fun(sym)?.params.clone();

    if params.is_empty()
      && fragment.slot == Slot::No
      && fragment.state.is_empty()
      && self.pending_slot.is_empty()
      && self.component_templates.contains_key(&sym)
    {
      // A local zero-prop, slot-free, STATELESS component has a
      // baked registration-time template identical for every use —
      // the clone path is cheaper. A component with body `mut`
      // state must instantiate so each use site gets its own cells;
      // a slotted component (or one used with children) must
      // instantiate too, and an imported component has no local
      // bake; all fall through.
      return None;
    }

    self.push_scope();

    for (param_sym, param_ty) in &params {
      let param_name = self.interner.get(*param_sym).to_string();
      let attr = attrs.iter().find(|a| a.name() == param_name);

      let value_id = match attr {
        Some(a) => {
          if let Some(s) = a.as_str() {
            let s = s.to_string();
            let s_sym = self.interner.intern(&s);

            self.values.store_string(s_sym)
          } else if let Some(n) = a.as_num() {
            self.values.store_int(n as u64)
          } else {
            self.report(ErrorKind::InvalidAttributeValue, tag_span);

            let empty = self.interner.intern("");

            self.values.store_string(empty)
          }
        }
        None => {
          // A parameter without a matching attribute — report,
          // then bind the empty string so the instantiation
          // still completes and later errors stay meaningful.
          self.report(ErrorKind::ArgumentCountMismatch, tag_span);

          let empty = self.interner.intern("");

          self.values.store_string(empty)
        }
      };

      self.push_local(Local {
        name: *param_sym,
        ty_id: *param_ty,
        value_id,
        pubness: Pubness::No,
        mutability: Mutability::No,
        sir_value: None,
        local_kind: LocalKind::Constant,
        auto_drop: AutoDrop::No,
        owning_pack: None,
        span: tag_span,
      });
    }

    // The instance's fragment completion must not swallow the
    // parent's in-flight template state: `pending_var_name` would
    // bind the *instance* to the parent's `imu page ::=` (leaving
    // the parent's own template unbound), and `pending_styles`
    // would be consumed by the wrong fragment. Save both; nothing
    // the instantiation emits may stay — SIR is truncated back and
    // the template value popped, the instance exists only as
    // inlined commands.
    let saved_pending_var = self.pending_var_name.take();
    let saved_styles = std::mem::take(&mut self.pending_styles);
    // The instance collects its own bindings from an empty slate;
    // the parent's collected-so-far bindings must survive the
    // nested completion's `mem::take`.
    let saved_bindings = std::mem::take(&mut self.template_bindings);

    // Per-instance state cells: re-materialize each body `mut`
    // under a synthetic name BEFORE the SIR snapshot — the init
    // instructions belong to the enclosing stream (codegen seeds
    // the slot from them), only the fragment's emissions roll
    // back.
    let aliases = self.materialize_instance_state(&fragment.state);

    self.instance_aliases.push(aliases);

    let sir_len = self.sir.instructions.len();

    self.instantiating += 1;
    self.instantiation_stack.push(sym);
    self.execute_template_fragment(frag_start, frag_end);
    self.instantiation_stack.pop();
    self.instantiating -= 1;
    self.instance_aliases.pop();

    self.pending_styles = saved_styles;
    self.pending_var_name = saved_pending_var;
    self.template_bindings = saved_bindings;
    self.pop_scope_no_drops();

    let instance = self.sir.instructions[sir_len..].iter().rev().find_map(
      |insn| match insn {
        Insn::Template {
          commands, bindings, ..
        } => Some((commands.clone(), bindings.clone())),
        _ => None,
      },
    );

    self.sir.truncate(sir_len);

    if instance.is_some() {
      self.value_stack.pop();
      self.ty_stack.pop();
      self.sir_values.pop();
    }

    instance
  }

  /// Re-materialize a component's body `mut`s for one use site:
  /// fresh value cells under synthetic names (`count$3`), init SIR
  /// emitted into the enclosing stream so codegen and the run path
  /// seed each instance's slot, and the alias map the body's
  /// references resolve through. Only scalar state (int / bool /
  /// str) is supported — exactly what the reactive cells model.
  fn materialize_instance_state(
    &mut self,
    state: &[ComponentState],
  ) -> HashMap<Symbol, Symbol> {
    let mut aliases = HashMap::default();

    for entry in state {
      self.instance_counter += 1;

      let synthetic = self.interner.intern(&format!(
        "{}${}",
        self.interner.get(entry.name),
        self.instance_counter
      ));

      let value_idx = entry.value_id.0 as usize;
      let Some(kind) = self.values.kinds.get(value_idx).copied() else {
        continue;
      };
      let payload = self.values.indices[value_idx] as usize;

      let (fresh_value, init_sir) = match kind {
        Value::Int => {
          let value = self.values.ints[payload];
          let dst = ValueId(self.sir.next_value_id);

          self.sir.next_value_id += 1;
          self.sir.emit(Insn::ConstInt {
            dst,
            value,
            ty_id: entry.ty_id,
          });

          (self.values.store_int(value), dst)
        }
        Value::Bool => {
          let value = self.values.bools[payload];
          let dst = ValueId(self.sir.next_value_id);

          self.sir.next_value_id += 1;
          self.sir.emit(Insn::ConstBool {
            dst,
            value,
            ty_id: entry.ty_id,
          });

          (self.values.store_bool(value), dst)
        }
        Value::String => {
          let symbol = self.values.strings[payload];
          let dst = ValueId(self.sir.next_value_id);

          self.sir.next_value_id += 1;
          self.sir.emit(Insn::ConstString {
            dst,
            symbol,
            ty_id: entry.ty_id,
          });

          (self.values.store_string(symbol), dst)
        }
        // Non-scalar body state falls outside the reactive cell
        // model; the body still sees the registration-time value.
        _ => continue,
      };

      self.sir.emit(Insn::VarDef {
        name: synthetic,
        ty_id: entry.ty_id,
        init: Some(init_sir),
        mutability: Mutability::Yes,
        pubness: Pubness::No,
      });
      self.sir.emit(Insn::Store {
        name: synthetic,
        value: init_sir,
        ty_id: entry.ty_id,
      });

      self.push_local(Local {
        name: synthetic,
        ty_id: entry.ty_id,
        value_id: fresh_value,
        pubness: Pubness::No,
        mutability: Mutability::Yes,
        sir_value: Some(init_sir),
        local_kind: LocalKind::Variable,
        auto_drop: AutoDrop::No,
        owning_pack: None,
        span: Span::ZERO,
      });

      if let Some(frame) = self.scope_stack.last_mut() {
        frame.count += 1;
      }

      aliases.insert(entry.name, synthetic);
    }

    aliases
  }

  /// Resolve a body symbol through the live instantiation alias
  /// frames (innermost first) — `count` inside an instance reads
  /// and writes its own `count$N` cell.
  fn resolve_instance_alias(&self, sym: Symbol) -> Symbol {
    for frame in self.instance_aliases.iter().rev() {
      if let Some(&aliased) = frame.get(&sym) {
        return aliased;
      }
    }

    sym
  }

  fn try_resolve_template_component(
    &self,
    tag: &str,
  ) -> Option<(Vec<UiCommand>, TemplateBindings)> {
    let sym = self.interner.symbol(tag)?;

    if let Some(local) = self.lookup_local(sym) {
      let vi = local.value_id.0 as usize;

      if vi < self.values.kinds.len()
        && matches!(self.values.kinds[vi], Value::Template)
      {
        // The `Insn::Template.id` IS the `store_template` ValueId
        // the local binds — match it directly. The old detour
        // compared `id.0` against the per-template *counter*
        // (`values.templates[ti]`), two identity spaces that only
        // align when the template is the program's first value;
        // a `mut count := 0` before the component shifted them
        // apart and the splice silently missed.
        if let Some((child_cmds, bindings)) =
          self.template_commands(local.value_id)
        {
          return Some((child_cmds.clone(), bindings.clone()));
        }
      }
    }

    // Component function: the tag names a `-> </>` function whose
    // body fragment registered in `component_templates`.
    let tpl_id = *self.component_templates.get(&sym)?;
    let (child_cmds, bindings) = self.template_commands(tpl_id)?;

    Some((child_cmds.clone(), bindings.clone()))
  }

  /// The `Insn::Template` payload for `id` — indexed fast path
  /// with a verified hit, linear-scan fallback for any template
  /// emitted outside the recording site.
  fn template_commands(
    &self,
    id: ValueId,
  ) -> Option<(&Vec<UiCommand>, &TemplateBindings)> {
    if let Some(&idx) = self.template_insn_index.get(&id)
      && let Some(Insn::Template {
        id: found,
        commands,
        bindings,
        ..
      }) = self.sir.instructions.get(idx)
      && *found == id
    {
      return Some((commands, bindings));
    }

    self.sir.instructions.iter().find_map(|insn| match insn {
      Insn::Template {
        id: found,
        commands,
        bindings,
        ..
      } if *found == id => Some((commands, bindings)),
      _ => None,
    })
  }

  /// Merge a spliced child template's reactive bindings into the
  /// parent's in-progress collection, every command index offset
  /// to the child's splice position — a nested reactive component
  /// stays reactive instead of silently losing its bindings.
  fn merge_child_bindings(&mut self, child: TemplateBindings, base: usize) {
    for (idx, sym) in child.text {
      self.template_bindings.text.push((base + idx, sym));
    }

    for (idx, attr) in child.attrs {
      self.template_bindings.attrs.push((base + idx, attr));
    }

    for (idx, computed) in child.computed {
      self.template_bindings.computed.push((base + idx, computed));
    }

    for (idx, list) in child.list {
      self.template_bindings.list.push((base + idx, list));
    }
  }

  /// Handle closing tag: emit `UiCommand::EndElement`. The
  /// legacy sentinel-rewriting hack is gone — the Element
  /// model's children are just inline `TextNode` / `Element`
  /// commands between the open and close markers.
  fn close_template_tag(&mut self, commands: &mut Vec<UiCommand>) {
    commands.push(UiCommand::EndElement);
  }

  /// Resolve a local variable to its stringified compile-time
  /// value for eager template embedding. Used by attribute
  /// shorthand (`<img {src} />`) and by attribute string
  /// interpolation (`alt="a picture of '{name}'"`). Returns an
  /// empty string if the symbol does not resolve to a local —
  /// matches the silently-empty semantics of the existing text
  /// interpolation path.
  fn resolve_local_for_template(&self, sym: Symbol) -> String {
    if let Some(local) = self.lookup_local(sym) {
      self.value_to_string(local.value_id)
    } else {
      String::new()
    }
  }

  /// Detect and handle a `{#html expr}` raw HTML splice inside
  /// a template interpolation. Returns `true` when the directive
  /// was recognized and consumed through its closing `}`, in
  /// which case the caller must NOT fall through to the regular
  /// `{expr}` interpolation path. Returns `false` when the
  /// leading tokens do not form a `#html` directive, leaving
  /// `idx` unchanged so the caller can try the normal path.
  ///
  /// Shape (MVP): `#` `Ident("html")` `Ident(src)` where `src`
  /// Detect `arr.map(fn(t) => <body>)` in template interp
  /// position and extract the per-item template recipe.
  ///
  /// - [`ListItemBinding::Lowered`] when the body is a
  ///   supported shape (one wrapping tag with `{item}` text);
  /// - [`ListItemBinding::Unsupported`] when it is a list map
  ///   whose item shape isn't lowerable yet (`{item.field}`, a
  ///   component) — carries the offending node's span;
  /// - [`ListItemBinding::NotAList`] otherwise (caller falls
  ///   through to the general-expression path).
  fn try_extract_list_binding(
    &mut self,
    idx: usize,
    close_idx: usize,
  ) -> ListItemBinding {
    // Token shape: Ident Ident Dot LParen Fn ... RParen
    if close_idx < idx + 6 {
      return ListItemBinding::NotAList;
    }

    let nodes = &self.tree.nodes;

    if nodes[idx].token != Token::Ident
      || nodes[idx + 1].token != Token::Ident
      || nodes[idx + 2].token != Token::Dot
      || nodes[idx + 3].token != Token::LParen
      || nodes[idx + 4].token != Token::Fn
      || nodes[close_idx - 1].token != Token::RParen
    {
      return ListItemBinding::NotAList;
    }

    let items_var = match self.node_value(idx) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return ListItemBinding::NotAList,
    };

    // Method must be `map`.
    let method_sym = match self.node_value(idx + 1) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return ListItemBinding::NotAList,
    };

    if self.interner.get(method_sym) != "map" {
      return ListItemBinding::NotAList;
    }

    // Walk the Fn closure: find the param Ident and the
    // body opener (`=>` followed by a template fragment).
    // The param must be a single
    // Ident inside `(...)`; the body must use the
    // template-fat-arrow opener so we know it produces a
    // fragment.
    let fn_idx = idx + 4;
    let mut walk = fn_idx + 1; // past Fn

    if nodes[walk].token != Token::LParen {
      return ListItemBinding::NotAList;
    }

    walk += 1;

    let item_param = match nodes[walk].token {
      Token::Ident => match self.node_value(walk) {
        Some(NodeValue::Symbol(s)) => s,
        _ => return ListItemBinding::NotAList,
      },
      _ => return ListItemBinding::NotAList,
    };

    walk += 1;

    // Skip an optional `: type` on the first param — for `fn(t)` the
    // next token is `)` or `,`; for `fn(t: str)` it's the type, then
    // `)` or `,`.
    while walk < close_idx
      && nodes[walk].token != Token::RParen
      && nodes[walk].token != Token::Comma
    {
      walk += 1;
    }

    // Optional second param `fn(t, i)` — the captured map index a
    // per-row handler reads via `zo_event_row` (`… todos[i] …`).
    let index_param = if walk < close_idx && nodes[walk].token == Token::Comma {
      walk += 1;

      let captured = match nodes.get(walk).map(|n| n.token) {
        Some(Token::Ident) => match self.node_value(walk) {
          Some(NodeValue::Symbol(s)) => Some(s),
          _ => None,
        },
        _ => None,
      };

      walk += 1;

      // Skip its optional `: type` up to `)`.
      while walk < close_idx && nodes[walk].token != Token::RParen {
        walk += 1;
      }

      captured
    } else {
      None
    };

    if walk >= close_idx || nodes[walk].token != Token::RParen {
      return ListItemBinding::NotAList;
    }

    walk += 1;

    // The arrow's body must be a template (the parser wraps a
    // leading tag in a synthetic fragment) — an expression body
    // (`.map(fn(x) => x + 1)`) is not a list recipe.
    if nodes[walk].token != Token::FatArrow
      || nodes
        .get(walk + 1)
        .is_none_or(|n| n.token != Token::TemplateFragmentStart)
    {
      return ListItemBinding::NotAList;
    }

    walk += 1;

    // Body is from `walk` up to `close_idx - 1` (the
    // RParen of `.map(...)`). An unsupported node reports its
    // own span instead of leaking into a misattributed error.
    let body_end = close_idx - 1;

    // `{item.field}` needs the element struct's field order to map a
    // name to its index; empty for a scalar `[]str` list.
    let field_names = self.list_item_struct_fields(items_var);
    let prop_map = HashMap::default();
    let prop_handlers = HashMap::default();

    // An inline `@click={fn() => …}` handler reads the firing row:
    // `t.field` maps to `todos[zo_event_row()].field`, and a captured
    // map index `i` reads `zo_event_row` directly. Scope both to the
    // recipe build so they never leak into ordinary closures.
    self.list_item_index_param = index_param;
    self.list_item_self = Some((item_param, items_var));

    let built = self.build_item_recipe(
      walk,
      body_end,
      item_param,
      &field_names,
      &prop_map,
      &prop_handlers,
    );

    self.list_item_index_param = None;
    self.list_item_self = None;

    match built {
      Ok(recipe) => ListItemBinding::Lowered(items_var, recipe),
      Err(node) => ListItemBinding::Unsupported(self.tree.spans[node]),
    }
  }

  /// The field names, in declaration order, of the struct element of
  /// the `[]Struct` bound to `items_var` — so a list recipe can map
  /// `{item.field}` to a field index. Empty when `items_var` is not a
  /// list of structs (e.g. a scalar `[]str`).
  fn list_item_struct_fields(&self, items_var: Symbol) -> Vec<Symbol> {
    let Some(ty_id) = self.lookup_local(items_var).map(|l| l.ty_id) else {
      return Vec::new();
    };

    let elem_ty = match self.ty_checker.kind_of_ro(ty_id) {
      Ty::Array(aid) => match self.ty_checker.ty_table.array(aid) {
        Some(arr) => arr.elem_ty,
        None => return Vec::new(),
      },
      _ => return Vec::new(),
    };

    match self.ty_checker.kind_of_ro(elem_ty) {
      Ty::Struct(sid) => match self.ty_checker.ty_table.struct_ty(sid) {
        Some(st) => {
          let st = *st;

          self
            .ty_checker
            .ty_table
            .struct_fields(&st)
            .iter()
            .map(|f| f.name)
            .collect()
        }
        None => Vec::new(),
      },
      _ => Vec::new(),
    }
  }

  /// Walk the closure body's tree nodes and emit `ListItemCmd`s.
  /// Returns `Err(node)` — the offending tree node — when the body
  /// uses a shape not supported yet.
  ///
  /// `prop_map` / `prop_handlers` are empty at the top level. When
  /// inlining a component body, `prop_map` maps each param to the item
  /// field its `name={item.field}` prop binds (so a `{param}` interp
  /// resolves to that field), and `prop_handlers` maps each param to
  /// the synthesized handler its `name={fn() => …}` prop bound (so a
  /// `@event={param}` in the body dispatches that handler).
  fn build_item_recipe(
    &mut self,
    start: usize,
    end: usize,
    item_param: Symbol,
    field_names: &[Symbol],
    prop_map: &HashMap<Symbol, u16>,
    prop_handlers: &HashMap<Symbol, String>,
  ) -> Result<Vec<ListItemCmd>, usize> {
    let mut recipe: Vec<ListItemCmd> = Vec::new();
    let mut idx = start;

    while idx < end {
      let tok = self.tree.nodes[idx].token;

      match tok {
        Token::TemplateFragmentStart => {
          // Synthetic open from parser auto-wrap — skip;
          // the matching close is also synthetic.
          idx += 1;
        }
        Token::TemplateFragmentEnd => {
          idx += 1;
        }
        // A trailing `;` closes a component body's `return …;` —
        // present in an inlined fragment range, no recipe output.
        Token::Semicolon => {
          idx += 1;
        }
        Token::LAngle => {
          // Open or close tag.
          if idx + 1 < end && self.tree.nodes[idx + 1].token == Token::Slash2 {
            // </tag>
            recipe.push(ListItemCmd::EndElement);
            // skip LAngle, Slash2, Ident, RAngle.
            idx += 4;
          } else if idx + 2 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
            && self.tree.nodes[idx + 2].token == Token::RAngle
          {
            // <tag>
            recipe.push(ListItemCmd::Element {
              tag: self.recipe_element_tag(idx + 1)?,
              attrs: Vec::new(),
            });
            idx += 3;
          } else if idx + 6 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
            && self.tree.nodes[idx + 2].token == Token::At
            && self.tree.nodes[idx + 4].token == Token::Eq
            && self.tree.nodes[idx + 5].token == Token::LBrace
            && self.tree.nodes[idx + 6].token == Token::Fn
          {
            // `<tag @event={fn() => …}>` — an inline handler on a
            // list-item control. Synthesize it now (the closure body
            // lowers here, a captured map index `i` reading
            // `zo_event_row`); the runtime dispatches each row's
            // control to it.
            //   At Ident(event) Eq LBrace Fn(…) RBrace RAngle
            let tag = self.recipe_element_tag(idx + 1)?;

            let Some(NodeValue::Symbol(event_sym)) = self.node_value(idx + 3)
            else {
              return Err(idx + 3);
            };

            let mut k = idx + 6;
            let handler = self.closure_attr_handler_name(&mut k);

            if k + 1 >= end
              || self.tree.nodes[k].token != Token::RBrace
              || self.tree.nodes[k + 1].token != Token::RAngle
            {
              return Err(idx + 6);
            }

            let event_kind = zo_ui_protocol::EventKind::from_name(
              self.interner.get(event_sym),
            )
            .unwrap_or(zo_ui_protocol::EventKind::Click);

            recipe.push(ListItemCmd::Element {
              tag,
              attrs: Vec::new(),
            });
            recipe.push(ListItemCmd::Event {
              event_kind,
              handler,
            });

            idx = k + 2;
          } else if idx + 8 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
            && self.tree.nodes[idx + 2].token == Token::At
          {
            // `<tag @event={param}>` — an element with one event
            // handler bound to a component callback prop.
            //   At Ident(event) Eq LBrace Ident(param) RBrace RAngle
            let tag = self.recipe_element_tag(idx + 1)?;

            if self.tree.nodes[idx + 4].token != Token::Eq
              || self.tree.nodes[idx + 5].token != Token::LBrace
              || self.tree.nodes[idx + 6].token != Token::Ident
              || self.tree.nodes[idx + 7].token != Token::RBrace
              || self.tree.nodes[idx + 8].token != Token::RAngle
            {
              return Err(idx + 2);
            }

            let Some(NodeValue::Symbol(event_sym)) = self.node_value(idx + 3)
            else {
              return Err(idx + 3);
            };
            let Some(NodeValue::Symbol(param)) = self.node_value(idx + 6)
            else {
              return Err(idx + 6);
            };
            let Some(handler) = prop_handlers.get(&param) else {
              return Err(idx + 6);
            };

            let event_kind = zo_ui_protocol::EventKind::from_name(
              self.interner.get(event_sym),
            )
            .unwrap_or(zo_ui_protocol::EventKind::Click);

            recipe.push(ListItemCmd::Element {
              tag,
              attrs: Vec::new(),
            });
            recipe.push(ListItemCmd::Event {
              event_kind,
              handler: handler.clone(),
            });

            idx += 9;
          } else if idx + 1 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
            && let Some(NodeValue::Symbol(comp)) = self.node_value(idx + 1)
            && let Some(range) =
              self.component_fragments.get(&comp).map(|f| f.range)
          {
            // Component tag `<Comp name=… …>` — inline its body, with
            // `name={item.field}` props mapped to item fields and
            // `name={fn() => …}` props synthesized to handlers.
            let (frag_start, frag_end) = range;
            let mut props: HashMap<Symbol, u16> = HashMap::default();
            let mut handlers: HashMap<Symbol, String> = HashMap::default();
            let mut a = idx + 2;

            while a < end && self.tree.nodes[a].token == Token::Ident {
              let Some(NodeValue::Symbol(pname)) = self.node_value(a) else {
                return Err(a);
              };

              if a + 3 >= end
                || self.tree.nodes[a + 1].token != Token::Eq
                || self.tree.nodes[a + 2].token != Token::LBrace
              {
                return Err(a);
              }

              // `name={fn() => …}` — a callback prop. Synthesize the
              // handler once (shared across rows; it captures parent
              // state, not the item).
              if self.tree.nodes[a + 3].token == Token::Fn {
                let mut k = a + 3;
                let handler = self.closure_attr_handler_name(&mut k);

                if k >= end || self.tree.nodes[k].token != Token::RBrace {
                  return Err(a + 3);
                }

                handlers.insert(pname, handler);
                a = k + 1;

                continue;
              }

              // `name={item.field}` — post-order field access.
              if a + 6 >= end
                || self.tree.nodes[a + 3].token != Token::Ident
                || self.tree.nodes[a + 4].token != Token::Ident
                || self.tree.nodes[a + 5].token != Token::Dot
                || self.tree.nodes[a + 6].token != Token::RBrace
              {
                return Err(a);
              }

              let Some(NodeValue::Symbol(recv)) = self.node_value(a + 3) else {
                return Err(a + 3);
              };

              if recv != item_param {
                return Err(a + 3);
              }

              let Some(NodeValue::Symbol(fname)) = self.node_value(a + 4)
              else {
                return Err(a + 4);
              };
              let Some(pos) = field_names.iter().position(|f| *f == fname)
              else {
                return Err(a + 4);
              };

              props.insert(pname, pos as u16);
              a += 7;
            }

            let body = self.build_item_recipe(
              frag_start,
              frag_end,
              item_param,
              field_names,
              &props,
              &handlers,
            )?;

            recipe.extend(body);

            // The component is the whole map body — its remaining
            // `>` / `</Comp>` close tokens need no recipe output.
            idx = end;
          } else if idx + 1 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
          {
            // A general attributed element — any mix of static attrs
            // (`class="…"`), item-field-bound attrs (`checked={delete}`)
            // and `@event={callback}`, self-closing or not. The simpler
            // branches above stay as fast paths for bare and
            // single-event tags; this one reuses the same `Attr`
            // builders and `prop_map` / `prop_handlers` they do, so a
            // row control lowers identically whether it stands alone or
            // sits among other attributes.
            let tag = self.recipe_element_tag(idx + 1)?;
            let mut attrs: Vec<zo_ui_protocol::Attr> = Vec::new();
            let mut events: Vec<ListItemCmd> = Vec::new();
            let mut self_closing = false;
            let mut a = idx + 2;

            loop {
              if a >= end {
                return Err(idx);
              }

              match self.tree.nodes[a].token {
                Token::RAngle => {
                  a += 1;
                  break;
                }
                Token::Slash2 => {
                  self_closing = true;
                  a += 1;
                  if a < end && self.tree.nodes[a].token == Token::RAngle {
                    a += 1;
                  }
                  break;
                }
                // `@event={callback}` — bound to a parent-captured
                // handler prop (`prop_handlers`) or to the item's own
                // closure field (`prop_map`), in which case each row
                // dispatches its own stored callback.
                Token::At => {
                  if a + 5 >= end
                    || self.tree.nodes[a + 1].token != Token::Ident
                    || self.tree.nodes[a + 2].token != Token::Eq
                    || self.tree.nodes[a + 3].token != Token::LBrace
                    || self.tree.nodes[a + 4].token != Token::Ident
                    || self.tree.nodes[a + 5].token != Token::RBrace
                  {
                    return Err(a);
                  }

                  let Some(NodeValue::Symbol(event_sym)) =
                    self.node_value(a + 1)
                  else {
                    return Err(a + 1);
                  };
                  let Some(NodeValue::Symbol(param)) = self.node_value(a + 4)
                  else {
                    return Err(a + 4);
                  };

                  let event_kind = zo_ui_protocol::EventKind::from_name(
                    self.interner.get(event_sym),
                  )
                  .unwrap_or(zo_ui_protocol::EventKind::Click);

                  let handler = if let Some(handler) = prop_handlers.get(&param)
                  {
                    handler.clone()
                  } else if let Some(&field) = prop_map.get(&param) {
                    zo_ui_protocol::list_item_closure_handler(field)
                  } else {
                    return Err(a + 4);
                  };

                  events.push(ListItemCmd::Event {
                    event_kind,
                    handler,
                  });
                  a += 6;
                }
                Token::Ident => {
                  let Some(NodeValue::Symbol(name_sym)) = self.node_value(a)
                  else {
                    return Err(a);
                  };
                  let name = self.interner.get(name_sym).to_string();

                  a += 1;

                  if a < end && self.tree.nodes[a].token == Token::Eq {
                    a += 1;
                  }

                  if a < end && self.tree.nodes[a].token == Token::String {
                    let Some(NodeValue::Symbol(val_sym)) = self.node_value(a)
                    else {
                      return Err(a);
                    };

                    let raw = self.interner.get(val_sym).to_string();
                    let value = self.normalise_attr_value(&name, raw);

                    attrs.push(zo_ui_protocol::Attr::parse_prop(&name, &value));
                    a += 1;
                  } else if a + 2 < end
                    && self.tree.nodes[a].token == Token::LBrace
                    && self.tree.nodes[a + 1].token == Token::Ident
                    && self.tree.nodes[a + 2].token == Token::RBrace
                    && let Some(NodeValue::Symbol(param)) =
                      self.node_value(a + 1)
                    && let Some(&field) = prop_map.get(&param)
                  {
                    // `name={param}` bound to an item field
                    // (`checked={delete}`) — carry the field index as a
                    // sentinel value, swapped per row exactly as
                    // `{item.field}` text is.
                    attrs.push(zo_ui_protocol::Attr::str_prop(
                      &name,
                      &zo_ui_protocol::list_item_field_sentinel(field),
                    ));

                    a += 3;
                  } else {
                    return Err(a);
                  }
                }
                _ => return Err(a),
              }
            }

            recipe.push(ListItemCmd::Element { tag, attrs });
            recipe.extend(events);

            if self_closing {
              recipe.push(ListItemCmd::EndElement);
            }

            idx = a;
          } else {
            return Err(idx);
          }
        }
        Token::TemplateText => {
          // Static text inside the template.
          let text = self.text_at(idx);

          if !text.is_empty() {
            recipe.push(ListItemCmd::Text(text));
          }

          idx += 1;
        }
        Token::LBrace => {
          // `{param}` inside an inlined component body — maps to the
          // item field the prop bound.
          if idx + 2 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
            && self.tree.nodes[idx + 2].token == Token::RBrace
            && let Some(NodeValue::Symbol(p)) = self.node_value(idx + 1)
            && let Some(&field) = prop_map.get(&p)
          {
            recipe.push(ListItemCmd::TextFromItemField { field });
            idx += 3;
          }
          // `{item}` — the whole scalar item.
          else if idx + 2 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
            && self.tree.nodes[idx + 2].token == Token::RBrace
            && let Some(NodeValue::Symbol(s)) = self.node_value(idx + 1)
            && s == item_param
          {
            recipe.push(ListItemCmd::TextFromItem);
            idx += 3;
          }
          // `{item.field}` — a struct field, resolved to its index.
          // The tree is post-order, so a field access reads
          // `Ident(recv) Ident(field) Dot`.
          else if idx + 4 < end
            && self.tree.nodes[idx + 1].token == Token::Ident
            && self.tree.nodes[idx + 2].token == Token::Ident
            && self.tree.nodes[idx + 3].token == Token::Dot
            && self.tree.nodes[idx + 4].token == Token::RBrace
            && let Some(NodeValue::Symbol(recv)) = self.node_value(idx + 1)
            && recv == item_param
            && let Some(NodeValue::Symbol(field)) = self.node_value(idx + 2)
            && let Some(pos) = field_names.iter().position(|f| *f == field)
          {
            recipe.push(ListItemCmd::TextFromItemField { field: pos as u16 });
            idx += 5;
          } else {
            return Err(idx);
          }
        }
        _ => {
          return Err(idx);
        }
      }
    }

    Ok(recipe)
  }

  /// The `ElementTag` named at tree node `idx` (a tag-name `Ident`),
  /// or `Err(idx)` when it is not a known element. Shared by the
  /// recipe's bare-tag and event-tag branches.
  fn recipe_element_tag(
    &self,
    idx: usize,
  ) -> Result<zo_ui_protocol::ElementTag, usize> {
    let Some(NodeValue::Symbol(tag_sym)) = self.node_value(idx) else {
      return Err(idx);
    };

    zo_ui_protocol::ElementTag::from_name(self.interner.get(tag_sym)).ok_or(idx)
  }

  /// Resolve a `TemplateText` node to its interned text.
  /// Other token shapes return empty.
  fn text_at(&self, idx: usize) -> String {
    match self.node_value(idx) {
      Some(NodeValue::Symbol(s)) => self.interner.get(s).to_string(),
      _ => String::new(),
    }
  }

  /// `<X>{expr}</X>` HTML-directive interpolation: `expr`
  /// is an immutable local bound to a string value. The source
  /// string is resolved at compile time, parsed by
  /// `html_inline::parse_raw_html`, and spliced into `commands`
  /// at the interpolation site. Malformed directives emit a
  /// diagnostic and still return `true` so the walker advances
  /// past the closing brace.
  fn try_handle_html_directive(
    &mut self,
    idx: &mut usize,
    end_idx: usize,
    commands: &mut Vec<UiCommand>,
    brace_span: Span,
  ) -> bool {
    // Check the leading shape without consuming — if it doesn't
    // match, we return false and the caller uses the normal
    // interpolation path.
    if *idx + 1 >= end_idx
      || self.tree.nodes[*idx].token != Token::Hash
      || self.tree.nodes[*idx + 1].token != Token::Ident
    {
      return false;
    }

    let name_sym = match self.node_value(*idx + 1) {
      Some(NodeValue::Symbol(s)) => s,
      _ => return false,
    };

    if self.interner.get(name_sym) != "html" {
      return false;
    }

    // From here on, we've committed to the directive — any
    // error still returns `true` to advance past the closing
    // brace.
    *idx += 2; // past `#html`

    // Expect a single identifier naming the source string.
    let src_sym =
      if *idx < end_idx && self.tree.nodes[*idx].token == Token::Ident {
        match self.node_value(*idx) {
          Some(NodeValue::Symbol(s)) => {
            *idx += 1;
            Some(s)
          }
          _ => None,
        }
      } else {
        None
      };

    // Walk to the matching closing brace regardless of what's
    // inside — we don't want to leave the walker stranded.
    while *idx < end_idx && self.tree.nodes[*idx].token != Token::RBrace {
      *idx += 1;
    }

    if *idx < end_idx {
      *idx += 1; // past `}`
    }

    let Some(sym) = src_sym else {
      self.report(ErrorKind::ExpectedExpression, brace_span);

      return true;
    };

    // Resolve the source — must be an immutable local bound to
    // a string.
    let Some(local) = self.lookup_local(sym) else {
      self.report(ErrorKind::UndefinedVariable, brace_span);

      return true;
    };

    if local.mutability == Mutability::Yes {
      // MVP: dynamic #html is not yet supported. The error
      // kind is a close-enough semantic fit — a dedicated
      // variant can be added later.
      self.report(ErrorKind::TypeMismatch, brace_span);

      return true;
    }

    let html_source = self.value_to_string(local.value_id);
    let html_commands = crate::html_inline::parse_raw_html(&html_source);

    commands.extend(html_commands);

    true
  }

  /// `true` when `sym` names a mutable local. Used by the
  /// attribute emitters to decide between `Attr::Prop` and
  /// `Attr::Dynamic`.
  fn local_is_mut(&self, sym: Symbol) -> bool {
    self
      .locals
      .iter()
      .rev()
      .find(|l| l.name == sym)
      .map(|l| l.mutability == Mutability::Yes)
      .unwrap_or(false)
  }

  /// Build an `Attr` for a single-identifier attribute source.
  /// Immutable locals produce `Attr::Prop` (eager only);
  /// mutable locals produce `Attr::Dynamic` carrying the
  /// reactive binding metadata alongside the initial value.
  /// Execute an inline closure in attribute position and return
  /// the synthesized handler's name, advancing `idx` past the
  /// closure's subtree. Shared by `@event={fn …}` handlers and
  /// callback props (`on_close={fn …}`) — both lower the closure
  /// to a named handler the runtime dispatches by name.
  fn closure_attr_handler_name(&mut self, idx: &mut usize) -> String {
    let header = self.tree.nodes[*idx];
    let children_end = (header.child_start + header.child_count()) as usize;

    self.execute_closure(*idx, children_end);

    let handler = self
      .value_stack
      .pop()
      .and_then(|vid| {
        let vi = vid.0 as usize;

        if vi < self.values.kinds.len()
          && matches!(self.values.kinds[vi], Value::Closure)
        {
          let ci = self.values.indices[vi] as usize;
          let name = self.values.closures[ci].fun_name;

          Some(self.interner.get(name).to_string())
        } else {
          None
        }
      })
      .unwrap_or_default();

    self.ty_stack.pop();
    self.sir_values.pop();

    *idx = children_end;
    handler
  }

  fn make_attr_from_local(&self, name: &str, sym: Symbol) -> Attr {
    // A callback passed BY NAME — a top-level `fun` or a
    // non-capturing fn-typed local closure (`on_click={add}`).
    // Carry the function's dispatchable name as the prop value so
    // the component body's `@event={param}` resolves it to the
    // real handler, exactly as an inline `on_click={fn() => …}`
    // does. Without this the symbol stringifies to empty (a
    // function is not a `lookup_local`) and the callback is a
    // dead no-op.
    if let Some(handler) = self.prop_callback_name(sym) {
      return Attr::Prop {
        name: name.to_string(),
        value: PropValue::Str(handler),
      };
    }

    let raw = self.resolve_local_for_template(sym);
    let value_str = self.normalise_attr_value(name, raw);
    let initial = PropValue::parse(&value_str);

    if self.local_is_mut(sym) {
      Attr::Dynamic {
        name: name.to_string(),
        var: sym.0,
        initial,
      }
    } else {
      Attr::Prop {
        name: name.to_string(),
        value: initial,
      }
    }
  }

  /// The dispatchable handler name when `sym` names a callback
  /// passed by reference, or `None` for any other symbol.
  ///
  /// A bare function pointer is what the event dispatcher calls,
  /// so only callbacks that ARE one qualify: a top-level `fun`,
  /// or a non-capturing fn-typed local closure. A *capturing*
  /// closure owns a heap environment a bare-name dispatch can't
  /// supply — it is not resolved here (the per-row stored-closure
  /// path handles those via the tagged box).
  fn prop_callback_name(&self, sym: Symbol) -> Option<String> {
    // A local shadows a function. A fn-typed local holding a
    // non-capturing closure dispatches by its lowered name; any
    // other local is data, not a callback.
    if let Some(local) = self.lookup_local(sym) {
      // A non-capturing closure dispatches by its lowered name; a
      // capturing one owns an environment a bare-name dispatch
      // can't supply, and a non-closure local is data, not a
      // callback.
      return self.values.closure_of(local.value_id).and_then(|cv| {
        cv.captures
          .is_empty()
          .then(|| self.interner.get(cv.fun_name).to_string())
      });
    }

    // A top-level function referenced by name.
    if self.has_fun(sym) {
      return Some(self.interner.get(sym).to_string());
    }

    None
  }

  /// Resolve a `Token::InterpString` template attribute value
  /// by walking its pre-parsed `InterpSegment` list. Each
  /// `Literal(sym)` segment contributes its raw text; each
  /// `Variable(sym)` segment contributes the stringified
  /// compile-time value of the matching local.
  fn resolve_interp_string_attr(&self, node_idx: usize) -> String {
    let interp_id = match self.node_value(node_idx) {
      Some(NodeValue::Literal(interp_id)) => interp_id,
      _ => return String::new(),
    };

    let segments = self.literals.interp_segs(interp_id).to_vec();

    let mut out = String::new();

    for seg in segments {
      match seg {
        InterpSegment::Literal(sym) => {
          out.push_str(self.interner.get(sym));
        }
        InterpSegment::Variable(sym) => {
          out.push_str(&self.resolve_local_for_template(sym));
        }
      }
    }

    out
  }

  fn next_widget_id(&mut self) -> u32 {
    let id = self.widget_counter.get();

    self.widget_counter.set(id + 1);

    id
  }
}

/// Outcome of matching `{arr.map(fn(t) => <body>)}` in template
/// interpolation position.
enum ListItemBinding {
  /// Not the list-render form — the caller takes the general
  /// interpolation path.
  NotAList,
  /// A lowerable list: the items var and the per-item recipe.
  Lowered(Symbol, Vec<ListItemCmd>),
  /// The list-render form, but the per-item shape isn't supported
  /// yet (`{item.field}`, a component). Carries the span of the
  /// offending node for the diagnostic.
  Unsupported(Span),
}

/// The kind of control flow branch.
#[derive(Clone, Copy, PartialEq)]
enum BranchKind {
  /// An `if/else` branch.
  If,
  /// A `while` branch.
  While,
  /// A `for` branch.
  For,
  /// A `when ? :` ternary expression.
  Ternary,
  // Short-circuit logical `&&` / `||` intentionally does
  // NOT live on `branch_stack` — its state is on
  // `deferred_short_circuits`. Keeping this enum minimal
  // avoids dead match arms.
}

/// Levenshtein edit distance between two strings — the
/// minimum single-character insertions, deletions, and
/// substitutions to turn one into the other. Drives the
/// "did you mean …?" suggestion; runs only on the cold
/// undefined-name path, so the two-row DP allocation is fine.
fn levenshtein(source: &str, target: &str) -> usize {
  let target: Vec<char> = target.chars().collect();
  let mut prev: Vec<usize> = (0..=target.len()).collect();
  let mut cur: Vec<usize> = vec![0; target.len() + 1];

  for (i, source_char) in source.chars().enumerate() {
    cur[0] = i + 1;

    for (j, &target_char) in target.iter().enumerate() {
      let cost = usize::from(source_char != target_char);

      cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
    }

    std::mem::swap(&mut prev, &mut cur);
  }

  prev[target.len()]
}

/// One side of a type mismatch: a value and its type name.
/// Groups the pair so `report_value_mismatch` stays within
/// the 3-argument budget.
struct MismatchValue<'a> {
  /// SIR value whose source span anchors the caret.
  value: ValueId,
  /// Human display name of the value's type.
  ty_name: &'a str,
}

/// What the default functions of one struct share.
struct StructDefaults {
  /// Name of the struct.
  struct_name: Symbol,
  /// Span the synthesized functions report at.
  fun_span: Span,
  /// Visibility of the struct, which its defaults follow.
  pubness: Pubness,
}

/// The function that returns a struct field's default.
struct FieldDefault {
  /// Name of the field.
  field: Symbol,
  /// Type of the field, which the function returns.
  ty_id: TyId,
  /// First instruction of the function's body.
  body_start: u32,
}

/// The default expression of a struct field.
#[derive(Clone, Copy)]
struct DefaultNode {
  /// Token of the expression's node.
  token: Token,
  /// Tree index of that node.
  node_idx: usize,
  /// Type of the field.
  ty_id: TyId,
  /// Whether a minus sign follows the literal.
  negated: bool,
}

/// The explicit arguments of a call, in order.
struct CallArgs {
  /// SIR value of each argument.
  sirs: Vec<ValueId>,
  /// Type of each argument.
  types: Vec<TyId>,
}

/// One bound of a range loop.
#[derive(Clone, Copy)]
struct RangeBound {
  /// SIR value of the bound.
  value: ValueId,
  /// Type the bound's expression produced.
  ty_id: TyId,
}

/// The counter of a `for` loop: the variable of the range form,
/// the hidden index of the array form.
#[derive(Clone, Copy)]
struct ForCounter {
  /// Local holding the counter.
  name: Symbol,
  /// Integer type of the counter.
  ty_id: TyId,
  /// Local holding the last value of an inclusive range. The
  /// loop leaves on that value instead of stepping past it,
  /// because the type may have no next value.
  inclusive_end: Option<Symbol>,
}

/// Tracks context for a pending control flow branch.
#[derive(Clone)]
struct BranchCtx {
  /// The kind of branch.
  kind: BranchKind,
  /// Source span of the branch construct. A type mismatch
  /// between arm result values reports here, so the
  /// diagnostic points at the offending expression instead
  /// of nowhere.
  span: Span,
  /// The label id for the end of the construct.
  end_label: u32,
  /// The label id for the else block (if only).
  else_label: Option<u32>,
  /// The label for loop start (while only).
  loop_label: Option<u32>,
  /// Whether the branch instruction has been emitted.
  branch_emitted: bool,
  /// The counter a `for` loop steps at the end of each pass
  /// (For only).
  for_counter: Option<ForCounter>,
  /// Scope depth when this context was pushed. RBrace
  /// only closes control flow at the matching depth to
  /// prevent inner blocks (e.g. `_ => {}` in match arms)
  /// from accidentally consuming outer while/if contexts.
  scope_depth: usize,
  /// Synthetic local receiving each arm's result when
  /// the branch is in expression position. `None` for
  /// statement-position branches. emulates an SSA φ:
  /// each reachable arm `Store`s into this local; the
  /// merge point `Load`s the result and pushes it as
  /// the branch expression's value. see
  /// `PLAN_BRANCH_EXPR_PHI.md`.
  value_sink: Option<Symbol>,
  /// Unified type of all arm producers. set by the
  /// first arm to `Store` into the sink; subsequent
  /// arms unify against it.
  value_sink_ty: Option<TyId>,
  /// SIR value of the first arm's result, captured alongside
  /// `value_sink_ty`. A later arm that fails to unify recovers
  /// its source span as the secondary — the grounds pointing
  /// at the type the branch already committed to.
  value_sink_value: Option<ValueId>,
  /// `sir_values.len()` captured when the branch was
  /// pushed. `emit_branch_sink_store` uses this to tell
  /// "this arm produced a new value on top of the stack"
  /// (depth grew) from "this arm was purely statements
  /// and the stack top is stale outer state from BEFORE
  /// the branch" (depth unchanged). Without this guard,
  /// a statement-position if inside a non-unit function
  /// (which `mint_branch_sink_if_expr_position`
  /// eagerly allocates a sink for) pops whatever sat on
  /// the stack — typically the enclosing while's
  /// condition bool — and silently corrupts the parent
  /// construct.
  stack_depth_at_entry: u32,
}

/// Tracks context when compiling inside a function
#[derive(Clone)]
struct FunCtx {
  pub(crate) name: Symbol,
  pub(crate) return_ty: TyId,
  pub(crate) fundef_idx: usize,
  pub(crate) has_explicit_return: bool,
  /// True when the function declaration has `-> Type`.
  pub(crate) has_return_type_annotation: bool,
  /// Span of the `-> Type` annotation. Secondary caret for a
  /// missing-return diagnostic.
  pub(crate) return_ty_span: Span,
  /// Span of the function name identifier. Primary caret for a
  /// missing-return diagnostic.
  pub(crate) name_span: Span,
  /// Set when we see 'return' keyword, cleared when we emit Return insn.
  pub(crate) pending_return: bool,
  /// Scope depth when the function body was entered.
  /// Only close the function at this depth's RBrace.
  pub(crate) scope_depth: usize,
  /// `locals.len()` at body entry — everything past it belongs to
  /// this function. Component registration reads the slice to
  /// capture body-local `mut` state for per-instance cells.
  pub(crate) locals_base: usize,
}

/// Snapshot of the outer fun's state when a nested `fun`
/// takes over. Restored at the nested fun's closing `}`
/// so the outer function body can keep running.
struct SavedOuterFun {
  function: Option<FunCtx>,
  value_stack: Vec<ValueId>,
  ty_stack: Vec<TyId>,
  sir_values: Vec<ValueId>,
  sir: Sir,
  pending_decl: Option<PendingDecl>,
  /// The outer function's reactive cells, restored when the nested
  /// function closes.
  reactive_cells: HashSet<Symbol>,
}

/// True when `path` is an absolute system-library location
/// that dyld resolves through its shared cache.
///
/// @note — on modern macOS, `/usr/lib/libSystem.B.dylib`
/// and similar paths don't exist as on-disk files but
/// resolve correctly at load time via the dyld shared
/// cache. A plain `Path::exists` check rejects them; the
/// linker still emits the right `LC_LOAD_DYLIB` and the OS
/// loader binds the symbols. Linux `/lib/` and `/usr/lib/`
/// paths get the same treatment for parity.
fn is_dyld_resolvable_system_path(path: &str) -> bool {
  path.starts_with("/usr/lib/")
    || path.starts_with("/System/")
    || path.starts_with("/lib/")
    || path.starts_with("/usr/local/lib/")
}

/// Static tag registry — maps HTML tag names directly to
/// `ElementTag`. Unknown tags fall through to
/// `ElementTag::Custom` so the renderer can still stamp them
/// verbatim (and component resolution is attempted one layer up).
/// Resolve a markup tag to its `ElementTag`. Delegates to
/// `ElementTag::from_name` — the single source of truth for the
/// tag table — so new tags never need a second edit here. An empty
/// tag (never produced by the parser) falls back to `Div`.
fn tag_to_element(tag: &str) -> ElementTag {
  ElementTag::from_name(tag).unwrap_or(ElementTag::Div)
}
