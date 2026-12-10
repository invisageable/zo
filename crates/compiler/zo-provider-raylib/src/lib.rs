//! raylib can't be bound from zo directly: it passes
//! `Texture2D` / `Image` by value, and zo can't build
//! C-packed structs. This shim builds them and forwards.

#[cfg(test)]
mod tests;

use zo_c_abi::HandleTable;

use std::os::raw::{c_char, c_int, c_void};
use std::sync::{Mutex, MutexGuard, PoisonError};

// ===== raylib C structs (native, packed) =====

/// raylib `Vector2` — two `f32`. Passed by value as an HFA.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vector2 {
  x: f32,
  y: f32,
}

/// raylib `Vector3` — three `f32`. Passed by value as an HFA.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Vector3 {
  x: f32,
  y: f32,
  z: f32,
}

/// raylib `Camera3D` — 40 bytes, so AAPCS passes it by hidden
/// pointer, which zo's FFI can't marshal; the shim assembles it
/// from the parts zo can pass.
#[repr(C)]
#[derive(Clone, Copy)]
struct Camera3D {
  position: Vector3,
  target: Vector3,
  up: Vector3,
  fovy: f32,
  projection: c_int,
}

/// raylib `Color` — four 8-bit channels.
#[repr(C)]
#[derive(Clone, Copy)]
struct Color {
  r: u8,
  g: u8,
  b: u8,
  a: u8,
}

/// raylib `Image` — CPU pixel buffer + geometry.
#[repr(C)]
struct Image {
  data: *mut c_void,
  width: c_int,
  height: c_int,
  mipmaps: c_int,
  format: c_int,
}

/// raylib `Texture2D` — GPU texture handle + geometry.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Texture2D {
  /// OpenGL texture id.
  pub(crate) id: u32,
  /// Width in pixels.
  pub(crate) width: c_int,
  /// Height in pixels.
  pub(crate) height: c_int,
  /// Mipmap levels.
  pub(crate) mipmaps: c_int,
  /// Pixel format.
  pub(crate) format: c_int,
}

/// `PixelFormat::PIXELFORMAT_UNCOMPRESSED_R8G8B8A8`.
const PIXELFORMAT_UNCOMPRESSED_R8G8B8A8: c_int = 7;

const WHITE: Color = Color {
  r: 255,
  g: 255,
  b: 255,
  a: 255,
};

/// Decode a zo packed-`int` color into raylib's `Color`.
/// Byte 0 → `r`, …, byte 3 → `a` — the same little-endian
/// mapping the old direct-`Color`-in-a-register binding used,
/// so existing programs render identically.
#[inline]
fn color(c: i64) -> Color {
  Color {
    r: (c & 0xFF) as u8,
    g: ((c >> 8) & 0xFF) as u8,
    b: ((c >> 16) & 0xFF) as u8,
    a: ((c >> 24) & 0xFF) as u8,
  }
}

// ===== system raylib (resolved by build.rs) =====

unsafe extern "C" {
  fn InitWindow(width: c_int, height: c_int, title: *const c_char);
  fn CloseWindow();
  fn WindowShouldClose() -> bool;
  fn ClearBackground(color: Color);
  fn BeginDrawing();
  fn EndDrawing();
  fn SetTargetFPS(fps: c_int);
  fn GetFrameTime() -> f32;
  fn GetFPS() -> c_int;
  fn IsKeyPressed(key: c_int) -> bool;
  fn IsKeyDown(key: c_int) -> bool;
  fn IsKeyUp(key: c_int) -> bool;
  fn GetMousePosition() -> Vector2;
  fn DrawCircle(center_x: c_int, center_y: c_int, radius: f32, color: Color);
  fn DrawCircleV(center: Vector2, radius: f32, color: Color);
  fn DrawRectangle(
    pos_x: c_int,
    pos_y: c_int,
    width: c_int,
    height: c_int,
    color: Color,
  );
  fn DrawRectangleLines(
    pos_x: c_int,
    pos_y: c_int,
    width: c_int,
    height: c_int,
    color: Color,
  );
  fn DrawPixel(pos_x: c_int, pos_y: c_int, color: Color);
  fn DrawText(
    text: *const c_char,
    pos_x: c_int,
    pos_y: c_int,
    font_size: c_int,
    color: Color,
  );
  fn DrawFPS(pos_x: c_int, pos_y: c_int);
  fn BeginMode3D(camera: Camera3D);
  fn EndMode3D();
  fn DrawCube(
    position: Vector3,
    width: f32,
    height: f32,
    length: f32,
    color: Color,
  );
  fn DrawCubeWires(
    position: Vector3,
    width: f32,
    height: f32,
    length: f32,
    color: Color,
  );
  fn DrawSphere(center: Vector3, radius: f32, color: Color);
  fn DrawPlane(center: Vector3, size: Vector2, color: Color);
  fn DrawGrid(slices: c_int, spacing: f32);
  fn LoadTextureFromImage(image: Image) -> Texture2D;
  fn UpdateTexture(texture: Texture2D, pixels: *const c_void);
  fn DrawTexture(texture: Texture2D, pos_x: c_int, pos_y: c_int, tint: Color);
  fn UnloadTexture(texture: Texture2D);
}

