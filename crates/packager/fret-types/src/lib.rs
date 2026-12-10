//! Core data structures for the fret build system.
//!
//! Flat, cache-friendly layouts following Data-Oriented Design.

#[cfg(test)]
mod tests;

use std::path::{Component, Path, PathBuf};

/// Central build state that flows through all pipeline stages.
#[derive(Debug)]
pub struct BuildContext {
  /// The parsed project configuration from fret.oz
  pub config: ProjectConfig,
  /// The root directory of the project being built
  pub project_root: PathBuf,
  /// Output directory for build artifacts
  pub output_dir: PathBuf,
  /// Source files discovered during the collection phase
  pub source_files: Vec<PathBuf>,
  /// Compilation flags to pass to zo-compiler
  pub compiler_flags: CompilerFlags,
  /// Build mode (debug/release)
  pub build_mode: BuildMode,
  /// Target triple (e.g., x86_64-unknown-linux-gnu)
  pub target: Target,
}
impl BuildContext {
  /// Create a new build context from project config
  pub fn new(config: ProjectConfig, project_root: PathBuf) -> Self {
    let build_mode = if config.debug_symbols {
      BuildMode::Debug
    } else {
      BuildMode::Release
    };

    // Cargo's `target/` rule, ported to fret's vocabulary:
    // every artifact lives under `<project_root>/program/
    // <profile>/`. The runtime dylib sibling `deps/` is
    // staged by `zo-compiler` itself per its invariant — fret
    // only owns the `program/` root.
    let output_dir = project_root.join("program").join(match build_mode {
      BuildMode::Debug => "debug",
      BuildMode::Release => "release",
    });

    let compiler_flags = CompilerFlags {
      opt_level: config.optimization_level,
      debug_info: config.debug_symbols,
      target: Target::current(),
      raw_flags: Vec::new(),
    };

    Self {
      config,
      project_root,
      output_dir,
      source_files: Vec::new(),
      compiler_flags,
      build_mode,
      target: Target::current(),
    }
  }
}

/// Returns `true` when `name` is usable as a project or binary
/// name. The name becomes a file name in the output directory and
/// a quoted string in `fret.oz`, so it must be one path component
/// with no quote, backslash or control character.
pub fn is_valid_name(name: &str) -> bool {
  !name.is_empty()
    && name != "."
    && name != ".."
    && !name
      .chars()
      .any(|c| matches!(c, '/' | '\\' | '"') || c.is_control())
}

/// Returns `true` when `path` stays inside the directory it is
/// joined to: relative, with no `..` component.
pub fn is_project_relative(path: &Path) -> bool {
  path.components().next().is_some()
    && path
      .components()
      .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Parsed representation of a fret.oz configuration file.
#[derive(Debug)]
pub struct ProjectConfig {
  /// Project name. Satisfies [`is_valid_name`].
  pub name: String,
  /// Project version (semantic versioning)
  pub version: Version,
  /// Relative to the project root. Defaults to "src/main.zo".
  pub entry_point: PathBuf,
  /// Relative to the project root. Defaults to "src".
  pub source_dir: PathBuf,
  /// Defaults to project name. Satisfies [`is_valid_name`].
  pub binary_name: String,
  /// 0-3, passed to zo-compiler.
  pub optimization_level: u8,
  /// Enable debug symbols
  pub debug_symbols: bool,
  /// Project authors
  pub authors: Vec<String>,
  /// Project license
  pub license: Option<String>,
}

/// Semantic version (`major.minor.patch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
  /// Major version number.
  pub major: u16,
  /// Minor version number.
  pub minor: u16,
  /// Patch version number.
  pub patch: u16,
}
impl std::fmt::Display for Version {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
  }
}

/// Flags passed to zo-compiler-orchestrator.
#[derive(Debug)]
pub struct CompilerFlags {
  /// Optimization level (0-3)
  pub opt_level: u8,
  /// Generate debug info
  pub debug_info: bool,
  /// Target architecture
  pub target: Target,
  /// Additional raw flags
  pub raw_flags: Vec<String>,
}
impl Default for CompilerFlags {
  fn default() -> Self {
    Self {
      opt_level: 0,
      debug_info: false,
      target: Target::current(),
      raw_flags: Vec::new(),
    }
  }
}

