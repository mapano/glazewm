//! Utilities for testing.
//!
//! Available via the `test_utils` Cargo feature.
use std::sync::{atomic::AtomicBool, Arc};

use crate::platform_impl;
#[cfg(target_os = "macos")]
pub use crate::WindowId;
pub use crate::{Dispatcher, Display, NativeWindow};

impl Dispatcher {
  /// Creates a mock `Dispatcher` for use in tests.
  ///
  /// The mock has no event loop. Use it in code that does not dispatch.
  #[must_use]
  pub fn mock() -> Self {
    Self::new(None, Arc::new(AtomicBool::new(false)))
  }
}

impl NativeWindow {
  /// Creates a distinct identifier for tests that use cached window data.
  ///
  /// # Panics
  ///
  /// On macOS, the identifier must fit in a Core Graphics window ID.
  #[must_use]
  pub fn mock_with_id(id: isize) -> Self {
    #[cfg(target_os = "windows")]
    {
      platform_impl::NativeWindow::new(id).into()
    }
    #[cfg(target_os = "macos")]
    {
      let id = u32::try_from(id).expect("Mock window ID is out of range.");
      platform_impl::NativeWindow::mock(WindowId(id)).into()
    }
  }

  /// Creates an inert window with the sentinel identifier zero.
  #[must_use]
  pub fn mock() -> Self {
    Self::mock_with_id(0)
  }
}

impl Display {
  /// Creates a mock `Display` for use in tests.
  ///
  /// Tests supply display properties separately.
  #[must_use]
  pub fn mock() -> Self {
    Self {
      #[cfg(target_os = "windows")]
      inner: platform_impl::Display::new(0),
      #[cfg(target_os = "macos")]
      inner: platform_impl::Display::mock(),
    }
  }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
  use super::{Display, NativeWindow};
  use crate::{DisplayId, Error, WindowId};

  #[test]
  fn mock_window_keeps_identity_without_an_accessibility_object() {
    let window = NativeWindow::mock_with_id(42);
    assert_eq!(window.clone().id(), WindowId(42));
    assert_ne!(window, NativeWindow::mock_with_id(43));
    assert!(!window.is_valid());
    assert!(matches!(window.title(), Err(Error::WindowNotFound)));
    assert!(matches!(window.focus(), Err(Error::WindowNotFound)));
  }

  #[test]
  fn mock_display_has_no_appkit_screen() {
    let display = Display::mock();
    assert_eq!(display.clone().id(), DisplayId(0));
    assert!(matches!(display.name(), Err(Error::DisplayNotFound)));
    assert!(matches!(display.bounds(), Err(Error::DisplayNotFound)));
  }
}
