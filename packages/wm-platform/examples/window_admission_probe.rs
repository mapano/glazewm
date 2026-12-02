//! Read-only diagnostic for the native observations used by WM admission.
#[cfg(target_os = "windows")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
  use wm_platform::{NativeWindow, NativeWindowWindowsExt};
  let handle: isize =
    std::env::args().nth(1).ok_or("Expected HWND")?.parse()?;
  let window = NativeWindow::from_handle(handle);
  println!(
    "current_desktop={:?}",
    wm_platform::current_native_desktop()
  );
  println!(
    "window_desktop={:?}",
    wm_platform::window_native_desktop(&window)
  );
  println!(
    "process={:?} identity={:?}",
    window.process_name(),
    window.process_identity()
  );
  println!("title={:?} class={:?}", window.title(), window.class_name());
  println!(
    "visible={:?} minimized={:?} maximized={:?} resizable={:?}",
    window.is_visible(),
    window.is_minimized(),
    window.is_maximized(),
    window.is_resizable()
  );
  println!(
    "frame={:?} borders={:?}",
    window.frame(),
    window.shadow_borders()
  );
  println!(
    "child={} tool_or_noactivate={} owner={} caption={}",
    window.has_window_style(wm_platform::WS_CHILD),
    window.has_window_style_ex(
      wm_platform::WS_EX_NOACTIVATE | wm_platform::WS_EX_TOOLWINDOW
    ),
    window.has_owner_window(),
    window.has_window_style(wm_platform::WS_CAPTION)
  );
  Ok(())
}
#[cfg(not(target_os = "windows"))]
fn main() {}
