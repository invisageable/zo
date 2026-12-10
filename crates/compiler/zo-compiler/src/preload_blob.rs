//! The precompiled preload cascade — separate compilation of the
//! shipped stdlib. `zo` loads this artifact instead of re-reading,
//! re-parsing, and re-analyzing preload.zo + the cascaded core
//! packs on every invocation.
//!
//! NOT an incremental cache: the blob is a distribution artifact,
//! regenerated only when core's sources (or the compiler) change,
//! and every load fail-opens to the full live cascade.
//!
//! Id stability: the blob loads BEFORE the user file tokenizes.
//! Its interner strings seed the fresh session and its type-
//! checker snapshot restores whole, so every `Symbol` / `TyId`
//! embedded below stays valid as-is; user code interns on top.

use crate::compiler::{ExportRange, ExportedScope};

use zo_interner::{Interner, Symbol};
use zo_module_resolver::ImportedSymbols;
use zo_sir::Insn;
use zo_span::Span;
use zo_ty_checker::TyChecker;

use std::fs;
use std::path::PathBuf;

/// Blob layout version — bump on ANY field change so an old
/// artifact fails the header check instead of misdeserializing.
pub(crate) const BLOB_VERSION: u32 = 1;

/// Artifact file name, next to the shipped `core/` tree.
const BLOB_FILE: &str = "preload.blob";

/// Capture gate: when set, the compile of a load-free program
/// writes the blob after its cascade instead of loading one.
const WRITE_BLOB_ENV: &str = "ZO_WRITE_PRELOAD_BLOB";

/// `true` when this compile captures the blob. Only a development
/// build honours the gate. An environment variable is ambient: a
/// project can set one through a shell hook, and an installed
/// compiler that obeyed it would rewrite the artifact every later
/// compile loads.
pub(crate) fn capture_requested() -> bool {
  cfg!(debug_assertions) && std::env::var_os(WRITE_BLOB_ENV).is_some()
}

/// Escape hatch: when set, loading is skipped and the live
/// cascade always runs (testing / bisection).
pub(crate) const NO_BLOB_ENV: &str = "ZO_NO_PRELOAD_BLOB";

/// The cascade's captured outputs. Field order is the wire
/// layout (postcard encodes structs as their fields in order) —
/// [`PreloadBlobRef`] MUST mirror it field-for-field.
#[derive(serde::Deserialize)]
pub(crate) struct PreloadBlob {
  /// Layout version — see [`BLOB_VERSION`].
  pub version: u32,
  /// Staleness key — see [`core_digest`].
  pub digest: u64,
  /// Interner state at capture; rehydrated on load.
  pub interner: Interner,
  /// Type-checker state at capture.
  pub ty_checker: TyChecker,
  /// The world after the cascade (`DfsCtx::imports`).
  pub imports: ImportedSymbols,
  /// Contribution ranges backing the scopes below.
  pub export_ranges: Vec<ExportRange>,
  /// Exported scope per cascaded module path, key-sorted.
  pub module_table: Vec<(Vec<Symbol>, ExportedScope)>,
  /// preload.zo's composed exported scope (zo's prelude).
  pub preload_exported: ExportedScope,
  /// The cascade's load paths — seed `in_scope_packs` exactly
  /// as a live cascade would.
  pub cascade_loads: Vec<Vec<Symbol>>,
  /// Merged module SIR, spans parallel.
  pub module_sir_instructions: Vec<Insn>,
  pub module_sir_spans: Vec<Span>,
  /// Running value / label counters after the cascade.
  pub module_next_value_id: u32,
  pub module_next_label_id: u32,
  /// Pack symbol → source path, symbol-sorted.
  pub pack_paths: Vec<(Symbol, PathBuf)>,
  /// Module file-table entries in capture order (the capture
  /// compile's entry file excluded). Re-registered in the same
  /// order on load so file ids 1..N match the capture.
  pub files: Vec<(PathBuf, String)>,
}

