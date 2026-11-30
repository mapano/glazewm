#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::missing_errors_doc)]
#![feature(iterator_try_collect)]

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
pub use native_desktop::*;
pub use display::*;
pub use display_listener::*;
pub use error::*;
pub use event_loop::*;
pub use keybinding_listener::*;
pub use models::*;
pub use mouse_listener::*;
pub use native_window::*;
pub use platform_event::*;
pub use single_instance::*;
pub use thread_bound::*;
pub use window_listener::*;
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
