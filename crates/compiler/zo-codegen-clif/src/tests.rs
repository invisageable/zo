use crate::{ClifError, CliftGen};

use zo_codegen_backend::{Backend, Target};
use zo_interner::{Interner, Symbol};
use zo_sir::{Insn, Sir};
use zo_ty::{SelfKind, TyId};
use zo_value::{FunctionKind, Pubness, ValueId};

/// `s32`, the type of `int`.
const INT_TY: TyId = TyId(8);

/// A function with no parameter that returns an `int`, owned by
/// `pack`, whose body starts at instruction `body_start`.
fn fundef(name: Symbol, pack: Option<Symbol>, body_start: u32) -> Insn {
  Insn::FunDef {
    name,
    params: Vec::new(),
    return_ty: INT_TY,
    body_start,
    kind: FunctionKind::UserDefined,
    pubness: Pubness::No,
    self_kind: SelfKind::None,
    link_name: None,
    owning_pack: pack,
    span: Default::default(),
    is_test: false,
  }
}

/// The two instructions of a body that returns `value`.
fn return_int(value: u64) -> [Insn; 2] {
  [
    Insn::ConstInt {
      dst: ValueId(0),
      value,
      ty_id: INT_TY,
    },
    Insn::Return {
      value: Some(ValueId(0)),
      ty_id: INT_TY,
    },
  ]
}

/// Whether `haystack` holds the bytes of `needle`.
fn holds(haystack: &[u8], needle: &str) -> bool {
  haystack
    .windows(needle.len())
    .any(|window| window == needle.as_bytes())
}

/// Two packs each define `process`. Both are in the object, each
/// under a symbol that names its pack: keyed by the bare name,
/// the second was dropped and every call reached the first.
#[test]
fn same_name_in_two_packs_is_two_functions() {
  let mut interner = Interner::new();

  let process = interner.intern("process");
  let alpha = interner.intern("alpha");
  let beta = interner.intern("beta");

  let mut sir = Sir::new();

  sir.instructions.push(fundef(process, Some(alpha), 1));
  sir.instructions.extend(return_int(42));
  sir.instructions.push(fundef(process, Some(beta), 4));
  sir.instructions.extend(return_int(99));

  let mut codegen = CliftGen::new(&interner, Target::X8664AppleDarwin);
  let artifact = codegen.generate(&sir);

  assert_eq!(codegen.take_errors(), Vec::new());
  assert!(holds(&artifact.code, "alpha.process"));
  assert!(holds(&artifact.code, "beta.process"));
}

/// An instruction the back end has no code for is an error that
/// names it and its function, not a program that exits when it
/// gets there.
#[test]
fn unsupported_instruction_is_an_error() {
  let mut interner = Interner::new();

  let main = interner.intern("main");

  let mut sir = Sir::new();

  sir.instructions.push(fundef(main, None, 1));
  sir.instructions.push(Insn::ArrayPush {
    array: ValueId(0),
    value: ValueId(1),
    ty_id: INT_TY,
    owner: None,
  });

  let mut codegen = CliftGen::new(&interner, Target::X8664AppleDarwin);
  let artifact = codegen.generate(&sir);

  assert_eq!(
    codegen.take_errors(),
    vec![ClifError::Unsupported {
      function: "main".to_owned(),
      instruction: "ArrayPush".to_owned(),
    }],
  );
  assert!(artifact.code.is_empty());
}
