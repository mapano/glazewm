//! Native calls for the window effects executor.
use anyhow::Context;
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{Dispatcher, NativeWindow, Rect};

#[cfg(target_os = "windows")]
use super::VisibilityWrite;
use super::{FocusTarget, GeometryWrite, NativeEffects};

pub(crate) struct OsEffects(pub(crate) Dispatcher);

impl NativeEffects for OsEffects {
  fn active_desktop(&self) -> anyhow::Result<u128> {
    #[cfg(target_os = "windows")]
    {
      Ok(wm_platform::current_native_desktop()?)
    }
    #[cfg(not(target_os = "windows"))]
    {
      anyhow::bail!("Native desktop identity is unavailable")
    }
  }

  fn minimized(&self, window: &NativeWindow) -> anyhow::Result<bool> {
    window.is_minimized().context("read minimized state")
  }

  fn maximized(&self, window: &NativeWindow) -> anyhow::Result<bool> {
    window.is_maximized().context("read maximized state")
  }

  fn can_maximize(&self, window: &NativeWindow) -> bool {
    #[cfg(target_os = "windows")]
    {
      window.has_window_style(wm_platform::WS_MAXIMIZEBOX)
    }
    #[cfg(not(target_os = "windows"))]
    {
      let _ = window;
      true
    }
  }

  fn outer_rect(&self, window: &NativeWindow) -> anyhow::Result<Rect> {
    #[cfg(target_os = "windows")]
    let result = window.frame_with_shadows();
    #[cfg(not(target_os = "windows"))]
    let result = window.frame();
    result.context("read outer window bounds")
  }

  fn visible(&self, window: &NativeWindow) -> anyhow::Result<bool> {
    window.is_visible().context("read visibility")
  }

  fn focused(&self, target: &FocusTarget) -> anyhow::Result<bool> {
    let observed =
      self.0.focused_window().context("read foreground window")?;
    match target {
      FocusTarget::Window { native, .. } => Ok(observed == *native),
      FocusTarget::Desktop => Ok(observed.is_desktop_window()?),
    }
  }

  fn write_geometry(
    &self,
    window: &NativeWindow,
    write: GeometryWrite<'_>,
  ) -> anyhow::Result<()> {
    match write {
      GeometryWrite::Frame(rect) => {
        window.set_frame(rect).context("set frame")
      }
      GeometryWrite::Resize(rect) => {
        window.resize(rect.width(), rect.height()).context("resize")
      }
      #[cfg(target_os = "windows")]
      GeometryWrite::Restore(rect) => {
        window.restore(Some(rect)).context("restore")
      }
      #[cfg(target_os = "windows")]
      GeometryWrite::Maximize => window.maximize().context("maximize"),
      #[cfg(target_os = "windows")]
      GeometryWrite::Bounds {
        rect,
        order,
        frame_changed,
      } => {
        use wm_platform::{
          SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
          SWP_NOCOPYBITS, SWP_NOSENDCHANGING,
        };
        let mut flags = SWP_NOACTIVATE
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_ASYNCWINDOWPOS;
        if frame_changed {
          flags |= SWP_FRAMECHANGED;
        }
        window
          .set_window_pos(order, rect, flags)
          .context("set bounds")
      }
    }
  }

  #[cfg(target_os = "windows")]
  fn write_visibility(
    &self,
    window: &NativeWindow,
    write: VisibilityWrite,
  ) -> anyhow::Result<()> {
    match write {
      VisibilityWrite::Cloak(value) => {
        window.set_cloaked(value).context("set cloak")
      }
      VisibilityWrite::Show => window.show().context("show"),
      VisibilityWrite::Hide => window.hide().context("hide"),
    }
  }

  fn write_focus(&self, target: &FocusTarget) -> anyhow::Result<()> {
    match target {
      FocusTarget::Window { native, .. } => {
        native.focus().context("focus window")
      }
      FocusTarget::Desktop => {
        self.0.reset_focus().context("focus desktop")
      }
    }
  }
}
