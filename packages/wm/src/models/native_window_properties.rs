use anyhow::Context;
use wm_platform::{NativeWindow, Rect};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindowWindowsExt, RectDelta};

#[derive(Debug, Clone)]
pub struct NativeWindowProperties {
  pub process_identity: Option<String>,
  pub title: String,
  #[cfg(target_os = "windows")]
  pub class_name: String,
  pub process_name: String,
  pub frame: Rect,
  pub is_minimized: bool,
  pub is_maximized: bool,
  pub is_resizable: bool,
  #[cfg(target_os = "windows")]
  pub shadow_borders: RectDelta,
}

impl TryFrom<&NativeWindow> for NativeWindowProperties {
  type Error = anyhow::Error;

  fn try_from(native_window: &NativeWindow) -> Result<Self, Self::Error> {
    Ok(Self {
      process_identity: native_window.process_identity(),
      title: native_window.title().context("Read window title")?,
      #[cfg(target_os = "windows")]
      class_name: native_window
        .class_name()
        .context("Read window class")?,
      process_name: native_window
        .process_name()
        .context("Read window process name")?,
      frame: native_window.frame().context("Read window frame")?,
      is_minimized: native_window
        .is_minimized()
        .context("Read minimized state")?,
      is_maximized: native_window
        .is_maximized()
        .context("Read maximized state")?,
      is_resizable: native_window
        .is_resizable()
        .context("Read resizable state")?,
      #[cfg(target_os = "windows")]
      shadow_borders: native_window
        .shadow_borders()
        .context("Read window shadow borders")?,
    })
  }
}
