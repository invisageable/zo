//! Serving the `public/` web bundle to the system browser.
//!
//! `zo run --target web` builds the bundle, then builds a [`Server`]
//! over its directory and calls [`Server::serve`], so the developer
//! never reaches for an external static-file server. The bundle is
//! self-contained (inlined CSS/JS, relative `assets/`), so a plain
//! HTTP/1.1 file server is enough — std only, no framework, in keeping
//! with owning the stack.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::thread;

/// The loopback address the preview server binds. Port `0` lets the OS
/// hand out a free ephemeral port, so concurrent runs never collide.
const LOOPBACK: (&str, u16) = ("127.0.0.1", 0);

/// Plain-text MIME type, used for error bodies.
const TEXT: &str = "text/plain; charset=utf-8";

/// The `404` response body.
const NOT_FOUND: &[u8] = b"404 not found";

/// The `414` response body.
const TOO_LONG: &[u8] = b"414 request line too long";

/// Most bytes read for a request line. A client that never sends
/// a newline would otherwise have the server buffer whatever it
/// sends, for as long as it sends.
const MAX_REQUEST_LINE: u64 = 8 * 1024;

/// Whether [`Server::serve`] opens the system browser on start.
#[derive(Clone, Copy, Default)]
pub enum Browsering {
  /// Open the browser at the served URL — the `zo run --target web`
  /// default.
  #[default]
  Yes,
  /// Serve only; leave the browser alone.
  No,
}

/// Whether [`Server::serve`] prints its serving / Ctrl-C status
/// lines.
#[derive(Clone, Copy, Default)]
pub enum Quiet {
  /// Suppress the status lines — the `--quiet` flag. Request
  /// errors still print.
  Yes,
  /// Print the serving URL and the Ctrl-C hint — the default.
  #[default]
  No,
}

impl From<bool> for Quiet {
  /// Maps a `--quiet` flag (`true` → suppress) to the enum.
  fn from(quiet: bool) -> Self {
    if quiet { Self::Yes } else { Self::No }
  }
}

/// A static file server rooted at one `public/` bundle directory.
#[derive(Clone)]
pub struct Server {
  /// The bundle directory every request resolves against.
  root: PathBuf,
  /// Whether starting the server opens the browser.
  browsering: Browsering,
  /// Whether the serving / Ctrl-C status lines are suppressed.
  quiet: Quiet,
}

impl Server {
  /// A server serving the bundle at `dir`, opening the browser on
  /// start.
  pub fn new(dir: &Path) -> Self {
    Self {
      root: dir.to_path_buf(),
      browsering: Browsering::default(),
      quiet: Quiet::default(),
    }
  }

  /// Override whether starting the server opens the browser.
  pub fn with_browsering(mut self, browsering: Browsering) -> Self {
    self.browsering = browsering;
    self
  }

  /// Override whether the serving / Ctrl-C status lines are
  /// suppressed.
  pub fn with_quiet(mut self, quiet: Quiet) -> Self {
    self.quiet = quiet;
    self
  }

  /// Bind localhost, open the browser, and serve requests until the
  /// process is killed (Ctrl-C) — the same lifetime as the in-process
  /// window paths. Each connection is handled on its own thread so a
  /// slow request can't block the page.
  pub fn serve(&self) -> io::Result<()> {
    let listener = TcpListener::bind(LOOPBACK)?;
    let url = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());

    if let Quiet::No = self.quiet {
      eprintln!("zo web — serving {} at {url}", self.root.display());
      eprintln!("zo web — press Ctrl-C to stop.");
    }

    if let Browsering::Yes = self.browsering {
      Self::open_in_browser(&url);
    }

    Self::install_stop_handler();

    for stream in listener.incoming() {
      match stream {
        Ok(stream) => {
          let server = self.clone();

          thread::spawn(move || {
            if let Err(error) = server.respond_to(stream) {
              eprintln!("zo web — request error: {error}");
            }
          });
        }
        Err(error) => eprintln!("zo web — accept error: {error}"),
      }
    }

