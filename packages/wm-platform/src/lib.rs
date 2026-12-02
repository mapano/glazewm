#![feature(iterator_try_collect)]

#[cfg(test)]
#[macro_use]
extern crate libtest_mimic_collect;

/// Runs platform tests serially on the main thread for macOS UI APIs.
#[cfg(test)]
fn main() {
  use libtest_mimic_collect::{libtest_mimic, TestCollection};

  let mut args = libtest_mimic::Arguments::from_args();
  args.test_threads = Some(1);
  libtest_mimic::run(&args, TestCollection::collect_tests()).exit();
}

/// Atomically replaces a persisted file without deleting the destination
/// first.
#[cfg(target_os = "windows")]
pub fn replace_file(
  source: &std::path::Path,
  destination: &std::path::Path,
) -> crate::Result<()> {
  use std::os::windows::ffi::OsStrExt;

  use windows::{
    core::PCWSTR,
    Win32::Storage::FileSystem::{
      MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    },
  };
  let source = source
    .as_os_str()
    .encode_wide()
    .chain(Some(0))
    .collect::<Vec<_>>();
  let destination = destination
    .as_os_str()
    .encode_wide()
    .chain(Some(0))
    .collect::<Vec<_>>();
  // SAFETY: Both paths are owned, NUL-terminated buffers alive for the
  // call.
  unsafe {
    MoveFileExW(
      PCWSTR(source.as_ptr()),
      PCWSTR(destination.as_ptr()),
      MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
    )?;
  }
  Ok(())
}

/// Serializes configuration edits targeting the same file in this Windows
/// session.
#[cfg(target_os = "windows")]
pub fn with_file_edit_lock<T>(
  path: &std::path::Path,
  edit: impl FnOnce() -> T,
) -> crate::Result<T> {
  use std::hash::{DefaultHasher, Hash, Hasher};

  use windows::{
    core::PCWSTR,
    Win32::{
      Foundation::{
        CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
      },
      System::Threading::{
        CreateMutexW, ReleaseMutex, WaitForSingleObject,
      },
    },
  };

  struct Lock {
    handle: HANDLE,
    acquired: bool,
  }
  impl Drop for Lock {
    fn drop(&mut self) {
      unsafe {
        if self.acquired {
          let _ = ReleaseMutex(self.handle);
        }
        let _ = CloseHandle(self.handle);
      }
    }
  }
  let mut key = DefaultHasher::new();
  path.hash(&mut key);
  let name = format!("Local\\GlazeWM.ConfigEdit.{:016x}", key.finish())
    .encode_utf16()
    .chain(Some(0))
    .collect::<Vec<_>>();
  let mut lock = Lock {
    handle: unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr()))? },
    acquired: false,
  };
  match unsafe { WaitForSingleObject(lock.handle, 5_000) } {
    WAIT_OBJECT_0 | WAIT_ABANDONED => lock.acquired = true,
    WAIT_TIMEOUT => {
      return Err(crate::Error::Platform(
        "Another configuration edit is still in progress.".into(),
      ))
    }
    _ => return Err(windows::core::Error::from_win32().into()),
  }
  Ok(edit())
}

mod dispatcher;
#[cfg(target_os = "windows")]
mod drop_preview;
#[cfg(target_os = "windows")]
pub use drop_preview::DropPreview;
mod display;
mod display_listener;
mod error;
mod event_loop;
mod keybinding_listener;
mod models;
mod mouse_listener;
mod native_window;
mod platform_event;
mod platform_impl;
mod single_instance;
mod thread_bound;
mod window_listener;
#[cfg(target_os = "windows")]
mod workspace_animation_dcomp;
#[cfg(target_os = "windows")]
mod workspace_animation_overlay;

#[cfg(feature = "test_utils")]
pub mod test_utils;

pub use dispatcher::*;
#[cfg(target_os = "windows")]
mod native_desktop;
#[cfg(target_os = "windows")]
mod window_recovery;
pub use display::*;
pub use display_listener::*;
pub use error::*;
pub use event_loop::*;
pub use keybinding_listener::*;
pub use models::*;
pub use mouse_listener::*;
#[cfg(target_os = "windows")]
pub use native_desktop::*;
pub use native_window::*;
pub use platform_event::*;
pub use single_instance::*;
pub use thread_bound::*;
pub use window_listener::*;
#[cfg(target_os = "windows")]
pub use window_recovery::*;
// TODO: Avoid exposing `windows` crate types in the public API.
#[cfg(target_os = "windows")]
pub use windows::Win32::UI::WindowsAndMessaging::{
  SET_WINDOW_POS_FLAGS, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
  SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOSENDCHANGING, WINDOW_EX_STYLE,
  WINDOW_STYLE, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
  WS_MAXIMIZEBOX,
};
#[cfg(target_os = "windows")]
pub use workspace_animation_dcomp::*;
#[cfg(target_os = "windows")]
pub use workspace_animation_overlay::*;