/// Borrowed mirror of [`PreloadBlob`] for writing. Exists because
/// the interner must never be cloned (its reverse map keys alias
/// its own boxed strings); serializing references sidesteps the
/// copy. Postcard encodes both identically as long as the field
/// order matches [`PreloadBlob`] exactly.
#[derive(serde::Serialize)]
pub(crate) struct PreloadBlobRef<'a> {
  pub version: u32,
  pub digest: u64,
  pub interner: &'a Interner,
  pub ty_checker: &'a TyChecker,
  pub imports: &'a ImportedSymbols,
  pub export_ranges: &'a [ExportRange],
  pub module_table: Vec<(&'a Vec<Symbol>, &'a ExportedScope)>,
  pub preload_exported: &'a ExportedScope,
  pub cascade_loads: Vec<&'a Vec<Symbol>>,
  pub module_sir_instructions: &'a [Insn],
  pub module_sir_spans: &'a [Span],
  pub module_next_value_id: u32,
  pub module_next_label_id: u32,
  pub pack_paths: Vec<(Symbol, &'a PathBuf)>,
  pub files: &'a [(PathBuf, String)],
}

/// The artifact's on-disk location: next to the shipped core
/// tree, resolved exactly like the core sources themselves.
pub(crate) fn blob_path() -> Option<PathBuf> {
  zo_host_paths::first_existing_lib_dir("core").map(|dir| dir.join(BLOB_FILE))
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a(hash: &mut u64, bytes: &[u8]) {
  for &byte in bytes {
    *hash ^= byte as u64;
    *hash = hash.wrapping_mul(FNV_PRIME);
  }
}

/// Staleness key: FNV-1a over the compiler version and every
/// `.zo` source under the shipped `core/` tree, keyed by path
/// relative to it (absolute paths differ across machines) in
/// sorted order. Hand-rolled FNV on purpose — a std/FxHash
/// algorithm change must not silently invalidate every blob.
pub(crate) fn core_digest() -> Option<u64> {
  let dir = zo_host_paths::first_existing_lib_dir("core")?;
  let mut sources: Vec<PathBuf> = Vec::new();
  let mut stack = vec![dir.clone()];

  while let Some(current) = stack.pop() {
    let entries = fs::read_dir(&current).ok()?;

    for entry in entries.flatten() {
      let path = entry.path();

      if path.is_dir() {
        stack.push(path);
      } else if path.extension().is_some_and(|ext| ext == "zo") {
        sources.push(path);
      }
    }
  }

  sources.sort();

  let mut hash = FNV_OFFSET;

  fnv1a(&mut hash, env!("CARGO_PKG_VERSION").as_bytes());

  for path in &sources {
    let relative = path.strip_prefix(&dir).ok()?;

    fnv1a(&mut hash, relative.to_string_lossy().as_bytes());
    fnv1a(&mut hash, &fs::read(path).ok()?);
  }

  Some(hash)
}

/// Loads and validates the artifact. `None` — for ANY reason:
/// missing file, version skew, stale digest, decode failure —
/// means the caller runs the live cascade instead. The loaded
/// interner arrives rehydrated.
pub(crate) fn load() -> Option<PreloadBlob> {
  if std::env::var_os(NO_BLOB_ENV).is_some() || capture_requested() {
    return None;
  }

  let bytes = fs::read(blob_path()?).ok()?;
  let mut blob: PreloadBlob = postcard::from_bytes(&bytes).ok()?;

  if blob.version != BLOB_VERSION || blob.digest != core_digest()? {
    return None;
  }

  blob.interner.rehydrate();

  Some(blob)
}

/// Serializes and writes the artifact. Failure is reported but
/// non-fatal — the compile that captured it already succeeded.
pub(crate) fn write(blob: &PreloadBlobRef<'_>) {
  let Some(path) = blob_path() else {
    eprintln!("preload blob: no core lib directory found");
    return;
  };

  match postcard::to_allocvec(blob) {
    Ok(bytes) => {
      if let Err(error) = fs::write(&path, bytes) {
        eprintln!("preload blob: write to {path:?} failed: {error}");
      } else {
        eprintln!("preload blob: wrote {path:?}");
      }
    }
    Err(error) => eprintln!("preload blob: serialize failed: {error}"),
  }
}
