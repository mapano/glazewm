use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;

use crate::{
  commands::window::manage_window,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_shown(
  native_window: NativeWindow,
  _is_cloak_event: bool,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(&native_window);

  if let Some(window) = found_window {
    info!("Window shown: {window}");
    if window.app_hidden()
      && !_is_cloak_event
      && window.native().is_visible()?
    {
      window.set_app_hidden(false);
      let target = window.prev_state().unwrap_or_else(|| window.state());
      let restored = crate::commands::window::update_window_state(
        window, target, state, config,
      )?;
      state.pending_sync.queue_container_to_redraw(restored);
      return Ok(());
    }
    if !window.workspace().is_some_and(|w| w.is_displayed()) {
      state.pending_sync.queue_container_to_redraw(window);
      return Ok(());
    }
    if window.native().is_visible().ok() != Some(true) {
      state.pending_sync.queue_container_to_redraw(window);
      return Ok(());
    }

    // Update display state if window is already managed.
    if config.hide_method_for(&window) != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Showing
    {
      window.set_display_state(DisplayState::Shown);
    } else {
      state.pending_sync.queue_container_to_redraw(window);
    }
  } else if !state.ignored_windows.contains(&native_window) {
    // If the window is not managed and not explicitly ignored, manage it.
    manage_window(native_window, None, state, config)?;
  }

  Ok(())
}