    Ok(())
  }

  /// Read one request off the socket and write the response, closing
  /// the connection after.
  fn respond_to(&self, mut stream: TcpStream) -> io::Result<()> {
    let reader = BufReader::new(stream.try_clone()?);

    self.handle(reader, &mut stream)
  }

  /// Map the request path into the bundle and write the file (or a
  /// `404`). Generic over the transport so a test can drive one request
  /// without a socket. Only the request line matters for a static GET
  /// server; the rest is ignored.
  fn handle<R: BufRead, W: Write>(
    &self,
    mut reader: R,
    writer: &mut W,
  ) -> io::Result<()> {
    let mut request_line = String::new();

    Read::take(&mut reader, MAX_REQUEST_LINE).read_line(&mut request_line)?;

    // A line cut at the limit has no newline: its path is not
    // the one the client asked for.
    let is_cut = request_line.len() as u64 == MAX_REQUEST_LINE
      && !request_line.ends_with('\n');

    if is_cut {
      return Self::reply(writer, 414, "URI Too Long", TEXT, TOO_LONG);
    }

    // "GET /path HTTP/1.1" — the path is the second whitespace field.
    let request_path = request_line.split_whitespace().nth(1).unwrap_or("/");

    match self.resolve(request_path) {
      Some(path) => match fs::read(&path) {
        Ok(body) => {
          Self::reply(writer, 200, "OK", Self::content_type(&path), &body)
        }
        Err(_) => Self::reply(writer, 404, "Not Found", TEXT, NOT_FOUND),
      },
      None => Self::reply(writer, 404, "Not Found", TEXT, NOT_FOUND),
    }
  }

  /// Map a request path to a file inside the bundle, or `None` when it
  /// escapes the bundle or is missing. `/` serves `index.html`. Path
  /// traversal (`..`, absolute prefixes) is rejected by keeping only
  /// `Normal` components, and a final canonicalized-containment check
  /// guards against symlink escapes.
  fn resolve(&self, request_path: &str) -> Option<PathBuf> {
    let path = request_path.split(['?', '#']).next().unwrap_or("/");
    let path = if path == "/" { "/index.html" } else { path };

    let mut relative = PathBuf::new();

    for component in Path::new(path).components() {
      match component {
        Component::Normal(part) => relative.push(part),
        Component::RootDir | Component::CurDir => {}
        Component::ParentDir | Component::Prefix(_) => return None,
      }
    }

    let full = self.root.join(relative).canonicalize().ok()?;

    full
      .starts_with(self.root.canonicalize().ok()?)
      .then_some(full)
  }

  /// Write a full HTTP/1.1 response and close the connection.
  fn reply<W: Write>(
    writer: &mut W,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
  ) -> io::Result<()> {
    let header = format!(
      "HTTP/1.1 {status} {reason}\r\n\
       Content-Type: {content_type}\r\n\
       Content-Length: {}\r\n\
       Connection: close\r\n\
       \r\n",
      body.len(),
    );

    writer.write_all(header.as_bytes())?;
    writer.write_all(body)?;
    writer.flush()
  }

  /// The MIME type for a file, keyed off its extension. Covers the
  /// asset kinds a zo web bundle emits; anything else is served as
  /// opaque bytes.
  fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
      Some("html") => "text/html; charset=utf-8",
      Some("css") => "text/css; charset=utf-8",
      Some("js" | "mjs") => "text/javascript; charset=utf-8",
      Some("json") => "application/json; charset=utf-8",
      Some("svg") => "image/svg+xml",
      Some("png") => "image/png",
      Some("jpg" | "jpeg") => "image/jpeg",
      Some("gif") => "image/gif",
      Some("webp") => "image/webp",
      Some("ico") => "image/x-icon",
      Some("woff2") => "font/woff2",
      Some("woff") => "font/woff",
      Some("ttf") => "font/ttf",
      Some("otf") => "font/otf",
      Some("wasm") => "application/wasm",
      Some("txt") => TEXT,
      _ => "application/octet-stream",
    }
  }

  /// Open `url` in the system browser. A failure is non-fatal — the
  /// server keeps running and the URL is already printed.
  fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let command = Command::new("open").arg(url).spawn();

    #[cfg(target_os = "windows")]
    let command = Command::new("cmd").args(["/C", "start", "", url]).spawn();

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let command = Command::new("xdg-open").arg(url).spawn();

    if let Err(error) = command {
      eprintln!("zo web — could not open browser ({error}); visit {url}");
    }
  }

  /// Install a SIGINT (Ctrl-C) handler that prints a short stopping
  /// line and exits with `130` (128 + SIGINT). The default action
  /// already exits promptly; this only adds the word so the serve
  /// session ends cleanly instead of in silence.
  #[cfg(unix)]
  fn install_stop_handler() {
    extern "C" fn on_sigint(_signal: libc::c_int) {
      // Async-signal-safe: one `write(2)` of a fixed byte string,
      // then `_exit` — no allocation and no stdio lock a signal
      // could interrupt mid-hold and deadlock on. The em dash is
      // its UTF-8 bytes (byte strings are ASCII-only).
      const STOPPING: &[u8] = b"\nzo web \xe2\x80\x94 stopping.\n";

      unsafe {
        libc::write(
          libc::STDERR_FILENO,
          STOPPING.as_ptr().cast(),
          STOPPING.len(),
        );
        libc::_exit(130);
      }
    }

    unsafe {
      libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t);
    }
  }

  /// No-op on non-Unix — the platform's default Ctrl-C handling
  /// applies.
  #[cfg(not(unix))]
  fn install_stop_handler() {}
}

#[cfg(test)]
mod tests {
  use super::Server;

  use std::io::Cursor;
  use std::path::{Path, PathBuf};

