//! On-disk bundling for distributable app targets.
//!
//! Turns a linked, ad-hoc-signed Mach-O binary plus the platform
//! runtime dylib into a runnable app container — an `.app` directory
//! for iOS (mobile) and macOS (desktop webview). The compiler calls the
//! iOS path after linking for a mobile `--target`; the driver calls the
//! macOS path when packaging a `--target webview` desktop app.

pub mod ios;
pub mod macos;

#[cfg(test)]
mod tests;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Extension of an app container directory.
const APP_EXTENSION: &str = "app";

/// The reverse-DNS bundle identifier for a program named `name`, e.g.
/// `house.compilords.counter`. Shared by every app container. Apple
/// accepts letters, digits, hyphens and periods in an identifier, so
/// every other character of `name` becomes a hyphen.
pub fn bundle_id(name: &str) -> String {
  let name = name
    .chars()
    .map(|c| match c {
      'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '.' => c,
      _ => '-',
    })
    .collect::<String>();

  format!("house.compilords.{name}")
}

/// Escape `text` for use as XML character data. A program name
/// reaches `Info.plist` as written, and an unescaped `&` or `<`
/// makes a property list the installer refuses.
pub(crate) fn xml_escape(text: &str) -> String {
  let mut escaped = String::with_capacity(text.len());

  for c in text.chars() {
    match c {
      '&' => escaped.push_str("&amp;"),
      '<' => escaped.push_str("&lt;"),
      '>' => escaped.push_str("&gt;"),
      _ => escaped.push(c),
    }
  }

  escaped
}

/// The `.app` container for the program at `binary`: the same
/// path with `.app` appended, or `binary` itself when it already
/// ends in `.app`. Appending keeps a dotted name whole
/// (`my.project` gives `my.project.app`). Replacing the extension
/// would give `my.app`, and the bundler deletes whatever sits at
/// the path it is handed.
pub fn app_bundle_path(binary: &Path) -> PathBuf {
  if binary.extension().is_some_and(|ext| ext == APP_EXTENSION) {
    return binary.to_path_buf();
  }

  let mut path = binary.as_os_str().to_owned();

  path.push(".");
  path.push(APP_EXTENSION);

  PathBuf::from(path)
}

/// Mark a copied executable `rwxr-xr-x` — `fs::copy` drops the bit on
/// some filesystems and the loader refuses a non-executable. Shared by
/// the iOS and macOS bundlers.
pub(crate) fn set_executable(path: &Path) -> io::Result<()> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;

    let mut perms = fs::metadata(path)?.permissions();

    perms.set_mode(0o755);
    fs::set_permissions(path, perms)?;
  }

  Ok(())
}
