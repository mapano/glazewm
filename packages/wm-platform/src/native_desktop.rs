//! Windows virtual desktops, kept separate from GlazeWM workspaces.
use windows58::{core::GUID, Win32::Foundation::HWND};

use crate::{NativeWindow, Rect};

/// Stable shell identity and display name of a native virtual desktop.
#[derive(Clone, Debug)]
pub struct NativeDesktop {
  pub id: u128,
  pub name: String,
}

/// Translates shell errors into the platform error type.
fn desktop_error(error: winvd::Error) -> crate::Error {
  crate::Error::Platform(format!("Windows virtual desktop: {error:?}"))
}

thread_local! {
  // winvd 0.0.49 deliberately retains its COM proxies until process exit.
  // Match that lifetime: uninitializing their STA while those proxies are
  // alive can hang CoUninitialize during shutdown. Other COM users retain
  // their independent, balanced initialization counts.
  static DESKTOP_COM: Result<(), String> = {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    // SAFETY: This thread owns the apartment and the library's TLS proxies.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
      .map_err(|error| error.to_string())
  };
}

/// Keeps the apartment alive for the lifetime of winvd's retained proxies.
fn initialize_com() -> crate::Result<()> {
  DESKTOP_COM.with(|result| result.clone().map_err(crate::Error::Platform))
}

/// Lists existing desktops without creating or switching one.
pub fn native_desktops() -> crate::Result<Vec<NativeDesktop>> {
  initialize_com()?;
  winvd::get_desktops()
    .map_err(desktop_error)?
    .into_iter()
    .map(|desktop| {
      Ok(NativeDesktop {
        id: desktop.get_id().map_err(desktop_error)?.to_u128(),
        name: desktop.get_name().map_err(desktop_error)?,
      })
    })
    .collect()
}

/// Reads the currently selected Windows desktop.
pub fn current_native_desktop() -> crate::Result<u128> {
  initialize_com()?;
  Ok(
    winvd::get_current_desktop()
      .map_err(desktop_error)?
      .get_id()
      .map_err(desktop_error)?
      .to_u128(),
  )
}

/// Creates a desktop and assigns its visible name.
pub fn create_native_desktop(name: &str) -> crate::Result<u128> {
  initialize_com()?;
  let desktop = winvd::create_desktop().map_err(desktop_error)?;
  desktop.set_name(name).map_err(desktop_error)?;
  Ok(desktop.get_id().map_err(desktop_error)?.to_u128())
}

/// Switches to a stable desktop identity, never a positional index.
pub fn switch_native_desktop(id: u128) -> crate::Result<()> {
  initialize_com()?;
  winvd::switch_desktop(GUID::from_u128(id)).map_err(desktop_error)
}

/// Reads the desktop owning a window without changing its native state.
pub fn window_native_desktop(
  window: &NativeWindow,
) -> crate::Result<u128> {
  initialize_com()?;
  shell_window_desktop(window)
    .or_else(|error| remembered_window_desktop(window).ok_or(error))
}

/// Reads current shell ownership without consulting the recovery marker.
pub fn observed_window_desktop(
  window: &NativeWindow,
) -> crate::Result<u128> {
  initialize_com()?;
  shell_window_desktop(window)
}

fn shell_window_desktop(window: &NativeWindow) -> crate::Result<u128> {
  winvd::get_desktop_by_window(HWND(window.id().0 as *mut _))
    .and_then(|desktop| desktop.get_id())
    .map(|id| id.to_u128())
    .map_err(desktop_error)
}

/// Stores only ownership on the live HWND, never a layout or disk history.
/// Windows removes these properties when the window is destroyed,
/// preventing reused handles from inheriting an old application's
/// ownership.
pub fn remember_window_desktop(
  window: &NativeWindow,
  owner: u128,
) -> crate::Result<()> {
  write_window_tag(window, "GlazeWM.NativeDesktop.v1", owner)
}

pub(crate) fn write_window_tag(
  window: &NativeWindow,
  key: &str,
  value: u128,
) -> crate::Result<()> {
  use windows::{
    core::PCWSTR,
    Win32::{
      Foundation::{HANDLE, HWND},
      UI::WindowsAndMessaging::SetPropW,
    },
  };
  let hwnd = HWND(window.id().0);
  if value == 0 {
    return Err(crate::Error::Platform(
      "Cannot store an empty window tag.".into(),
    ));
  }
  if read_window_tag(window, key) == Some(value) {
    return Ok(());
  }
  let valid = tag_property(key, 8);
  // Invalidate first: interrupted/failed writes must never publish a
  // partial ID.
  remove_window_tag(window, key);
  for index in 0..8 {
    let name = tag_property(key, index);
    let part = ((value >> (index * 16)) & 0xffff) as isize + 1;
    // SAFETY: Names are live NUL-terminated buffers. Values are integer
    // tags, not owned handles; no allocation is attached to another
    // process.
    unsafe {
      SetPropW(hwnd, PCWSTR(name.as_ptr()), HANDLE(part))?;
    }
  }
  unsafe {
    SetPropW(hwnd, PCWSTR(valid.as_ptr()), HANDLE(1))?;
  }
  Ok(())
}

