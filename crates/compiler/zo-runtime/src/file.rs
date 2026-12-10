//! POSIX file operations — `core/file.zo` FFI backing.
//!
//! Thin wrappers around `open`, `close`, `read`, `write`,
//! `lseek`, `stat`, `mkdir`, `rename`. Error convention:
//! negative return = -errno.

use crate::net::last_errno;
use crate::str::{alloc_str, str_bytes};

/// `file::open(path, flags, mode)` — POSIX `open(2)`.
/// Returns fd on success, -errno on failure.
///
/// # Safety
///
/// `path` must be a NUL-terminated C string pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_open(
  path: *const u8,
  flags: i32,
  mode: i32,
) -> i32 {
  let fd = unsafe { libc::open(path.cast(), flags, mode as libc::c_uint) };

  if fd < 0 { -(last_errno() as i32) } else { fd }
}

/// `file::close(fd)` — POSIX `close(2)`.
/// Returns 0 on success, -errno on failure.
///
/// # Safety
///
/// `fd` must be a valid open file descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_close(fd: i32) -> i32 {
  let result = unsafe { libc::close(fd) };

  if result < 0 {
    -(last_errno() as i32)
  } else {
    0
  }
}

/// `file::read(fd, buf, len)` — POSIX `read(2)`.
/// Returns bytes read on success, -errno on failure.
///
/// # Safety
///
/// `buf` must point at `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_read(
  fd: i32,
  buf: *mut u8,
  len: usize,
) -> isize {
  let n = unsafe { libc::read(fd, buf.cast(), len) };

  if n < 0 { -(last_errno() as isize) } else { n }
}

/// `file::write(fd, buf, len)` — POSIX `write(2)`.
/// Returns bytes written on success, -errno on failure.
///
/// # Safety
///
/// `buf` must point at `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_write(
  fd: i32,
  buf: *const u8,
  len: usize,
) -> isize {
  let n = unsafe { libc::write(fd, buf.cast(), len) };

  if n < 0 { -(last_errno() as isize) } else { n }
}

/// `file::seek(fd, offset, whence)` — POSIX `lseek(2)`.
/// Returns new offset on success, -errno on failure.
///
/// # Safety
///
/// `fd` must be a valid open file descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_seek(
  fd: i32,
  offset: i64,
  whence: i32,
) -> i64 {
  let pos = unsafe { libc::lseek(fd, offset, whence) };

  if pos < 0 {
    -i64::from(last_errno())
  } else {
    pos
  }
}

/// `file::stat_size(path)` — file size in bytes via
/// `stat(2)`. Returns -errno on failure.
///
/// # Safety
///
/// `path` must be a NUL-terminated C string pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_stat_size(path: *const u8) -> i64 {
  let mut st: libc::stat = unsafe { std::mem::zeroed() };
  let result = unsafe { libc::stat(path.cast(), &mut st) };

  if result < 0 {
    -i64::from(last_errno())
  } else {
    st.st_size
  }
}

/// `file::stat_mtime(path)` — last modification time as
/// Unix epoch seconds via `stat(2)`. Returns -errno on
/// failure.
///
/// # Safety
///
/// `path` must be a NUL-terminated C string pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_stat_mtime(path: *const u8) -> i32 {
  let mut st: libc::stat = unsafe { std::mem::zeroed() };
  let result = unsafe { libc::stat(path.cast(), &mut st) };

  if result < 0 {
    -(last_errno() as i32)
  } else {
    st.st_mtime as i32
  }
}

/// `file::mkdir(path, mode)` — POSIX `mkdir(2)`.
/// Returns 0 on success, -errno on failure.
///
/// # Safety
///
/// `path` must be a NUL-terminated C string pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_mkdir(
  path: *const u8,
  mode: i32,
) -> i32 {
  let result = unsafe { libc::mkdir(path.cast(), mode as libc::mode_t) };

  if result < 0 {
    -(last_errno() as i32)
  } else {
    0
  }
}

/// `file::rename(old, new)` — POSIX `rename(2)`.
/// Returns 0 on success, -errno on failure.
///
/// # Safety
///
/// Both pointers must be NUL-terminated C string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_rename(
  old: *const u8,
  new: *const u8,
) -> i32 {
  let result = unsafe { libc::rename(old.cast(), new.cast()) };

  if result < 0 {
    -(last_errno() as i32)
  } else {
    0
  }
}

/// Read the full contents of `fd` into a fresh zo `str`.
/// Used by `File::read(self, max_len)` — allocates a
/// scratch buffer, reads up to `max_len` bytes, then
/// copies the populated portion into a heap zo `str`.
///
/// Returns an empty zo `str` at end of file, on a read error
/// and for a negative `max_len`.
///
/// # Safety
///
/// `fd` must be a valid open file descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_read_str(
  fd: i32,
  max_len: i32,
) -> *const u8 {
  // A negative length cast to `usize` asks for exabytes.
  let Ok(max_len) = usize::try_from(max_len) else {
    return alloc_str(&[]);
  };

  let mut buf = vec![0u8; max_len];
  let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), max_len) };

  // The zo side reads the length of what comes back, so a
  // failure is an empty `str`, never null.
  match usize::try_from(n) {
    Ok(n) => alloc_str(&buf[..n]),
    Err(_) => alloc_str(&[]),
  }
}