  /// The committed `samples/serve/` bundle the server tests resolve
  /// against.
  fn bundle() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/serve")
  }

  /// Drive one request through `handle` and return the raw response.
  fn request(path: &str) -> String {
    let server = Server::new(&bundle());
    let line = format!("GET {path} HTTP/1.1\r\n");
    let mut response = Vec::new();

    server
      .handle(Cursor::new(line.into_bytes()), &mut response)
      .expect("handle should not fail");

    String::from_utf8(response).expect("response is UTF-8 in these tests")
  }

  /// A client that sends bytes with no newline gets a `414` once
  /// the limit is read, not a server that reads for ever.
  #[test]
  fn request_line_without_an_end_is_refused() {
    let server = Server::new(&bundle());
    let endless = std::io::BufReader::new(std::io::repeat(b'a'));
    let mut response = Vec::new();

    server
      .handle(endless, &mut response)
      .expect("handle should not fail");

    assert!(response.starts_with(b"HTTP/1.1 414 URI Too Long"));
  }

  #[test]
  fn root_serves_index_html() {
    let response = request("/");

    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.contains("Content-Type: text/html; charset=utf-8"));
    assert!(response.contains("hello from the bundle"));
  }

  #[test]
  fn named_file_serves_with_its_mime() {
    let response = request("/style.css");

    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.contains("Content-Type: text/css; charset=utf-8"));
    assert!(response.contains("rebeccapurple"));
  }

  #[test]
  fn query_string_is_ignored() {
    let response = request("/style.css?v=2");

    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.contains("rebeccapurple"));
  }

  #[test]
  fn missing_file_is_404() {
    let response = request("/nope.js");

    assert!(response.starts_with("HTTP/1.1 404 Not Found"));
    assert!(response.contains("404 not found"));
  }

  #[test]
  fn path_traversal_is_rejected() {
    // `..` must never escape the bundle into the source tree.
    assert!(Server::new(&bundle()).resolve("/../Cargo.toml").is_none());
    assert!(request("/../../etc/passwd").starts_with("HTTP/1.1 404"));
  }

  #[test]
  fn content_type_maps_known_extensions() {
    let cases = [
      ("a.html", "text/html; charset=utf-8"),
      ("a.css", "text/css; charset=utf-8"),
      ("a.js", "text/javascript; charset=utf-8"),
      ("a.png", "image/png"),
      ("a.woff2", "font/woff2"),
      ("a.bin", "application/octet-stream"),
    ];

    for (file, expected) in cases {
      assert_eq!(Server::content_type(Path::new(file)), expected);
    }
  }

  /// Ctrl-C (SIGINT) prints the stopping line and exits with `130`.
  /// Driven through a child process: re-running this test binary with
  /// the guard env installs the handler and blocks; the parent signals
  /// it and checks the exit code and message. The handler `_exit`s, so
  /// it can only be observed across a process boundary.
  #[cfg(unix)]
  #[test]
  fn sigint_prints_stopping_and_exits_130() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const GUARD: &str = "ZO_SERVE_SIGINT_CHILD";
    const TEST: &str = "serve::tests::sigint_prints_stopping_and_exits_130";

    // Child role: arm the handler, announce readiness so the parent
    // signals only once the handler is installed (no fixed-sleep race),
    // then block until SIGINT ends the process. `pause` returns only
    // after a handler that returns; ours `_exit`s.
    if std::env::var_os(GUARD).is_some() {
      Server::install_stop_handler();

      // Direct fd-1 write: the test harness captures `println!`, but the
      // parent reads the raw pipe, so the marker must bypass capture.
      let marker = b"ARMED\n";

      unsafe {
        libc::write(1, marker.as_ptr() as *const libc::c_void, marker.len());
        libc::pause();
      }

      return;
    }

    // Parent role: re-run just this test as a guarded child.
    let exe = std::env::current_exe().expect("test binary path");
    let mut child = Command::new(exe)
      .args(["--exact", TEST])
      .env(GUARD, "1")
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()
      .expect("spawn child");

    // Wait for "ARMED" on a reader thread so the wait is bounded — a
    // child that never arms fails fast instead of hanging the suite.
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel();

    std::thread::spawn(move || {
      for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if line.contains("ARMED") {
          let _ = tx.send(());

          return;
        }
      }
    });

    if rx.recv_timeout(Duration::from_secs(15)).is_err() {
      let _ = child.kill();

      panic!("child never armed the SIGINT handler");
    }

    unsafe {
      libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }

    // Bounded exit wait: poll, and kill the child if it overruns so a
    // lost signal can never hang the harness.
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
      if let Some(status) = child.try_wait().expect("try_wait") {
        break status;
      }

      if Instant::now() > deadline {
        let _ = child.kill();

        panic!("child did not exit after SIGINT");
      }

      std::thread::sleep(Duration::from_millis(20));
    };

    let mut stderr = String::new();

    let _ = child
      .stderr
      .take()
      .expect("child stderr")
      .read_to_string(&mut stderr);

    assert_eq!(status.code(), Some(130), "exit code");
    assert!(
      stderr.contains("stopping"),
      "stderr should carry the stopping line: {stderr}",
    );
  }
}