fn tag_property(key: &str, index: usize) -> Vec<u16> {
  format!("{key}.{index}")
    .encode_utf16()
    .chain(Some(0))
    .collect()
}

pub(crate) fn remembered_window_desktop(
  window: &NativeWindow,
) -> Option<u128> {
  read_window_tag(window, "GlazeWM.NativeDesktop.v1")
}

pub(crate) fn remove_window_tag(window: &NativeWindow, key: &str) {
  use windows::{
    core::PCWSTR,
    Win32::{Foundation::HWND, UI::WindowsAndMessaging::RemovePropW},
  };
  let valid = tag_property(key, 8);
  unsafe {
    let _ = RemovePropW(HWND(window.id().0), PCWSTR(valid.as_ptr()));
  }
}

pub(crate) fn read_window_tag(
  window: &NativeWindow,
  key: &str,
) -> Option<u128> {
  use windows::{
    core::PCWSTR,
    Win32::{Foundation::HWND, UI::WindowsAndMessaging::GetPropW},
  };
  let read = |index| {
    let name = tag_property(key, index);
    // SAFETY: Read-only lookup on the supplied HWND with a live string
    // buffer.
    unsafe { GetPropW(HWND(window.id().0), PCWSTR(name.as_ptr())).0 }
  };
  if read(8) != 1 {
    return None;
  }
  let mut owner = 0u128;
  for index in 0..8 {
    let part = read(index);
    if !(1..=65536).contains(&part) {
      return None;
    }
    owner |= ((part - 1) as u128) << (index * 16);
  }
  (owner != 0 && read(8) == 1).then_some(owner)
}

/// Moves a window through the shell without resizing, cloaking or
/// activating it.
pub fn move_to_native_desktop(
  window: &NativeWindow,
  id: u128,
) -> crate::Result<()> {
  initialize_com()?;
  winvd::move_window_to_desktop(
    GUID::from_u128(id),
    &HWND(window.id().0 as *mut _),
  )
  .map_err(desktop_error)?;
  // A cached marker is not evidence that a move succeeded.
  let confirmed = shell_window_desktop(window)?;
  if confirmed != id {
    return Err(crate::Error::Platform(
      "Shell did not confirm the window's destination desktop.".into(),
    ));
  }
  remember_window_desktop(window, id)?;
  Ok(())
}

/// Reads a full executable path using a query-only process handle.
pub fn window_executable_path(
  window: &NativeWindow,
) -> crate::Result<String> {
  use windows::{
    core::PWSTR,
    Win32::{
      Foundation::CloseHandle,
      System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
      },
      UI::WindowsAndMessaging::GetWindowThreadProcessId,
    },
  };
  let mut pid = 0;
  let mut path = vec![0u16; 32768];
  let mut length = path.len() as u32;
  // SAFETY: The HWND is observed only; all output buffers outlive the
  // calls.
  unsafe {
    GetWindowThreadProcessId(
      windows::Win32::Foundation::HWND(window.id().0),
      Some(&mut pid),
    );
    let process =
      OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
    let result = QueryFullProcessImageNameW(
      process,
      PROCESS_NAME_WIN32,
      PWSTR(path.as_mut_ptr()),
      &mut length,
    );
    let _ = CloseHandle(process);
    result?;
  }
  Ok(String::from_utf16_lossy(&path[..length as usize]))
}

/// Requires confirmed ownership, including for cloaked/taskbar-hidden
/// views.
pub fn is_native_work_window(window: &NativeWindow, home: u128) -> bool {
  window_native_desktop(window).is_ok_and(|owner| owner == home)
}

/// Requires all four frame edges to cover the physical monitor (2px
/// tolerance).
pub fn covers_native_monitor(frame: &Rect, monitor: &Rect) -> bool {
  (frame.left as i64 - monitor.left as i64).abs() <= 2
    && (frame.top as i64 - monitor.top as i64).abs() <= 2
    && (frame.right as i64 - monitor.right as i64).abs() <= 2
    && (frame.bottom as i64 - monitor.bottom as i64).abs() <= 2
}
