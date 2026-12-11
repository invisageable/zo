/// Represents a [`Writer`] instance.
pub struct Writer {}

impl Writer {
  /// Creates a new [`Writer`] instance.
  pub fn new() -> Self {
    Self {}
  }
}

impl Default for Writer {
  fn default() -> Self {
    Self::new()
  }
}