// ===== Window =====

/// # Safety
///
/// `title` must be a live NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_raylib_init_window(
  width: i64,
  height: i64,
  title: *const c_char,
) {
  unsafe { InitWindow(width as c_int, height as c_int, title) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_close_window() {
  unsafe { CloseWindow() };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_window_should_close() -> bool {
  unsafe { WindowShouldClose() }
}

// ===== Drawing =====

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_clear_background(color_packed: i64) {
  unsafe { ClearBackground(color(color_packed)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_begin_drawing() {
  unsafe { BeginDrawing() };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_end_drawing() {
  unsafe { EndDrawing() };
}

// ===== Timing =====

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_set_target_fps(fps: i64) {
  unsafe { SetTargetFPS(fps as c_int) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_get_frame_time() -> f32 {
  unsafe { GetFrameTime() }
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_get_fps() -> i64 {
  unsafe { GetFPS() as i64 }
}

// ===== Input =====

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_is_key_pressed(key: i64) -> bool {
  unsafe { IsKeyPressed(key as c_int) }
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_is_key_down(key: i64) -> bool {
  unsafe { IsKeyDown(key as c_int) }
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_is_key_up(key: i64) -> bool {
  unsafe { IsKeyUp(key as c_int) }
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_get_mouse_position() -> Vector2 {
  unsafe { GetMousePosition() }
}

// ===== Shapes =====

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_circle(
  x: i64,
  y: i64,
  radius: f32,
  color_packed: i64,
) {
  unsafe { DrawCircle(x as c_int, y as c_int, radius, color(color_packed)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_circle_v(
  center: Vector2,
  radius: f32,
  color_packed: i64,
) {
  unsafe { DrawCircleV(center, radius, color(color_packed)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_rectangle(
  x: i64,
  y: i64,
  width: i64,
  height: i64,
  color_packed: i64,
) {
  unsafe {
    DrawRectangle(
      x as c_int,
      y as c_int,
      width as c_int,
      height as c_int,
      color(color_packed),
    )
  };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_rectangle_lines(
  x: i64,
  y: i64,
  width: i64,
  height: i64,
  color_packed: i64,
) {
  unsafe {
    DrawRectangleLines(
      x as c_int,
      y as c_int,
      width as c_int,
      height as c_int,
      color(color_packed),
    )
  };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_pixel(x: i64, y: i64, color_packed: i64) {
  unsafe { DrawPixel(x as c_int, y as c_int, color(color_packed)) };
}

// ===== Text =====

/// # Safety
///
/// `text` must be a live NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_raylib_draw_text(
  text: *const c_char,
  x: i64,
  y: i64,
  font_size: i64,
  color_packed: i64,
) {
  unsafe {
    DrawText(
      text,
      x as c_int,
      y as c_int,
      font_size as c_int,
      color(color_packed),
    )
  };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_fps(x: i64, y: i64) {
  unsafe { DrawFPS(x as c_int, y as c_int) };
}

// ===== 3D =====
//
// `Vector3` is a three-float HFA zo passes in registers, so the
// draw calls keep raylib's own shape. `Camera3D` is not: it's 40
// bytes, hidden-pointer class, so `begin_mode_3d` takes its
// parts and builds the struct here.

/// Enter 3D mode. The camera's `up` axis is fixed to +Y: passing
/// it too would need ten float arguments, two past the eight FP
/// registers zo's FFI marshals today.
#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_begin_mode_3d(
  position: Vector3,
  target: Vector3,
  fovy: f32,
  projection: i64,
) {
  let camera = Camera3D {
    position,
    target,
    up: Vector3 {
      x: 0.0,
      y: 1.0,
      z: 0.0,
    },
    fovy,
    projection: projection as c_int,
  };

  unsafe { BeginMode3D(camera) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_end_mode_3d() {
  unsafe { EndMode3D() };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_cube(
  position: Vector3,
  width: f32,
  height: f32,
  length: f32,
  color_packed: i64,
) {
  unsafe { DrawCube(position, width, height, length, color(color_packed)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_cube_wires(
  position: Vector3,
  width: f32,
  height: f32,
  length: f32,
  color_packed: i64,
) {
  unsafe {
    DrawCubeWires(position, width, height, length, color(color_packed))
  };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_sphere(
  center: Vector3,
  radius: f32,
  color_packed: i64,
) {
  unsafe { DrawSphere(center, radius, color(color_packed)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_plane(
  center: Vector3,
  width: f32,
  length: f32,
  color_packed: i64,
) {
  let size = Vector2 {
    x: width,
    y: length,
  };

  unsafe { DrawPlane(center, size, color(color_packed)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_grid(slices: i64, spacing: f32) {
  unsafe { DrawGrid(slices as c_int, spacing) };
}

// ===== Textures =====
//
// `Texture2D` / `Image` are packed C structs zo can't pass by
// value, so the shim builds them and hands zo a handle from
// `TEXTURES`. A raw pointer in its place made a second unload a
// double free and let any integer be read as a texture.

/// Bytes per RGBA pixel.
const RGBA_BYTES: usize = 4;
/// Status returned to zo when a call did its work.
const STATUS_OK: i64 = 0;
/// Status returned to zo when a handle or a buffer is refused.
const STATUS_ERROR: i64 = 1;

/// Every texture a zo program has loaded and not unloaded.
static TEXTURES: Mutex<HandleTable<Texture2D>> = Mutex::new(HandleTable::new());

/// The registry, usable after a panic in another thread: the
/// table holds plain values and no operation leaves it half
/// written.
fn textures() -> MutexGuard<'static, HandleTable<Texture2D>> {
  TEXTURES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Size of a texture as raylib takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextureSize {
  /// Width in pixels.
  pub(crate) width: c_int,
  /// Height in pixels.
  pub(crate) height: c_int,
}

impl TextureSize {
  /// The size for a `width` by `height` image, or `None` when a
  /// side is not positive or does not fit raylib's `int`.
  pub(crate) fn new(width: i64, height: i64) -> Option<Self> {
    let width = c_int::try_from(width).ok().filter(|side| *side > 0)?;
    let height = c_int::try_from(height).ok().filter(|side| *side > 0)?;

    Some(Self { width, height })
  }

  /// Bytes of an RGBA buffer of this size, or `None` when the
  /// count overflows.
  pub(crate) fn rgba_len(self) -> Option<usize> {
    usize::try_from(self.width)
      .ok()?
      .checked_mul(usize::try_from(self.height).ok()?)?
      .checked_mul(RGBA_BYTES)
  }

  /// Whether a buffer of `len` bytes holds every pixel. raylib
  /// reads the whole image, so a shorter buffer would be read
  /// past its end.
  pub(crate) fn fits_in(self, len: i64) -> bool {
    let Ok(len) = usize::try_from(len) else {
      return false;
    };

    self.rgba_len().is_some_and(|needed| needed <= len)
  }
}

/// Store a loaded texture and return its handle.
pub(crate) fn register_texture(texture: Texture2D) -> i64 {
  textures().insert(texture)
}

/// The texture `handle` names, if it is loaded.
pub(crate) fn texture_of(handle: i64) -> Option<Texture2D> {
  textures().get(handle).copied()
}

/// Take the texture `handle` names out of the registry. `None`
/// for a handle that was never given or is already unloaded.
pub(crate) fn take_texture(handle: i64) -> Option<Texture2D> {
  textures().remove(handle)
}

/// Upload a `width * height` RGBA buffer (R,G,B,A) to the GPU
/// and return a texture handle. `0` when the size is not
/// positive or `len` is shorter than the image.
///
/// # Safety
///
/// `pixels` must be a live buffer of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_raylib_load_texture(
  pixels: *const c_void,
  len: i64,
  width: i64,
  height: i64,
) -> i64 {
  let Some(size) = TextureSize::new(width, height) else {
    return 0;
  };

  if pixels.is_null() || !size.fits_in(len) {
    return 0;
  }

  let image = Image {
    data: pixels as *mut c_void,
    width: size.width,
    height: size.height,
    mipmaps: 1,
    format: PIXELFORMAT_UNCOMPRESSED_R8G8B8A8,
  };

  // SAFETY: `image` mirrors raylib's layout; `pixels` holds the
  // whole image, which raylib copies to the GPU.
  let texture = unsafe { LoadTextureFromImage(image) };

  register_texture(texture)
}

/// Re-upload fresh pixels into an existing texture. Returns `0`
/// on success, `1` when `handle` is not a loaded texture or
/// `len` is shorter than the texture.
///
/// # Safety
///
/// `pixels` must be a live buffer of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn zo_raylib_update_texture(
  handle: i64,
  pixels: *const c_void,
  len: i64,
) -> i64 {
  let Some(texture) = texture_of(handle) else {
    return STATUS_ERROR;
  };

  let size = TextureSize {
    width: texture.width,
    height: texture.height,
  };

  if pixels.is_null() || !size.fits_in(len) {
    return STATUS_ERROR;
  }

  // SAFETY: `texture` is loaded and `pixels` holds every pixel
  // raylib reads.
  unsafe { UpdateTexture(texture, pixels) };

  STATUS_OK
}

/// Draw the texture with its top-left at `(x, y)`. A handle that
/// is not a loaded texture draws nothing.
#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_draw_texture(handle: i64, x: i64, y: i64) {
  let Some(texture) = texture_of(handle) else {
    return;
  };

  // SAFETY: `texture` is loaded.
  unsafe { DrawTexture(texture, x as c_int, y as c_int, WHITE) };
}

/// Free the GPU texture and retire its handle. Returns `0` on
/// success, `1` when `handle` is not a loaded texture, which
/// includes a second unload.
#[unsafe(no_mangle)]
pub extern "C" fn zo_raylib_unload_texture(handle: i64) -> i64 {
  let Some(texture) = take_texture(handle) else {
    return STATUS_ERROR;
  };

  // SAFETY: the registry gave up `texture`, so no other call
  // can reach it.
  unsafe { UnloadTexture(texture) };

  STATUS_OK
}
