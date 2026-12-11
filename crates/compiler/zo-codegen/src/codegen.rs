use zo_codegen_arm::ARM64Gen;
use zo_codegen_backend::{Artifact, Backend, LinkObject, Target, Webviewing};
use zo_codegen_clif::{ClifError, CliftGen};
use zo_codegen_web::{WebError, WebGen};
use zo_interner::{Interner, Symbol};
use zo_module_resolver::{AbstractDef, AbstractImpl};
use zo_sir::Sir;
use zo_ty::{Ty, TyTable};

use rustc_hash::FxHashMap;

/// A program a back end cannot generate code for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodegenError {
  /// The web target met a page it cannot render.
  Web(WebError),
  /// The Cranelift back end met instructions it has no code for.
  /// Never empty.
  Clif(Vec<ClifError>),
}

impl From<WebError> for CodegenError {
  fn from(error: WebError) -> Self {
    Self::Web(error)
  }
}

impl std::fmt::Display for CodegenError {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Web(error) => error.fmt(formatter),
      Self::Clif(errors) => {
        // One line per distinct error: a function that uses an
        // unsupported instruction ten times says so once.
        let mut lines: Vec<String> =
          errors.iter().map(ToString::to_string).collect();

        lines.dedup();
        write!(formatter, "{}", lines.join("\nzo: "))
      }
    }
  }
}

impl std::error::Error for CodegenError {}

/// Optional abstract-state slice plumbed through codegen
/// for the dynamic-dispatch (`any <Abstract>`) pipeline.
/// `defs` enumerates each abstract's methods (the order
/// keys the vtable slot index); `impls` records the
/// concrete-type bindings whose vtables the codegen
/// emits. Threaded only into the ARM backend at present
/// — Cranelift ignores it.
pub struct AbstractState {
  pub defs: FxHashMap<Symbol, AbstractDef>,
  pub impls: FxHashMap<(Symbol, Symbol), AbstractImpl>,
}

