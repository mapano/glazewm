//! Non-activating preview rectangle. Native resources remain on their
//! owner thread.
use windows::{
  core::w,
  Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DestroyWindow, SetLayeredWindowAttributes,
      SetWindowPos, HWND_TOPMOST, LWA_ALPHA, SWP_NOACTIVATE,
      SWP_SHOWWINDOW, WS_BORDER, WS_EX_LAYERED, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use crate::Rect;

pub struct DropPreview {
  hwnd: HWND,
}

impl DropPreview {
  /// Creates a translucent standard control that cannot intercept
  /// input/focus.
  pub fn new() -> crate::Result<Self> {
    // SAFETY: Static class is provided by Windows; no borrowed pointers
    // escape.
    let hwnd = unsafe {
      CreateWindowExW(
        WS_EX_LAYERED
          | WS_EX_NOACTIVATE
          | WS_EX_TOOLWINDOW
          | WS_EX_TRANSPARENT,
        w!("STATIC"),
        w!("GlazeWM drop preview"),
        WS_POPUP | WS_BORDER,
        0,
        0,
        1,
        1,
        None,
        None,
        None,
        None,
      )
    };
    if hwnd.0 == 0 {
      return Err(windows::core::Error::from_win32().into());
    }
    let preview = Self { hwnd };
    unsafe {
      SetLayeredWindowAttributes(
        hwnd,
        windows::Win32::Foundation::COLORREF(0),
        90,
        LWA_ALPHA,
      )?;
    }
    Ok(preview)
  }

  /// Displays the predicted rectangle without activating the overlay.
  pub fn show(&self, rect: &Rect) -> crate::Result<()> {
    unsafe {
      SetWindowPos(
        self.hwnd,
        HWND_TOPMOST,
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
      )?;
    }
    Ok(())
  }
}

impl Drop for DropPreview {
  fn drop(&mut self) {
    unsafe {
      let _ = DestroyWindow(self.hwnd);
    }
  }
}
