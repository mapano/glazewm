use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;

use crate::{
  commands::window::update_window_state, traits::WindowGetters,
  user_config::UserConfig, wm_state::WmState,
};

pub fn handle_window_hidden(
  native_window: &NativeWindow,
  is_cloak_event: bool,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    info!("Window hidden: {window}");

    let is_visible = match window.native().is_visible() {
      Ok(visible) => visible,
      Err(error) => {
        tracing::warn!("Unable to observe visibility: {error}");
        return Ok(());
      }
    };
    match hidden_event_action(
      config.hide_method_for(&window).clone(),
      window.display_state(),
      is_cloak_event,
      is_visible,
    ) {
      HiddenEventAction::MarkHidden => {
        window.set_display_state(DisplayState::Hidden);
      }
      HiddenEventAction::Redraw => {
        // A stale cloak notification can arrive after the workspace has
        // already been shown again. Reassert the requested visible state
        // instead of removing the window from the layout tree.
        state.pending_sync.queue_container_to_redraw(window);
      }
      HiddenEventAction::Suspend => {
        if !window.native().is_minimized()? && !window.app_hidden() {
          let window = if window.state() == wm_common::WindowState::Tiling
          {
            update_window_state(
              window,
              wm_common::WindowState::Floating(
                config
                  .value
                  .window_behavior
                  .state_defaults
                  .floating
                  .clone(),
              ),
              state,
              config,
            )?
          } else {
            window
          };
          window.set_app_hidden(true);
          window.set_display_state(DisplayState::Hidden);
        }
      }
      HiddenEventAction::Ignore => {}
    }
  }

  Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HiddenEventAction {
  MarkHidden,
  Redraw,
  Suspend,
  Ignore,
}

fn hidden_event_action(
  hide_method: HideMethod,
  display_state: DisplayState,
  is_cloak_event: bool,
  is_visible: bool,
) -> HiddenEventAction {
  if hide_method != HideMethod::PlaceInCorner
    && display_state == DisplayState::Hiding
  {
    return if is_visible {
      HiddenEventAction::Redraw
    } else {
      HiddenEventAction::MarkHidden
    };
  }

  // Cloak notifications are asynchronous and may arrive after a later
  // uncloak. They must never unmanage a window: that destroys its BSP
  // position and tiling size.
  if hide_method == HideMethod::Cloak && is_cloak_event {
    return if matches!(
      display_state,
      DisplayState::Showing | DisplayState::Shown
    ) {
      HiddenEventAction::Redraw
    } else {
      HiddenEventAction::Ignore
    };
  }

  if (hide_method == HideMethod::PlaceInCorner
    || display_state == DisplayState::Shown)
    && !is_visible
  {
    HiddenEventAction::Suspend
  } else {
    HiddenEventAction::Ignore
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{DisplayState, HideMethod};

  use super::{hidden_event_action, HiddenEventAction};

  #[test]
  fn stale_cloak_event_redraws_instead_of_unmanaging() {
    assert_eq!(
      hidden_event_action(
        HideMethod::Cloak,
        DisplayState::Shown,
        true,
        false,
      ),
      HiddenEventAction::Redraw
    );
  }

  #[test]
  fn expected_cloak_event_finishes_hide_transition() {
    assert_eq!(
      hidden_event_action(
        HideMethod::Cloak,
        DisplayState::Hiding,
        true,
        false,
      ),
      HiddenEventAction::MarkHidden
    );
  }

  #[test]
  fn regular_app_hide_preserves_window_identity() {
    assert_eq!(
      hidden_event_action(
        HideMethod::Cloak,
        DisplayState::Shown,
        false,
        false,
      ),
      HiddenEventAction::Suspend
    );
  }
}