/// Write zo `str` payload to `fd`. Skips the 8-byte
/// length header so the kernel sees raw bytes.
///
/// Returns bytes written on success, -errno on failure.
///
/// # Safety
///
/// `s` must be a valid zo str header. `fd` must be open
/// for writing.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_file_write_str(
  fd: i32,
  s: *const u8,
) -> isize {
  let bytes = unsafe { str_bytes(s) };
  let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };

  if n < 0 { -(last_errno() as isize) } else { n }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::ffi::CString;

  fn tmp_path(name: &str) -> CString {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("zo_file_test_{name}"));

    CString::new(path.to_str().unwrap()).unwrap()
  }

  #[test]
  fn open_write_read_close_roundtrip() {
    let path = tmp_path("roundtrip");

    unsafe {
      let fd = zo_file_open(
        path.as_ptr().cast(),
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
        0o644,
      );

      assert!(fd >= 0, "open for write failed: {fd}");

      let data = b"hello file";
      let written = zo_file_write(fd, data.as_ptr(), data.len());

      assert_eq!(written, data.len() as isize);
      assert_eq!(zo_file_close(fd), 0);

      let fd = zo_file_open(path.as_ptr().cast(), libc::O_RDONLY, 0);

      assert!(fd >= 0, "open for read failed: {fd}");

      let mut buf = [0u8; 64];
      let n = zo_file_read(fd, buf.as_mut_ptr(), buf.len());

      assert_eq!(n, data.len() as isize);
      assert_eq!(&buf[..n as usize], data);
      assert_eq!(zo_file_close(fd), 0);

      libc::unlink(path.as_ptr().cast());
    }
  }

  #[test]
  fn seek_and_partial_read() {
    let path = tmp_path("seek");

    unsafe {
      let fd = zo_file_open(
        path.as_ptr().cast(),
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
        0o644,
      );

      let data = b"abcdefghij";

      zo_file_write(fd, data.as_ptr(), data.len());
      zo_file_close(fd);

      let fd = zo_file_open(path.as_ptr().cast(), libc::O_RDONLY, 0);

      assert!(fd >= 0);

      let pos = zo_file_seek(fd, 5, libc::SEEK_SET);

      assert_eq!(pos, 5);

      let mut buf = [0u8; 5];
      let n = zo_file_read(fd, buf.as_mut_ptr(), 5);

      assert_eq!(n, 5);
      assert_eq!(&buf, b"fghij");

      zo_file_close(fd);
      libc::unlink(path.as_ptr().cast());
    }
  }

  #[test]
  fn stat_size_matches_written_bytes() {
    let path = tmp_path("stat");

    unsafe {
      let fd = zo_file_open(
        path.as_ptr().cast(),
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
        0o644,
      );

      let data = b"twelve bytes";

      zo_file_write(fd, data.as_ptr(), data.len());
      zo_file_close(fd);

      let size = zo_file_stat_size(path.as_ptr().cast());

      assert_eq!(size, data.len() as i64);

      libc::unlink(path.as_ptr().cast());
    }
  }

  #[test]
  fn mkdir_and_rename() {
    let dir = tmp_path("mkdir_test");
    let dir2 = tmp_path("mkdir_renamed");

    unsafe {
      let result = zo_file_mkdir(dir.as_ptr().cast(), 0o755);

      assert_eq!(result, 0);

      let result = zo_file_rename(dir.as_ptr().cast(), dir2.as_ptr().cast());

      assert_eq!(result, 0);

      libc::rmdir(dir2.as_ptr().cast());
    }
  }

  #[test]
  fn open_nonexistent_returns_negative_errno() {
    let path = tmp_path("nonexistent_file_that_does_not_exist");

    unsafe {
      let fd = zo_file_open(path.as_ptr().cast(), libc::O_RDONLY, 0);

      assert!(fd < 0, "expected negative errno, got {fd}");
      assert_eq!(fd, -libc::ENOENT);
    }
  }

  #[test]
  fn a_negative_read_length_reads_nothing() {
    let path = tmp_path("negative_read");

    unsafe {
      let fd = zo_file_open(
        path.as_ptr().cast(),
        libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC,
        0o644,
      );

      assert!(fd >= 0);
      assert_eq!(zo_file_write(fd, b"hello".as_ptr(), 5), 5);
      assert_eq!(zo_file_seek(fd, 0, libc::SEEK_SET), 0);

      let refused = zo_file_read_str(fd, -1);

      assert_eq!(refused.cast::<u64>().read_unaligned(), 0, "an empty str");

      let read = zo_file_read_str(fd, 5);

      assert_eq!(read.cast::<u64>().read_unaligned(), 5);
      assert_eq!(zo_file_close(fd), 0);

      libc::unlink(path.as_ptr().cast());
    }
  }

  #[test]
  fn a_size_past_two_gibibytes_is_not_truncated() {
    const PAST_INT: i64 = (1 << 31) + 4096;

    let path = tmp_path("sparse");

    unsafe {
      let fd = zo_file_open(
        path.as_ptr().cast(),
        libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC,
        0o644,
      );

      assert!(fd >= 0);

      // A sparse file: the size is set, no block is written.
      assert_eq!(libc::ftruncate(fd, PAST_INT), 0);
      assert_eq!(zo_file_stat_size(path.as_ptr().cast()), PAST_INT);
      assert_eq!(zo_file_seek(fd, PAST_INT, libc::SEEK_SET), PAST_INT);
      assert_eq!(zo_file_seek(fd, 0, libc::SEEK_END), PAST_INT);
      assert_eq!(zo_file_close(fd), 0);

      libc::unlink(path.as_ptr().cast());
    }
  }
}
