use wm_platform::{Display, Rect};
#[cfg(target_os = "windows")]
use wm_platform::{DisplayDeviceExtWindows, DisplayExtWindows};

#[derive(Debug, Clone)]
pub struct NativeMonitorProperties {
  #[cfg(target_os = "macos")]
  pub device_uuid: String,
  #[cfg(target_os = "windows")]
  pub handle: isize,
  #[cfg(target_os = "windows")]
  pub hardware_id: Option<String>,
  #[cfg(target_os = "windows")]
  pub device_path: Option<String>,
  pub device_name: String,
  pub working_area: Rect,
  pub bounds: Rect,
  pub dpi: u32,
  pub scale_factor: f32,
}

impl NativeMonitorProperties {
  pub fn is_selected(&self, monitors: &[String]) -> bool {
    monitors.is_empty()
      || monitors.iter().map(|name| name.trim()).any(|name| {
        if name.is_empty() {
          return false;
        }
        #[cfg(target_os = "windows")]
        let identifiers = [
          Some(self.device_name.as_str()),
          self.device_path.as_deref(),
          self.hardware_id.as_deref(),
        ];
        #[cfg(target_os = "macos")]
        let identifiers = [Some(self.device_uuid.as_str())];

        identifiers
          .into_iter()
          .flatten()
          .any(|identifier| identifier.eq_ignore_ascii_case(name))
      })
  }

  /// Stable monitor key, preferring the OS device path over a transient
  /// handle.
  pub fn stable_key(&self) -> String {
    #[cfg(target_os = "windows")]
    {
      self.device_path.clone().unwrap_or(self.device_name.clone())
    }
    #[cfg(not(target_os = "windows"))]
    {
      self.device_uuid.clone()
    }
  }
  pub fn try_from(native_display: &Display) -> anyhow::Result<Self> {
    let display_device = native_display.main_device()?;

    Ok(Self {
      #[cfg(target_os = "macos")]
      device_uuid: display_device.id().0,
      #[cfg(target_os = "windows")]
      handle: native_display.hmonitor().0,
      #[cfg(target_os = "windows")]
      hardware_id: display_device.hardware_id(),
      #[cfg(target_os = "windows")]
      device_path: display_device.device_path(),
      device_name: native_display.name()?,
      working_area: native_display.working_area()?,
      bounds: native_display.bounds()?,
      dpi: native_display.dpi()?,
      scale_factor: native_display.scale_factor()?,
    })
  }
}
