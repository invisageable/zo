mod sir;
pub mod validator;

pub use sir::{
  BinOp, ComputedBinding, ConditionalBinding, ImportKind, Insn, LinkEntry,
  LinkPath, LinkResolution, LinkSpec, ListBinding, ListItemCmd, LoadSource,
  NurseryKind, Sir, SpawnKind, TemplateBindings, UnOp, is_library_file_name,
};
pub use validator::{ValidationReport, Violation, ViolationKind, validate};
