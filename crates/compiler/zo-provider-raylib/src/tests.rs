use crate::{
  Texture2D, TextureSize, register_texture, take_texture, texture_of,
  zo_raylib_draw_texture, zo_raylib_load_texture, zo_raylib_unload_texture,
  zo_raylib_update_texture,
};

use std::os::raw::c_void;

/// A texture record. The registry only stores it; the calls
/// that would hand it to the GPU need a window and are not made.
const TEXTURE: Texture2D = Texture2D {
  id: 7,
  width: 4,
  height: 2,
  mipmaps: 1,
  format: 7,
};

#[test]
fn a_size_needs_two_positive_sides() {
  assert!(TextureSize::new(4, 2).is_some());
  assert!(TextureSize::new(0, 2).is_none());
  assert!(TextureSize::new(4, -1).is_none());
  assert!(TextureSize::new(i64::from(i32::MAX) + 1, 2).is_none());
}

#[test]
fn a_buffer_must_hold_every_pixel() {
  let size = TextureSize::new(4, 2).expect("a valid size");

  assert_eq!(size.rgba_len(), Some(32));
  assert!(size.fits_in(32));
  assert!(size.fits_in(64));
  assert!(!size.fits_in(31));
  assert!(!size.fits_in(-1));
}

#[test]
fn a_second_take_finds_nothing() {
  let handle = register_texture(TEXTURE);

  assert_eq!(texture_of(handle), Some(TEXTURE));
  assert_eq!(take_texture(handle), Some(TEXTURE));
  assert_eq!(take_texture(handle), None);
  assert_eq!(texture_of(handle), None);
}

#[test]
fn unload_refuses_a_handle_it_never_gave() {
  assert_eq!(zo_raylib_unload_texture(0), 1);
  assert_eq!(zo_raylib_unload_texture(-1), 1);
  assert_eq!(zo_raylib_unload_texture(0x7FFF_FFFF_0000_0001), 1);
}

#[test]
fn unload_refuses_a_retired_handle() {
  let handle = register_texture(TEXTURE);

  take_texture(handle);

  assert_eq!(zo_raylib_unload_texture(handle), 1);
}

#[test]
fn load_refuses_a_short_buffer() {
  let pixels = [0u8; 31];
  let pointer = pixels.as_ptr().cast::<c_void>();

  // SAFETY: `pixels` is live for the calls, which return before
  // reading it.
  unsafe {
    assert_eq!(zo_raylib_load_texture(pointer, 31, 4, 2), 0);
    assert_eq!(zo_raylib_load_texture(pointer, 31, 0, 2), 0);
    assert_eq!(zo_raylib_load_texture(std::ptr::null(), 32, 4, 2), 0);
  }
}

#[test]
fn update_refuses_a_stale_handle_and_a_short_buffer() {
  let pixels = [0u8; 31];
  let pointer = pixels.as_ptr().cast::<c_void>();
  let handle = register_texture(TEXTURE);

  // SAFETY: `pixels` is live for the calls, which return before
  // reading it.
  unsafe {
    assert_eq!(zo_raylib_update_texture(handle, pointer, 31), 1);
    assert_eq!(zo_raylib_update_texture(handle, std::ptr::null(), 32), 1);
  }

  take_texture(handle);

  // SAFETY: as above.
  unsafe {
    assert_eq!(zo_raylib_update_texture(handle, pointer, 32), 1);
  }
}

#[test]
fn draw_ignores_a_handle_it_never_gave() {
  zo_raylib_draw_texture(0, 0, 0);
  zo_raylib_draw_texture(12_345, 0, 0);
}
