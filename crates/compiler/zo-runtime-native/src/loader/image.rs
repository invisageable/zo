//! Async image loader for the native (egui) runtime.
//!
//! Images are decoded on a worker thread to avoid blocking
//! the UI thread. The main thread uploads decoded pixels to
//! the GPU (egui texture constraint) on the frame after the
//! decode completes.
//!
//! ### State Machine
//!
//! ```text
//! Pending --[send LoadRequest]----> Loading
//! Loading --[recv LoadResponse::Ok]-> Decoded
//! Loading --[recv LoadResponse::Err]-> Failed
//! Decoded --[main thread uploads]--> Ready
//! ```
use zo_runtime_render::asset::load_image_bytes;

use eframe::egui;
use rustc_hash::FxHashMap as HashMap;

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Lifecycle of a single image.
pub enum ImageState {
  /// Cache miss — not yet requested.
  Pending,
  /// Worker is reading/decoding.
  Loading,
  /// Decoded pixels, waiting for GPU upload.
  Decoded(egui::ColorImage),
  /// Texture ready to render.
  Ready(egui::TextureHandle),
  /// I/O or decode error.
  Failed(String),
}

/// Main thread → worker thread.
struct LoadRequest {
  src: String,
}

/// Worker thread → main thread.
enum LoadResponse {
  Ok {
    src: String,
    image: egui::ColorImage,
  },
  Err {
    src: String,
    error: String,
  },
}

/// How long an image stays cached after the last frame that drew
/// it. A view that hides an image for a moment gets it back
/// without a second decode; one that never shows it again gives
/// its pixels and its texture back.
const IDLE_TIME: Duration = Duration::from_secs(30);

/// One cached image and the start of the last frame that asked
/// for it.
struct CachedImage {
  /// Where the image is in its lifecycle.
  state: ImageState,
  /// Start of the frame of the last [`ImageLoader::state`] call.
  last_used: Instant,
}

/// Async image loader. Holds a background worker thread,
/// a cache of image states, and channels to communicate
/// with the worker.
pub struct ImageLoader {
  cache: HashMap<String, CachedImage>,
  /// Start of the current frame, set by [`ImageLoader::poll`].
  frame_start: Instant,
  request_tx: mpsc::Sender<LoadRequest>,
  response_rx: mpsc::Receiver<LoadResponse>,
  _worker: thread::JoinHandle<()>,
}

impl ImageLoader {
  /// Creates a new loader and spawns the worker thread.
  pub fn new() -> Self {
    let (request_tx, request_rx) = mpsc::channel::<LoadRequest>();
    let (response_tx, response_rx) = mpsc::channel::<LoadResponse>();

    let worker = thread::spawn(move || {
      worker_loop(request_rx, response_tx);
    });

    Self {
      cache: HashMap::default(),
      frame_start: Instant::now(),
      request_tx,
      response_rx,
      _worker: worker,
    }
  }

  /// Start a frame: drain the worker response channel and
  /// transition matching cache entries to `Decoded` or `Failed`,
  /// then drop the images no frame has drawn for [`IDLE_TIME`].
  /// Call this once per frame before `state()`.
  pub fn poll(&mut self) {
    self.start_frame(Instant::now());
  }

  /// [`ImageLoader::poll`] for a frame that starts at `now`.
  ///
  /// Without the drop the cache would keep the pixels and the
  /// texture of every source the program ever showed: a list
  /// that scrolls through remote images grows for ever.
  fn start_frame(&mut self, now: Instant) {
    self.frame_start = now;

    while let Ok(response) = self.response_rx.try_recv() {
      let (src, state) = match response {
        LoadResponse::Ok { src, image } => (src, ImageState::Decoded(image)),
        LoadResponse::Err { src, error } => (src, ImageState::Failed(error)),
      };

      // Only an image still waiting for its pixels takes them.
      // One dropped while the worker decoded it is not put back,
      // and one loaded twice keeps the texture it already has.
      if let Some(cached) = self.cache.get_mut(&src)
        && matches!(cached.state, ImageState::Loading)
      {
        cached.state = state;
      }
    }

    self
      .cache
      .retain(|_, cached| now.duration_since(cached.last_used) <= IDLE_TIME);
  }

