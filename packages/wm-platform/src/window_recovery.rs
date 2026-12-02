use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
      OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    },
    UI::WindowsAndMessaging::FindWindowW,
  },
};

use crate::{
  native_desktop::{read_window_tag, remove_window_tag, write_window_tag},
  NativeWindow, NativeWindowWindowsExt, OpacityValue,
};

const RECOVERY_KEY: &str = "GlazeWM.WindowRecovery.v1";

/// Keeps the identity of the original WM process even after PID reuse.
pub struct WatchedProcess(HANDLE);

impl WatchedProcess {
  pub fn open(pid: u32) -> crate::Result<Self> {
    Ok(Self(unsafe {
      OpenProcess(PROCESS_SYNCHRONIZE, false, pid)?
    }))
  }

  pub fn exited(&self) -> crate::Result<bool> {
    match unsafe { WaitForSingleObject(self.0, 0) } {
      WAIT_OBJECT_0 => Ok(true),
      WAIT_TIMEOUT => Ok(false),
      _ => Err(windows::core::Error::from_win32().into()),
    }
  }
}

impl Drop for WatchedProcess {
  fn drop(&mut self) {
    unsafe {
      let _ = CloseHandle(self.0);
    }
  }
}

/// Associates the managed container with this specific native window.
/// Windows discards the properties when the window is destroyed.
pub fn mark_window_for_recovery(
  window: &NativeWindow,
  id: u128,
) -> crate::Result<()> {
  write_window_tag(window, RECOVERY_KEY, id)
}

pub fn window_recovery_id(window: &NativeWindow) -> Option<u128> {
  read_window_tag(window, RECOVERY_KEY)
}

pub fn clear_window_recovery(window: &NativeWindow, id: u128) {
  if window_recovery_id(window) == Some(id) {
    remove_window_tag(window, RECOVERY_KEY);
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowRecoveryEffect {
  Uncloak,
  Show,
  Taskbar,
  Border,
  Opacity,
}

impl WindowRecoveryEffect {
  pub const ALL: [Self; 5] = [
    Self::Uncloak,
    Self::Show,
    Self::Taskbar,
    Self::Border,
    Self::Opacity,
  ];

  pub fn apply(self, window: &NativeWindow) -> crate::Result<()> {
    match self {
      Self::Uncloak => window.set_cloaked(false),
      Self::Show => window.show(),
      Self::Taskbar => {
        // AddTab can return before Explorer has recreated the taskbar.
        if unsafe { FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) }.0
          == 0
        {
          return Err(crate::Error::Platform(
            "Explorer taskbar is unavailable.".into(),
          ));
        }
        window.set_taskbar_visibility(true)
      }
      Self::Border => window.set_border_color(None),
      Self::Opacity => {
        window.set_transparency(&OpacityValue::from_alpha(u8::MAX))
      }
    }
  }
}
