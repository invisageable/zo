mod build;
mod repl;
mod run;
mod test;

use crate::args;
use crate::constants::{
  EXIT_CODE_BUNDLE, EXIT_CODE_ERROR, EXIT_CODE_IO, EXIT_CODE_SUCCESS,
  EXIT_CODE_USAGE,
};
use crate::watch;

use zo_error::Error;

use clap::Subcommand;

use std::path::{Path, PathBuf};
use std::{env, process};

pub(crate) trait Handle {
  /// Handles the execution of a command.
  fn handle(&self);
}

/// Why a command stopped. A command returns its failure and
/// [`finish`] turns it into the process's exit, so a value a
/// command owns, a temporary directory above all, is dropped on
/// every path the driver returns from: `process::exit` runs no
/// destructor.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
  /// The program is ill-formed. The reporter already printed
  /// the diagnostics.
  Diagnosed,
  /// Bad or missing command-line arguments.
  Usage(String),
  /// A file or directory could not be read or created.
  Io(String),
  /// The output artifact could not be assembled after a clean
  /// compile.
  Bundle(String),
  /// The program was built and could not be started: no device,
  /// a failed launch, a server that would not serve.
  Launch(String),
  /// The program ran and ended with this exit code, which
  /// becomes the compiler's own.
  Program(i32),
}

impl Failure {
  /// The exit code a script reads from `$?`.
  pub(crate) fn exit_code(&self) -> i32 {
    match self {
      Self::Diagnosed | Self::Launch(_) => EXIT_CODE_ERROR,
      Self::Usage(_) => EXIT_CODE_USAGE,
      Self::Io(_) => EXIT_CODE_IO,
      Self::Bundle(_) => EXIT_CODE_BUNDLE,
      Self::Program(code) => *code,
    }
  }

  /// What the handler prints on stderr. `None` when the
  /// reporter or the program itself already spoke.
  pub(crate) fn message(&self) -> Option<&str> {
    match self {
      Self::Diagnosed | Self::Program(_) => None,
      Self::Usage(message)
      | Self::Io(message)
      | Self::Bundle(message)
      | Self::Launch(message) => Some(message),
    }
  }

  /// Prints the failure's message, if it has one.
  fn report(&self) {
    if let Some(message) = self.message() {
      eprintln!("{message}");
    }
  }
}

impl From<Error> for Failure {
  /// A compiler error reached the reporter before it was
  /// returned, so `?` on a compiler call needs no message.
  fn from(_: Error) -> Self {
    Self::Diagnosed
  }
}

/// Ends the process with the outcome of a command: the one place
/// this crate exits from.
pub(crate) fn finish(outcome: Result<(), Failure>) -> ! {
  let code = match outcome {
    Ok(()) => EXIT_CODE_SUCCESS,
    Err(failure) => {
      failure.report();
      failure.exit_code()
    }
  };

  process::exit(code)
}

/// Drive a one-shot handler either as a single run or as a
/// `--watch` loop, then exit. In a watch session a failure is
/// printed and the loop goes on: the next save may fix it.
/// `args.files[0]` is safe to index — clap enforces
/// `required = true` on the field at parse time.
pub(crate) fn handle_with_watch(
  args: &args::Args,
  mut once: impl FnMut() -> Result<(), Failure>,
) -> ! {
  if !args.watch {
    finish(once());
  }

  let watched = watch::watch_loop(&args.files[0], || match once() {
    Ok(()) => {}
    // A single run hands the code to the shell. A session that
    // goes on has no other way to show it.
    Err(Failure::Program(code)) => {
      eprintln!("zo: the program exited with code {code}");
    }
    Err(failure) => failure.report(),
  });

  finish(watched.map_err(|error| Failure::Launch(format!("watch: {error}"))))
}

/// Build search paths for module resolution: ZO_CORE_PATH
/// env, installed/dev system-pack layout (`core` + `provider`),
/// and the input file's parent directory.
///
/// `ZO_CORE_PATH` replaces the whole standard library, prelude
/// included, and an environment variable can be set by something
/// other than the person at the keyboard. Unless `quiet`, the
/// override is announced so it never applies unseen.
pub(crate) fn search_paths(input: &Path, quiet: bool) -> Vec<PathBuf> {
  let mut paths = Vec::new();

  if let Ok(core_path) = env::var("ZO_CORE_PATH") {
    if !quiet {
      eprintln!("zo: standard library overridden by ZO_CORE_PATH={core_path}");
    }

    paths.push(PathBuf::from(core_path));
  } else {
    paths.extend(zo_host_paths::existing_lib_dirs(
      zo_host_paths::SYSTEM_PACK_ROOTS,
    ));
  }

  if let Some(parent) = input.parent() {
    paths.push(parent.to_path_buf());
  }

  paths
}

/// Reads source from a file.
pub(crate) fn read_source(path: &Path) -> Result<String, Failure> {
  if !path.exists() {
    return Err(Failure::Io(format!(
      "Error: File not found: {}",
      path.display()
    )));
  }

  std::fs::read_to_string(path).map_err(|error| {
    Failure::Io(format!("Error reading file {}: {error}", path.display()))
  })
}

/// Creates a fresh directory under the system temp directory.
/// The name carries a random suffix and only the current user can
/// enter it, so no other local user can guess the path or plant
/// files in it before the compiler writes and runs a binary
/// there. The directory is removed when the handle drops.
pub(crate) fn private_temp_dir(
  prefix: &str,
) -> Result<tempfile::TempDir, Failure> {
  tempfile::Builder::new()
    .prefix(prefix)
    .tempdir()
    .map_err(|error| {
      Failure::Io(format!(
        "Error: cannot create a temporary directory: {error}"
      ))
    })
}

// TODO: add `check` — scan, parse, analyze and report.
// TODO: add `fmt` — format program.

/// Represents a [`Cmd`] enumeration.
#[derive(Debug, Subcommand)]
pub(crate) enum Cmd {
  /// build a program into an executable.
  #[command(long_about = "build a program into an executable.

Examples:
  zo build app.zo                    native executable next to the source
  zo build app.zo --target web       static `public/` web bundle
  zo build app.zo --target webview   double-clickable .app (system webview)")]
  Build(build::Build),
  /// read eval print and loop a program (not implemented yet).
  Repl(repl::Repl),
  /// build and run a program.
  #[command(long_about = "build and run a program.

Examples:
  zo run app.zo                build and run natively
  zo run app.zo --target web   serve the web bundle in the browser
  zo run app.zo --target ios   run in the iOS Simulator")]
  Run(run::Run),
  /// compile and run test functions.
  #[command(long_about = "compile and run test functions.

Examples:
  zo test app.zo   compile and run the program's `test fun`s")]
  Test(test::Test),
}
