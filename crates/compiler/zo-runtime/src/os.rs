//! Platform detection — `core/os.zo` FFI backing.
//!
//! Each name is a zo `str` built on the first call and handed out
//! again on every later one.

use crate::str::alloc_str;

use std::sync::OnceLock;

/// A zo `str` built once for the life of the process.
///
/// A zo `str` has no owner and is never freed, so building one
/// per call would leak it. The address is kept as an integer: a
/// raw pointer is not `Sync`, and the bytes behind it never
/// change.
struct StaticStr(OnceLock<usize>);

impl StaticStr {
  /// A name not built yet.
  const fn new() -> Self {
    Self(OnceLock::new())
  }

  /// The zo `str` holding `bytes`, built on the first call.
  fn get(&self, bytes: &[u8]) -> *const u8 {
    *self.0.get_or_init(|| alloc_str(bytes) as usize) as *const u8
  }
}

/// Name of the operating system this runtime was built for.
const OS_NAME: &[u8] = if cfg!(target_os = "macos") {
  b"macos"
} else if cfg!(target_os = "ios") {
  b"ios"
} else if cfg!(target_os = "watchos") {
  b"watchos"
} else if cfg!(target_os = "linux") {
  b"linux"
} else {
  b"unknown"
};

/// Name of the processor architecture this runtime was built for.
const OS_ARCH: &[u8] = if cfg!(target_arch = "aarch64") {
  b"aarch64"
} else if cfg!(target_arch = "x86_64") {
  b"x86_64"
} else {
  b"unknown"
};

/// Family of the operating system this runtime was built for.
const OS_FAMILY: &[u8] = if cfg!(unix) {
  b"unix"
} else if cfg!(windows) {
  b"windows"
} else {
  b"unknown"
};

/// # Safety
///
/// No preconditions — returns a pointer to a `str` that lives
/// for the rest of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_os_name() -> *const u8 {
  static NAME: StaticStr = StaticStr::new();

  NAME.get(OS_NAME)
}

/// # Safety
///
/// No preconditions — returns a pointer to a `str` that lives
/// for the rest of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_os_arch() -> *const u8 {
  static ARCH: StaticStr = StaticStr::new();

  ARCH.get(OS_ARCH)
}

/// # Safety
///
/// No preconditions — returns a pointer to a `str` that lives
/// for the rest of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn zo_os_family() -> *const u8 {
  static FAMILY: StaticStr = StaticStr::new();

  FAMILY.get(OS_FAMILY)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn read_zo_str(ptr: *const u8) -> String {
    let bytes = unsafe { crate::str::str_bytes(ptr) };

    std::str::from_utf8(bytes).unwrap().to_owned()
  }

  #[test]
  fn os_name_is_known() {
    let name = read_zo_str(unsafe { zo_os_name() });

    assert!(
      name == "macos" || name == "linux",
      "unexpected os name: {name}"
    );
  }

  #[test]
  fn os_arch_is_known() {
    let arch = read_zo_str(unsafe { zo_os_arch() });

    assert!(
      arch == "aarch64" || arch == "x86_64",
      "unexpected arch: {arch}"
    );
  }

  /// Asking twice gives the same `str`: a second one would be a
  /// leak on every call.
  #[test]
  fn os_names_are_built_once() {
    unsafe {
      assert_eq!(zo_os_name(), zo_os_name());
      assert_eq!(zo_os_arch(), zo_os_arch());
      assert_eq!(zo_os_family(), zo_os_family());
    }
  }

  #[test]
  fn os_family_is_unix() {
    let family = read_zo_str(unsafe { zo_os_family() });

    assert_eq!(family, "unix");
  }
}
