//! ```sh
//! cargo test -p zo-driver --lib
//! ```

use crate::cmd::Failure;
use crate::constants::{
  EXIT_CODE_BUNDLE, EXIT_CODE_ERROR, EXIT_CODE_IO, EXIT_CODE_USAGE,
};

use zo_error::{Error, ErrorKind};
use zo_span::Span;

#[test]
fn each_failure_has_its_exit_code() {
  let text = || "why".to_owned();

  assert_eq!(Failure::Diagnosed.exit_code(), EXIT_CODE_ERROR);
  assert_eq!(Failure::Usage(text()).exit_code(), EXIT_CODE_USAGE);
  assert_eq!(Failure::Io(text()).exit_code(), EXIT_CODE_IO);
  assert_eq!(Failure::Bundle(text()).exit_code(), EXIT_CODE_BUNDLE);
  assert_eq!(Failure::Launch(text()).exit_code(), EXIT_CODE_ERROR);
  assert_eq!(Failure::Program(42).exit_code(), 42);
}

#[test]
fn only_a_failure_nobody_reported_has_a_message() {
  let text = || "why".to_owned();

  assert_eq!(Failure::Diagnosed.message(), None);
  assert_eq!(Failure::Program(42).message(), None);
  assert_eq!(Failure::Usage(text()).message(), Some("why"));
  assert_eq!(Failure::Io(text()).message(), Some("why"));
  assert_eq!(Failure::Bundle(text()).message(), Some("why"));
  assert_eq!(Failure::Launch(text()).message(), Some("why"));
}

#[test]
fn a_compiler_error_is_a_diagnosed_failure() {
  let error = Error::new(ErrorKind::InternalCompilerError, Span::ZERO);

  assert_eq!(Failure::from(error), Failure::Diagnosed);
}
