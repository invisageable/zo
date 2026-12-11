use crate::args;
use crate::cmd;
use crate::cmd::build::bundle_webview_app;
use crate::cmd::{Failure, Handle};
use crate::constants::EXIT_CODE_ERROR;

use zo_bundler::ios::simulator::Simulator;
use zo_compiler::{Analyzed, Compiler};
use zo_runtime::Server;

#[derive(clap::Args, Debug)]
pub(crate) struct Run {
  #[command(flatten)]
  pub(crate) args: args::Args,
  /// The Simulator device for `run --target ios|watchos` — a device
  /// name (e.g. "Apple Vision Pro") or UDID, resolved against the
  /// devices the machine actually has. Omitted: the booted device
  /// wins, else the newest iPhone (or watch, for `watchos`).
  #[arg(long)]
  pub(crate) device: Option<String>,
}

impl Run {
  fn run(&self) -> Result<(), Failure> {
    let Some(input_path) = self.args.files.first() else {
      return Err(Failure::Usage("Error: No input files specified".to_owned()));
    };

    let source = cmd::read_source(input_path)?;
    let search_paths = cmd::search_paths(input_path, self.args.quiet);

    let mut compiler = Compiler::with_search_paths(search_paths);
    compiler.configure_diagnostics(zo_compiler::DiagnosticsConfig {
      format: self.args.format.into(),
      snippet_context: self.args.snippet_context,
      explain_decisions: self.args.explain_decisions,
      use_colors: self.args.use_colors(),
      quiet: self.args.quiet,
    });

    // The webview bundler sets the `webviewing` flag and owns its own
    // analysis (its codegen differs), so it runs before the shared
    // analysis below.
    if self.args.target.is_webview() {
      return self.run_webview(&mut compiler, input_path, &source);
    }

    let (semantic, tokenization, parsing, session, file_table) =
      compiler.analyze_source(&source, input_path);

    let analyzed = Analyzed {
      semantic,
      tokenization,
      parsing,
      session,
      file_table,
    };

    // Every target runs the compiled artifact — `zo run` and `zo build`
    // share one execution semantics. iOS/watchOS and web hand the
    // artifact to their own Runtimer; native compiles to a temp binary
    // and execs it. A `#render` program opens its own window from that
    // binary; a CLI program runs to completion.
    if self.args.target.is_ios() || self.args.target.is_watchos() {
      return self.run_simulator(&mut compiler, &analyzed, input_path);
    }

    if self.args.target.is_web() {
      return self.run_web(&mut compiler, &analyzed);
    }

    // Native: compile to a per-run isolated dir, then exec. The
    // isolation matters — codegen emits `LC_LOAD_DYLIB
    // @loader_path/deps/libzo_runtime.dylib` and the compiler stages
    // the dylib into a sibling `deps/`. A flat shared `temp_dir()`
    // would let one run overwrite the dylib while an earlier run (or a
    // dyld-stuck zombie) still holds it open — wedging the new run in
    // `dyld3::MachOFile::compatibleSlice` indefinitely. A fresh
    // subdirectory per run sidesteps the whole class.
    let run_dir = cmd::private_temp_dir("zo_run_")?;
    let temp_path = run_dir.path().join("a.out");

    compiler.compile_analyzed(
      &analyzed,
      self.args.target.into(),
      &temp_path,
    )?;

    // Run with cwd set to the source file's parent so relative paths in
    // `read_file(...)` etc. resolve against the program's own directory
    // regardless of where `zo run` was invoked from.
    let mut cmd = std::process::Command::new(&temp_path);

    cmd
      .stdin(std::process::Stdio::inherit())
      .stdout(std::process::Stdio::inherit())
      .stderr(std::process::Stdio::inherit());

    if let Some(parent) = input_path.parent()
      && !parent.as_os_str().is_empty()
    {
      cmd.current_dir(parent);
    }

    match cmd.status() {
      Ok(status) if status.success() => Ok(()),
      Ok(status) => {
        Err(Failure::Program(status.code().unwrap_or(EXIT_CODE_ERROR)))
      }
      Err(error) => {
        Err(Failure::Launch(format!("Error executing program: {error}")))
      }
    }
  }