/// Concrete backend selected per [`Target`]. The common
/// `generate` path routes through the [`Backend`] trait;
/// ARM-specific post-processing (Mach-O writer, executable
/// bit, asm text) stays on the `ARM64Gen` arm. `ARM64Gen`
/// is ~700 bytes so it's boxed to keep the enum compact —
/// `Concrete` is held briefly on the stack in `make_backend`.
enum Concrete<'a> {
  Arm64(Box<ARM64Gen<'a>>),
  Clift(CliftGen<'a>),
  Web(WebGen),
}

/// Represents the [`Codegen`] dispatcher.
pub struct Codegen {
  target: Target,
  /// Whether `#render` lowers to the webview runtime entry (wry) rather
  /// than the native one (eframe). Set for a `--target webview` build.
  webviewing: Webviewing,
}

impl Codegen {
  /// Creates a new [`Codegen`] instance.
  pub const fn new(target: Target) -> Self {
    Self {
      target,
      webviewing: Webviewing::No,
    }
  }

  /// Select the webview runtime entry for `#render` lowering.
  pub const fn with_webviewing(mut self, webviewing: Webviewing) -> Self {
    self.webviewing = webviewing;
    self
  }

  /// Instantiates the backend matching `self.target`. The
  /// optional `(tys, ty_table)` view enables ARM64Gen's
  /// generic AAPCS FFI fallback — when `Some`, calls to a
  /// `FunctionKind::Intrinsic` symbol that no per-symbol
  /// arm matched are routed through `abi::classify` +
  /// `emit_ffi_call`. CLIF ignores the view (its FFI path
  /// uses Cranelift's own ABI lowering).
  fn make_backend<'a>(
    &self,
    interner: &'a Interner,
    type_view: Option<(&'a [Ty], &'a TyTable)>,
    abstract_state: Option<AbstractState>,
  ) -> Concrete<'a> {
    match self.target {
      Target::Arm64AppleDarwin
      | Target::Arm64UnknownLinuxGnu
      | Target::Arm64AppleIos
      | Target::Arm64AppleIosSim
      | Target::Arm64AppleWatchOsSim => {
        let mut arm = ARM64Gen::new(interner).with_webviewing(self.webviewing);
        if let Some((tys, ty_table)) = type_view {
          arm = arm.with_type_view(tys, ty_table);
        }
        if let Some(state) = abstract_state {
          arm = arm.with_abstract_state(state.defs, state.impls);
        }
        Concrete::Arm64(Box::new(arm))
      }
      Target::X8664AppleDarwin
      | Target::X8664UnknownLinuxGnu
      | Target::X8664PcWindowsMsvc
      | Target::Arm64PcWindowsMsvc
      | Target::Aarch64LinuxAndroid => {
        let mut clift = CliftGen::new(interner, self.target);

        if let Some((tys, ty_table)) = type_view {
          clift = clift.with_type_view(tys, ty_table);
        }

        Concrete::Clift(clift)
      }
      Target::Wasm32UnknownUnknown => todo!("wasm backend not yet wired"),
      Target::Web => Concrete::Web(WebGen::new()),
    }
  }

  /// Generate `sir` with the ARM backend and return the backend
  /// that produced the artifact.
  ///
  /// A conditional branch reaches 1 MiB, and the backend only
  /// learns distances once everything is emitted. When one falls
  /// short, the program is generated a second time with every
  /// conditional branch in its far form. Only a function body past
  /// 1 MiB of machine code pays for the second pass.
  fn generate_arm64<'a>(
    &self,
    mut codegen: ARM64Gen<'a>,
    sir: &Sir,
    type_view: Option<(&'a [Ty], &'a TyTable)>,
  ) -> (ARM64Gen<'a>, Artifact) {
    let artifact = codegen.generate(sir);

    if !codegen.needs_far_branches() {
      return (codegen, artifact);
    }

    let (defs, impls) = codegen.take_abstract_state();
    let interner = codegen.interner();

    let mut far = ARM64Gen::new(interner)
      .with_webviewing(self.webviewing)
      .with_abstract_state(defs, impls)
      .with_far_branches();

    if let Some((tys, ty_table)) = type_view {
      far = far.with_type_view(tys, ty_table);
    }

    let artifact = far.generate(sir);

    (far, artifact)
  }

  /// Run the codegen phase — turn `sir` into a
  /// [`LinkObject`] ready for the linker.
  ///
  /// No I/O happens here; writing the executable is the
  /// linker's job (`zo-linker::link`). The returned
  /// `LinkObject` is the only data that crosses the
  /// codegen → linker phase boundary — every fixup,
  /// symbol table, and entry-point offset the linker
  /// needs is materialized into it.
  ///
  /// ARM produces `LinkObject::Macho` (raw machine code +
  /// symbol/fixup tables for in-process mach-o assembly).
  /// CLIF produces `LinkObject::Object` (a relocatable
  /// object file ready for `cc`).
  pub fn generate(
    self,
    interner: &Interner,
    sir: &Sir,
    type_view: Option<(&[Ty], &TyTable)>,
    abstract_state: Option<AbstractState>,
  ) -> Result<LinkObject, CodegenError> {
    match self.make_backend(interner, type_view, abstract_state) {
      Concrete::Arm64(codegen) => {
        let (codegen, artifact) = self.generate_arm64(*codegen, sir, type_view);

        Ok(LinkObject::Macho(Box::new(
          codegen.into_link_object(artifact),
        )))
      }
      Concrete::Clift(mut codegen) => {
        let artifact = codegen.generate(sir);
        let errors = codegen.take_errors();

        if !errors.is_empty() {
          return Err(CodegenError::Clif(errors));
        }

        Ok(LinkObject::Object(artifact.code))
      }
      Concrete::Web(mut codegen) => {
        let bundle = codegen.generate(interner, sir)?;

        Ok(LinkObject::Web(bundle))
      }
    }
  }

  // TODO: returns `Option<Artifact>`.
  /// Generates the [`Artifact`].
  pub fn generate_artifact(
    &self,
    interner: &Interner,
    sir: &Sir,
    type_view: Option<(&[Ty], &TyTable)>,
    abstract_state: Option<AbstractState>,
  ) -> Artifact {
    match self.make_backend(interner, type_view, abstract_state) {
      Concrete::Arm64(codegen) => {
        self.generate_arm64(*codegen, sir, type_view).1
      }
      Concrete::Clift(mut codegen) => codegen.generate(sir),
      Concrete::Web(_) => {
        unreachable!("web target produces no machine-code artifact")
      }
    }
  }

  // TODO: returns `Option<String>`.
  /// Generates assembly text for display. ARM returns
  /// disassembled ARM64; Cranelift returns CLIF IR text (pre-
  /// machine-code — equivalently useful for debugging the
  /// backend's own decisions, and avoids pulling a disassembler
  /// dep into the CLIF path).
  pub fn generate_asm(
    &self,
    interner: &Interner,
    sir: &Sir,
    type_view: Option<(&[Ty], &TyTable)>,
    abstract_state: Option<AbstractState>,
  ) -> String {
    match self.make_backend(interner, type_view, abstract_state) {
      Concrete::Arm64(mut codegen) => codegen.generate_asm(sir),
      Concrete::Clift(mut codegen) => codegen.generate_asm(sir),
      Concrete::Web(_) => unreachable!("web target produces no assembly"),
    }
  }
}
