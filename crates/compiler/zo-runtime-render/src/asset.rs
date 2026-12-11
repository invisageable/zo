//! Shared image-source byte loader for every native runtime.
//!
//! One path for "given a source, get the bytes": an `http(s)://` URL
//! or a local file. Each runtime decodes those bytes its own way (egui
//! into a texture, UIKit into a `UIImage`), but the fetch is identical,
//! so it lives here instead of being duplicated per backend.

#[cfg(feature = "http")]
use std::time::Duration;

/// Bytes for an image source: an `http(s)://` URL via a blocking GET,
/// else a local file read. The caller decodes them.
pub fn load_image_bytes(src: &str) -> Result<Vec<u8>, String> {
  if is_http_url(src) {
    fetch_http(src)
  } else {
    std::fs::read(src).map_err(|error| format!("read error: {error}"))
  }
}

/// Whether `src` is an `http://` or `https://` URL.
fn is_http_url(src: &str) -> bool {
  src.starts_with("http://") || src.starts_with("https://")
}

/// Longest an image fetch may take, from the connection to the
/// last byte. A server that accepts and then stays silent would
/// otherwise hold the loader's one worker thread for ever, and
/// every image queued behind it.
#[cfg(feature = "http")]
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Blocking HTTP GET — fetches the full body into a `Vec`.
#[cfg(feature = "http")]
fn fetch_http(url: &str) -> Result<Vec<u8>, String> {
  fetch_http_within(url, FETCH_TIMEOUT)
}

/// Blocking HTTP GET that gives up after `timeout`.
#[cfg(feature = "http")]
fn fetch_http_within(url: &str, timeout: Duration) -> Result<Vec<u8>, String> {
  let mut response = ureq::get(url)
    .config()
    .timeout_global(Some(timeout))
    .build()
    .call()
    .map_err(|error| format!("http error: {error}"))?;

  response
    .body_mut()
    .read_to_vec()
    .map_err(|error| format!("http read error: {error}"))
}

/// Without the `http` feature (the iOS runtime), URL sources are
/// unreachable — a device loads bundled local assets instead.
#[cfg(not(feature = "http"))]
fn fetch_http(_url: &str) -> Result<Vec<u8>, String> {
  Err("http image sources need the `http` feature".to_string())
}

#[cfg(all(test, feature = "http"))]
mod tests {
  use super::*;

  use std::net::TcpListener;
  use std::time::Instant;

  /// A server that accepts the connection and never answers does
  /// not hold the fetch past its timeout.
  #[test]
  fn fetch_gives_up_on_a_silent_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/image.png", listener.local_addr().unwrap());

    let started = Instant::now();
    let fetched = fetch_http_within(&url, Duration::from_millis(200));

    assert!(fetched.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));

    drop(listener);
  }
}
