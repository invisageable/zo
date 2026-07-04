/// The name of the lexical analysis phase.
pub(crate) const TOKENIZER_NAME: &str = "tokenizer";
/// The name of the syntax analysis phase.
pub(crate) const PARSER_NAME: &str = "parser";
/// The name of the module-resolution / preload phase.
pub(crate) const RESOLVER_NAME: &str = "resolver";
/// Resolver cost bucket: module tokenize + parse + load scans.
pub(crate) const RESOLVER_PARSE_NAME: &str = "resolver:parse";
/// Resolver cost bucket: filesystem path resolution + source
/// reads.
pub(crate) const RESOLVER_RESOLVE_NAME: &str = "resolver:resolve";
/// Resolver cost bucket: precompiled-preload blob read, digest,
/// and decode.
pub(crate) const RESOLVER_BLOB_NAME: &str = "resolver:blob";
/// Resolver cost bucket: per-module semantic analysis.
pub(crate) const RESOLVER_ANALYZE_NAME: &str = "resolver:analyze";
/// Resolver cost bucket: import-world clones + export
/// extraction / folding.
pub(crate) const RESOLVER_IMPORTS_NAME: &str = "resolver:imports";
/// Resolver cost bucket: generic / component body splices.
pub(crate) const RESOLVER_SPLICE_NAME: &str = "resolver:splice";
/// The name of the semantic analysis phase.
pub(crate) const ANALYZER_NAME: &str = "analyzer";
/// The name of the dead-code-elimination pass (mid-end).
pub(crate) const DCE_NAME: &str = "dce";
/// The name of the inlining pass (mid-end).
pub(crate) const INLINE_NAME: &str = "inline";
/// The name of the ownership-check pass (mid-end).
pub(crate) const OWNERSHIP_NAME: &str = "ownership";
/// The name of the code generation phase.
pub(crate) const CODEGEN_NAME: &str = "codegen";
/// The name of the linking phase.
pub(crate) const LINKER_NAME: &str = "linker";