  /// Return the current state for `src`. On first call
  /// (cache miss), sends a `LoadRequest` to the worker
  /// and transitions to `Loading`.
  pub fn state(&mut self, src: &str) -> &mut ImageState {
    if !self.cache.contains_key(src) {
      let cached = CachedImage {
        state: ImageState::Pending,
        last_used: self.frame_start,
      };

      self.cache.insert(src.to_string(), cached);
    }

    let cached = self.cache.get_mut(src).unwrap();

    cached.last_used = self.frame_start;

    let state = &mut cached.state;

    if matches!(state, ImageState::Pending) {
      let req = LoadRequest {
        src: src.to_string(),
      };

      if self.request_tx.send(req).is_ok() {
        *state = ImageState::Loading;
      } else {
        *state = ImageState::Failed("worker thread died".to_string());
      }
    }

    state
  }
}

impl Default for ImageLoader {
  fn default() -> Self {
    Self::new()
  }
}

/// Worker thread body. Reads image files and decodes them,
/// sending results back via `tx`. Exits when `rx` closes.
fn worker_loop(
  rx: mpsc::Receiver<LoadRequest>,
  tx: mpsc::Sender<LoadResponse>,
) {
  while let Ok(req) = rx.recv() {
    let response = decode(&req.src);

    if tx.send(response).is_err() {
      break;
    }
  }
}

/// Read and decode a single image file or URL.
fn decode(src: &str) -> LoadResponse {
  let bytes = match load_image_bytes(src) {
    Ok(bytes) => bytes,
    Err(error) => {
      return LoadResponse::Err {
        src: src.to_string(),
        error,
      };
    }
  };

  let img = match image::load_from_memory(&bytes) {
    Ok(i) => i,
    Err(e) => {
      return LoadResponse::Err {
        src: src.to_string(),
        error: format!("decode error: {e}"),
      };
    }
  };

  let rgba = img.to_rgba8();
  let size = [rgba.width() as usize, rgba.height() as usize];
  let pixels = rgba.as_flat_samples();
  let color_image =
    egui::ColorImage::from_rgba_unmultiplied(size, pixels.as_slice());

  LoadResponse::Ok {
    src: src.to_string(),
    image: color_image,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_initial_state_is_loading_after_first_query() {
    let mut loader = ImageLoader::new();

    // First query → Pending → immediately transitions to
    // Loading (request sent to worker).
    let state = loader.state("/nonexistent.png");

    assert!(matches!(state, ImageState::Loading));
  }

  #[test]
  fn test_nonexistent_file_becomes_failed() {
    let mut loader = ImageLoader::new();

    loader.state("/definitely/does/not/exist.png");

    // Wait for worker to process the request.
    let mut attempts = 0;

    loop {
      loader.poll();

      let state = loader.state("/definitely/does/not/exist.png");

      if matches!(state, ImageState::Failed(_)) {
        break;
      }

      attempts += 1;

      if attempts > 100 {
        panic!("worker never produced a Failed state");
      }

      std::thread::sleep(std::time::Duration::from_millis(10));
    }
  }

  /// An image no frame asks for any more leaves the cache, and
  /// one that is asked for on every frame stays.
  #[test]
  fn test_image_no_frame_draws_is_dropped() {
    let mut loader = ImageLoader::new();

    let start = Instant::now();

    loader.start_frame(start);
    loader.state("/shown/once.png");
    loader.state("/shown/always.png");

    loader.start_frame(start + IDLE_TIME);
    loader.state("/shown/always.png");

    assert_eq!(loader.cache.len(), 2);

    loader.start_frame(start + IDLE_TIME + Duration::from_secs(1));
    loader.state("/shown/always.png");

    assert!(loader.cache.contains_key("/shown/always.png"));
    assert!(!loader.cache.contains_key("/shown/once.png"));
    assert_eq!(loader.cache.len(), 1);
  }

  #[test]
  fn test_same_src_queried_twice_only_loads_once() {
    let mut loader = ImageLoader::new();

    // First query: Pending → Loading (sends request).
    loader.state("/x.png");

    // Second query: still Loading (no new request).
    let state = loader.state("/x.png");

    assert!(matches!(state, ImageState::Loading));
  }
}