/// Build mode configuration
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMode {
  Debug,
  Release,
}

/// Native targets that zo-compiler fully supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
  /// Linux on x86_64.
  X86_64Linux,
  /// macOS on x86_64.
  X86_64MacOS,
  /// Windows on x86_64.
  X86_64Windows,
  /// Linux on AArch64.
  Aarch64Linux,
  /// macOS on AArch64 (Apple Silicon).
  Aarch64MacOS,
}
impl Target {
  /// Get the current platform target
  pub fn current() -> Self {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    return Target::X86_64Linux;

    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    return Target::X86_64MacOS;

    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    return Target::X86_64Windows;

    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    return Target::Aarch64Linux;

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    return Target::Aarch64MacOS;

    #[cfg(not(any(
      all(target_arch = "x86_64", target_os = "linux"),
      all(target_arch = "x86_64", target_os = "macos"),
      all(target_arch = "x86_64", target_os = "windows"),
      all(target_arch = "aarch64", target_os = "linux"),
      all(target_arch = "aarch64", target_os = "macos"),
    )))]
    compile_error!("Unsupported target platform");
  }

  /// Always true — kept for forward-compat when non-native
  /// targets (WASM, LLVM IR) are added.
  pub fn is_native(&self) -> bool {
    matches!(
      self,
      Target::X86_64Linux
        | Target::X86_64MacOS
        | Target::X86_64Windows
        | Target::Aarch64Linux
        | Target::Aarch64MacOS
    )
  }

  pub fn output_extension(&self) -> &'static str {
    match self {
      Target::X86_64Linux
      | Target::X86_64MacOS
      | Target::Aarch64Linux
      | Target::Aarch64MacOS => "",
      Target::X86_64Windows => ".exe",
    }
  }

  pub fn triple(&self) -> &'static str {
    match self {
      Target::X86_64Linux => "x86_64-unknown-linux-gnu",
      Target::X86_64MacOS => "x86_64-apple-darwin",
      Target::X86_64Windows => "x86_64-pc-windows-msvc",
      Target::Aarch64Linux => "aarch64-unknown-linux-gnu",
      Target::Aarch64MacOS => "aarch64-apple-darwin",
    }
  }
}

/// Each pipeline stage transforms [`BuildContext`] in place.
pub trait Stage {
  /// Name of this stage for logging/debugging
  fn name(&self) -> &'static str;
  /// Execute this stage, transforming the build context
  fn execute(&self, ctx: &mut BuildContext) -> Result<(), StageError>;
}

/// Errors from pipeline stage execution.
#[derive(Debug)]
pub enum StageError {
  /// IO error (file not found, permissions, etc.)
  Io(std::io::Error),
  /// Configuration parsing error
  ConfigParse(String),
  /// Source collection error
  SourceCollection(String),
  /// Compilation error from zo-compiler
  Compilation(String),
}

impl std::fmt::Display for StageError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      StageError::Io(error) => write!(f, "IO error: {error}"),
      StageError::ConfigParse(error) => {
        write!(f, "Config parse error: {error}")
      }
      StageError::SourceCollection(error) => {
        write!(f, "Source collection error: {error}")
      }
      StageError::Compilation(error) => {
        write!(f, "Compilation error: {error}")
      }
    }
  }
}

impl std::error::Error for StageError {
  fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
    match self {
      StageError::Io(error) => Some(error),
      _ => None,
    }
  }
}

impl From<std::io::Error> for StageError {
  fn from(e: std::io::Error) -> Self {
    StageError::Io(e)
  }
}

/// The pipeline stages for Simple Mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineStage {
  /// Parse fret.oz configuration
  ParseConfig,
  /// Collect source files from source directory
  CollectSources,
  /// Compile all sources to executables
  Compile,
}

/// Produced after a successful build.
#[derive(Debug)]
pub struct BuildArtifact {
  /// Path to the generated binary
  pub binary_path: PathBuf,
  /// Total build time in milliseconds
  pub build_time_ms: u64,
  /// Number of source files compiled
  pub files_compiled: usize,
  /// Total lines of code processed
  pub total_loc: usize,
}
