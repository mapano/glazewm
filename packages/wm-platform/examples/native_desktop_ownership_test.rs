//! Regression checks on a message-only fixture; never shows user windows
//! or switches desktops. Separate writer/reader processes simulate WM
//! restart.
#[cfg(target_os = "windows")]
use windows::{
  core::w,
  Win32::{
    Foundation::{HINSTANCE, HWND},
    UI::WindowsAndMessaging::{
      CreateWindowExW, DestroyWindow, RemovePropW, HWND_MESSAGE,
      WINDOW_EX_STYLE, WINDOW_STYLE,
    },
  },
};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindow, NativeWindowWindowsExt};

#[cfg(target_os = "windows")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
  let args: Vec<_> = std::env::args().collect();
  if args.get(1).map(String::as_str) == Some("desktops") {
    println!("Current: {:032x}", wm_platform::current_native_desktop()?);
    for desktop in wm_platform::native_desktops()? {
      println!("{:032x}: {}", desktop.id, desktop.name);
    }
    return Ok(());
  }
  if args.len() > 1 {
    let window = NativeWindow::from_handle(args[2].parse()?);
    let owner: u128 = args[3].parse()?;
    if args[1] == "write" {
      wm_platform::remember_window_desktop(&window, owner)?;
    } else {
      assert_eq!(wm_platform::window_native_desktop(&window)?, owner);
      assert!(wm_platform::is_native_work_window(&window, owner));
      assert!(!wm_platform::is_native_work_window(&window, owner ^ 1));
      println!(
        "PASS: HWND={} owner={owner:032x}, public={:?}",
        window.id().0,
        winvd::get_desktop_by_window(windows58::Win32::Foundation::HWND(
          window.id().0 as *mut _
        ))
        .and_then(|desktop| desktop.get_id())
      );
    }
    return Ok(());
  }
  // Message-only STATIC fixtures have no shell desktop owner and cannot
  // appear in the user's taskbar or Glaze workspace enumeration.
  let hwnd = unsafe {
    CreateWindowExW(
      WINDOW_EX_STYLE(0),
      w!("STATIC"),
      w!("Glaze ownership test"),
      WINDOW_STYLE(0),
      0,
      0,
      0,
      0,
      HWND_MESSAGE,
      None,
      HINSTANCE(0),
      None,
    )
  };
  assert_ne!(hwnd.0, 0, "Cannot create ownership fixture");
  struct Fixture(HWND);
  impl Drop for Fixture {
    fn drop(&mut self) {
      unsafe {
        let _ = DestroyWindow(self.0);
      }
    }
  }
  let fixture = Fixture(hwnd);
  let window = NativeWindow::from_handle(hwnd.0);
  assert!(wm_platform::window_native_desktop(&window).is_err());
  let exe = std::env::current_exe()?;
  for owner in [
    0xc161c0c754e5439aa8715103cc18bdb8u128,
    0x7b052399fbce4437ae964a7ed1f470d5,
  ] {
    for mode in ["write", "check"] {
      let output = std::process::Command::new(&exe)
        .args([mode, &hwnd.0.to_string(), &owner.to_string()])
        .output()?;
      assert!(
        output.status.success(),
        "{mode}: {}",
        String::from_utf8_lossy(&output.stderr)
      );
    }
  }
  println!("PASS: ownership survives writer exit; separate reader recovers Work/Games correctly");
  unsafe {
    RemovePropW(hwnd, w!("GlazeWM.NativeDesktop.v1.3"))?;
  }
  assert!(wm_platform::window_native_desktop(&window).is_err());
  assert!(!wm_platform::is_native_work_window(&window, 1));
  println!("PASS: incomplete ownership is rejected");
  assert!(wm_platform::remember_window_desktop(&window, 0).is_err());
  drop(fixture);
  assert!(!window.is_valid());
  assert!(wm_platform::window_native_desktop(&window).is_err());
  println!("PASS: unknown ownership and destroyed windows are rejected");
  Ok(())
}

#[cfg(not(target_os = "windows"))]
fn main() {}
