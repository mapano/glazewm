use anyhow::Context;
use wm_common::{DisplayState, HideMethod, WindowState};
use wm_platform::{NativeWindow, WindowId};

use crate::{
  commands::{
    window::{manage_window, unmanage_window, update_window_state},
    workspace::deactivate_workspace,
  },
  event_preparation::Reads,
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

#[derive(Clone)]
pub(crate) enum Lifetime {
  Closed,
  Live {
    process: Option<String>,
    class: Option<String>,
  },
}

impl Lifetime {
  pub(crate) fn observe(native: &NativeWindow) -> Self {
    if !native.is_valid() {
      return Self::Closed;
    }
    #[cfg(target_os = "windows")]
    {
      use wm_platform::NativeWindowWindowsExt;
      Self::Live {
        process: native.process_identity(),
        class: native.class_name().ok(),
      }
    }
    #[cfg(not(target_os = "windows"))]
    Self::Live {
      process: None,
      class: None,
    }
  }

  pub(crate) fn replaced(&self, window: &WindowContainer) -> bool {
    let previous = window.native_properties();
    #[cfg(target_os = "windows")]
    let class = Some(previous.class_name.as_str());
    #[cfg(not(target_os = "windows"))]
    let class = None;
    self.proves_replacement(previous.process_identity.as_deref(), class)
  }

  pub(crate) fn proves_replacement(
    &self,
    previous_process: Option<&str>,
    previous_class: Option<&str>,
  ) -> bool {
    let Self::Live { process, class } = self else {
      return false;
    };
    process
      .as_deref()
      .zip(previous_process)
      .is_some_and(|(current, previous)| current != previous)
      || class.as_deref().zip(previous_class).is_some_and(
        |(current, previous)| {
          !current.is_empty()
            && !previous.is_empty()
            && current != previous
        },
      )
  }

  pub(crate) fn ended(&self, window: &WindowContainer) -> bool {
    matches!(self, Self::Closed) || self.replaced(window)
  }
}

#[derive(PartialEq)]
pub(crate) enum Action {
  None,
  Redraw,
  Confirm(DisplayState),
  Suspend,
  Restore,
}

#[derive(Clone, Copy)]
pub(crate) enum VisibilityEvent {
  Shown,
  Hidden,
}

pub(crate) fn classify_visibility(
  window: &WindowContainer,
  method: &HideMethod,
  event: VisibilityEvent,
  cloak: bool,
  visible: bool,
) -> Action {
  let state = window.display_state();
  match event {
    VisibilityEvent::Shown => {
      if window.app_hidden() && !cloak && visible {
        Action::Restore
      } else if visible
        && window.workspace().is_some_and(|w| w.is_displayed())
        && *method != HideMethod::PlaceInCorner
        && state == DisplayState::Showing
      {
        Action::Confirm(DisplayState::Shown)
      } else {
        Action::Redraw
      }
    }
    VisibilityEvent::Hidden => {
      if *method != HideMethod::PlaceInCorner
        && state == DisplayState::Hiding
      {
        return if visible {
          Action::Redraw
        } else {
          Action::Confirm(DisplayState::Hidden)
        };
      }
      if *method == HideMethod::Cloak && cloak {
        return if matches!(
          state,
          DisplayState::Showing | DisplayState::Shown
        ) {
          Action::Redraw
        } else {
          Action::None
        };
      }
      if !visible
        && !window.app_hidden()
        && (*method == HideMethod::PlaceInCorner
          || state == DisplayState::Shown)
      {
        Action::Suspend
      } else {
        Action::None
      }
    }
  }
}

pub(crate) fn visibility_changed(
  event: VisibilityEvent,
  native: NativeWindow,
  cloak: bool,
  reads: Reads,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let managed = match state.window_from_native(&native) {
    Some(window) if matches!(event, VisibilityEvent::Shown) => {
      match reads.lifetime.unwrap_or_else(|| Lifetime::observe(&native)) {
        lifetime if lifetime.replaced(&window) => {
          remove_closed(window, state)?;
          None
        }
        Lifetime::Closed => {
          return Ok(());
        }
        Lifetime::Live { .. } => Some(window),
      }
    }
    managed => managed,
  };
  let Some(window) = managed else {
    if matches!(event, VisibilityEvent::Shown)
      && !state.ignored_windows.contains(&native)
    {
      manage_window(native, None, state, config)?;
    }
    return Ok(());
  };
  let observation = reads
    .visible
    .unwrap_or_else(|| native.is_visible().map_err(|e| e.to_string()));
  let visible = match observation {
    Ok(visible) => visible,
    Err(error) => {
      tracing::debug!(%error, "Visibility observation unavailable");
      if matches!(event, VisibilityEvent::Shown) {
        state.pending_sync.queue_container_to_redraw(window);
      }
      return Ok(());
    }
  };
  match classify_visibility(
    &window,
    &config.hide_method_for(&window),
    event,
    cloak,
    visible,
  ) {
    Action::None => {}
    Action::Confirm(display) => window.set_display_state(display),
    Action::Redraw => {
      state.pending_sync.queue_container_to_redraw(window);
    }
    Action::Suspend => {
      let minimized = reads.minimized.unwrap_or_else(|| {
        native.is_minimized().map_err(|e| e.to_string())
      });
      if minimized != Ok(false) {
        return Ok(());
      }
      let window = if window.state() == WindowState::Tiling {
        update_window_state(
          window,
          WindowState::Floating(
            config.value.window_behavior.state_defaults.floating.clone(),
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
    Action::Restore => {
      let target = window.prev_state().unwrap_or_else(|| window.state());
      window.set_app_hidden(false);
      let restored = update_window_state(window, target, state, config)?;
      state.pending_sync.queue_container_to_redraw(restored);
    }
  }
  Ok(())
}

pub(crate) fn destroyed(
  id: WindowId,
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  lifetime: Option<Lifetime>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  if let Some(window) = state
    .windows()
    .into_iter()
    .find(|window| window.native().id() == id)
  {
    #[cfg(target_os = "windows")]
    if !lifetime
      .unwrap_or_else(|| Lifetime::observe(&window.native()))
      .ended(&window)
    {
      // The notification only carries a handle. If that handle now
      // points to the still-live managed window, keep it attached.
      return Ok(());
    }
    remove_closed(window, state)?;
  }
  Ok(())
}

pub(crate) fn remove_closed(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let workspace = window.workspace().context("No workspace.")?;
  unmanage_window(window, state)?;
  if !workspace.config().keep_alive
    && !workspace.has_children()
    && !workspace.is_displayed()
  {
    deactivate_workspace(workspace, state)?;
  }
  Ok(())
}
