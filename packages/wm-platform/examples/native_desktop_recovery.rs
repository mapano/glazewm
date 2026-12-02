#[cfg(target_os = "windows")]
use windows::Win32::{
  Foundation::{BOOL, HWND, LPARAM},
  UI::WindowsAndMessaging::{EnumWindows, IsWindowVisible},
};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindow, NativeWindowWindowsExt};

/// Enumerates native desktop membership, or moves explicitly listed
/// handles.
#[cfg(target_os = "windows")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
  let args: Vec<_> = std::env::args().collect();
  if args.get(1).map(String::as_str) == Some("keep-two") {
    let work = u128::from_str_radix(&args[2].replace('-', ""), 16)?;
    let games = u128::from_str_radix(&args[3].replace('-', ""), 16)?;
    let desktops = wm_platform::native_desktops()?;
    if work == games
      || !desktops.iter().any(|d| d.id == work)
      || !desktops.iter().any(|d| d.id == games)
    {
      return Err(
        "Both distinct destination desktops must already exist".into(),
      );
    }
    wm_platform::switch_native_desktop(work)?;
    for desktop in desktops {
      if desktop.id != work && desktop.id != games {
        winvd::remove_desktop(
          windows58::core::GUID::from_u128(desktop.id),
          windows58::core::GUID::from_u128(work),
        )
        .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
        println!(
          "Removed {:032x}; remaining windows transferred to Praca",
          desktop.id
        );
      }
    }
    for (id, name) in [(work, "Praca"), (games, "Gry")] {
      winvd::get_desktop(windows58::core::GUID::from_u128(id))
        .set_name(name)
        .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    }
    wm_platform::switch_native_desktop(work)?;
    return Ok(());
  }
  if args.get(1).map(String::as_str) == Some("inspect") {
    for handle in &args[2..] {
      let window = NativeWindow::from_handle(handle.parse()?);
      println!(
        "{} valid={} desktop={:?} process={:?} title={:?} frame={:?}",
        handle,
        window.is_valid(),
        wm_platform::window_native_desktop(&window),
        window.process_name(),
        window.title(),
        window.frame()
      );
    }
    return Ok(());
  }
  if args.get(1).map(String::as_str) == Some("rename") {
    let id = u128::from_str_radix(&args[2].replace('-', ""), 16)?;
    // Initialize the retained COM apartment before calling the shell
    // library.
    wm_platform::current_native_desktop()?;
    winvd::get_desktop(windows58::core::GUID::from_u128(id))
      .set_name(&args[3])
      .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
    return Ok(());
  }
  if args.get(1).map(String::as_str) == Some("recover") {
    let id = u128::from_str_radix(&args[2].replace('-', ""), 16)?;
    wm_platform::switch_native_desktop(id)?;
    for handle in &args[3..] {
      let window = NativeWindow::from_handle(handle.parse()?);
      if window.is_valid() {
        window.set_taskbar_visibility(true)?;
        window.set_cloaked(false)?;
        window.show()?;
        wm_platform::move_to_native_desktop(&window, id)?;
        println!("Moved {} {}", handle, window.process_name()?);
      }
    }
    wm_platform::switch_native_desktop(id)?;
    return Ok(());
  }
  println!("CURRENT\t{:032x}", wm_platform::current_native_desktop()?);
  for desktop in wm_platform::native_desktops()? {
    println!("DESKTOP\t{:032x}\t{}", desktop.id, desktop.name);
  }
  extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
    // SAFETY: EnumWindows calls back synchronously with the live vector.
    unsafe {
      (*(data.0 as *mut Vec<isize>)).push(hwnd.0);
    }
    true.into()
  }
  let mut handles = Vec::<isize>::new();
  // SAFETY: The vector and callback outlive the synchronous enumeration.
  unsafe {
    EnumWindows(Some(collect), LPARAM(&mut handles as *mut _ as isize))?;
  }
  for handle in handles {
    let window = NativeWindow::from_handle(handle);
    let title = window.title().unwrap_or_default();
    // SAFETY: Observes only a handle obtained from EnumWindows.
    let visible = unsafe { IsWindowVisible(HWND(handle)) }.as_bool();
    let include_hidden = args.get(1).map(String::as_str) == Some("all");
    if (!visible && title != "YasbBar" && !include_hidden)
      || title.is_empty()
    {
      continue;
    }
    if args.get(1).map(String::as_str) == Some("show-bar")
      && title == "YasbBar"
    {
      window.show()?;
    }
    if let (Ok(process), Ok(class)) =
      (window.process_name(), window.class_name())
    {
      let desktop = wm_platform::window_native_desktop(&window)
        .map(|id| format!("{id:032x}"))
        .unwrap_or_else(|_| "unknown".into());
      println!(
        "WINDOW\t{}\t{}\t{}\t{}\t{}\tminimized={} visible={} frame={:?}",
        handle,
        desktop,
        process,
        class,
        title.replace(['\t', '\r', '\n'], " "),
        window.is_minimized().unwrap_or(false),
        visible,
        window.frame()
      );
    }
  }
  Ok(())
}

#[cfg(not(target_os = "windows"))]
fn main() {}
