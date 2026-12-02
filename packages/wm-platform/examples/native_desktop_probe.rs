/// Read-only compatibility probe for the installed Windows shell.
#[cfg(target_os = "windows")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
  println!("Current: {:032x}", wm_platform::current_native_desktop()?);
  for desktop in wm_platform::native_desktops()? {
    println!("{:032x} {}", desktop.id, desktop.name);
  }
  if let Some(handle) = std::env::args().nth(1) {
    use wm_platform::NativeWindowWindowsExt;
    let window = wm_platform::NativeWindow::from_handle(handle.parse()?);
    println!(
      "Window {}: {:032x}, valid={}, frame={:?}",
      handle,
      wm_platform::window_native_desktop(&window)?,
      window.is_valid(),
      window.frame()?
    );
  }
  Ok(())
}

#[cfg(not(target_os = "windows"))]
fn main() {}