  /// Build the iOS/watchOS `.app` from the already-analyzed program
  /// and hand it to the Simulator: boot, install, launch.
  fn run_simulator(
    &self,
    compiler: &mut Compiler,
    analyzed: &Analyzed,
    input_path: &std::path::Path,
  ) -> Result<(), Failure> {
    let Some(name) = input_path.file_stem().and_then(|s| s.to_str()) else {
      return Err(Failure::Launch(format!(
        "Error: cannot derive an app name from {}",
        input_path.display(),
      )));
    };

    // Resolve the device against the machine's actual simulators
    // before the build — a bad `--device` should fail fast, not after
    // codegen.
    let devices = zo_bundler::ios::device::detect().map_err(|error| {
      Failure::Launch(format!("Error listing Simulator devices: {error}"))
    })?;

    // An empty `--device ""` means auto-select.
    let requested = self.device.as_deref().filter(|name| !name.is_empty());

    let artifact = if self.args.target.is_watchos() {
      zo_bundler::ios::device::Artifact::Watchos
    } else {
      zo_bundler::ios::device::Artifact::Ios
    };

    let device =
      zo_bundler::ios::device::resolve(&devices, requested, artifact)
        .map_err(|error| Failure::Launch(format!("Error: {error}")))?;

    // Build the `.app` into a per-run directory so its path is stable
    // and isolated from concurrent runs.
    let out_dir = cmd::private_temp_dir("zo_run_ios_")?;
    let output_path = out_dir.path().join(name);

    compiler.compile_analyzed(
      analyzed,
      self.args.target.into(),
      &output_path,
    )?;

    let app = zo_bundler::app_bundle_path(&output_path);
    let bundle_id = zo_bundler::bundle_id(name);
    let simulator = Simulator::new(&device.udid);

    if !self.args.quiet {
      eprintln!(
        "Launching on {} ({} {})...",
        device.name, device.os, device.os_version,
      );
    }

    // The Simulator copies the `.app` into the device at install, so
    // the build directory is done once `launch` returns.
    simulator.launch(&app, &bundle_id).map_err(|error| {
      Failure::Launch(format!("Error launching Simulator: {error}"))
    })
  }

  /// Build the `public/` bundle from this analysis, then serve it on
  /// localhost and open the browser. Blocks until the process is
  /// killed (Ctrl-C), like the in-process window paths.
  fn run_web(
    &self,
    compiler: &mut Compiler,
    analyzed: &Analyzed,
  ) -> Result<(), Failure> {
    // Build into a per-run `public/` dir so its path is stable and
    // isolated from concurrent runs.
    let run_dir = cmd::private_temp_dir("zo_run_web_")?;
    let public = run_dir.path().join("public");

    std::fs::create_dir(&public).map_err(|error| {
      Failure::Io(format!("Error creating {}: {error}", public.display()))
    })?;

    compiler.compile_analyzed(analyzed, self.args.target.into(), &public)?;

    let server = Server::new(&public).with_quiet(self.args.quiet.into());

    // `serve` returns only when the server fails: Ctrl-C ends the
    // process inside it, and the directory then stays behind.
    server.serve().map_err(|error| {
      Failure::Launch(format!("Error serving web bundle: {error}"))
    })
  }

  /// Build the webview `.app` from this program, then launch it. Shares
  /// the bundler with `build --target webview`; `run` opens the app
  /// once it is built.
  fn run_webview(
    &self,
    compiler: &mut Compiler,
    input_path: &std::path::Path,
    source: &str,
  ) -> Result<(), Failure> {
    let app = bundle_webview_app(compiler, &self.args, input_path, source)?;

    if !self.args.quiet {
      eprintln!("Launching {}...", app.display());
    }

    std::process::Command::new("open")
      .arg(&app)
      .status()
      .map_err(|error| {
        Failure::Launch(format!("Error launching webview app: {error}"))
      })?;

    Ok(())
  }
}

impl Handle for Run {
  fn handle(&self) {
    cmd::handle_with_watch(&self.args, || self.run());
  }
}
