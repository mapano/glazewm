//! Read-only event preparation. Only proven observations bypass tree
//! transactions.
use wm_common::{DisplayState, HideMethod};
use wm_platform::{
  MouseButton, MouseEvent, NativeWindow, PlatformEvent, Rect, WindowEvent,
};

use crate::{
  events::{
    read_displays,
    window_lifecycle::{
      classify_visibility, Action, Lifetime, VisibilityEvent,
    },
    DisplaySnapshot,
  },
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

#[derive(Default)]
pub struct Reads {
  pub frame: Option<Result<Rect, String>>,
  pub maximized: Option<Result<bool, String>>,
  pub foreground: Option<Result<NativeWindow, String>>,
  pub visible: Option<Result<bool, String>>,
  pub title: Option<Result<String, String>>,
  pub minimized: Option<Result<bool, String>>,
  pub lifetime: Option<Lifetime>,
  pub displays: Option<DisplaySnapshot>,
}

/// The observer is injected by tests; the production observer only reads
/// APIs.
pub trait Observer {
  fn frame(&mut self, window: &NativeWindow) -> Result<Rect, String>;
  fn maximized(&mut self, window: &NativeWindow) -> Result<bool, String>;
  fn visible(&mut self, window: &NativeWindow) -> Result<bool, String>;
  fn foreground(&mut self) -> Result<NativeWindow, String>;
  fn title(&mut self, window: &NativeWindow) -> Result<String, String>;
  fn minimized(&mut self, window: &NativeWindow) -> Result<bool, String>;
  fn lifetime(&mut self, window: &NativeWindow) -> Lifetime;
  fn displays(&mut self) -> anyhow::Result<DisplaySnapshot>;
}

pub struct NativeObserver(pub wm_platform::Dispatcher);
impl Observer for NativeObserver {
  fn frame(&mut self, window: &NativeWindow) -> Result<Rect, String> {
    window.frame().map_err(|e| e.to_string())
  }
  fn maximized(&mut self, window: &NativeWindow) -> Result<bool, String> {
    window.is_maximized().map_err(|e| e.to_string())
  }
  fn visible(&mut self, window: &NativeWindow) -> Result<bool, String> {
    window.is_visible().map_err(|e| e.to_string())
  }
  fn foreground(&mut self) -> Result<NativeWindow, String> {
    self.0.focused_window().map_err(|e| e.to_string())
  }
  fn title(&mut self, window: &NativeWindow) -> Result<String, String> {
    window.title().map_err(|e| e.to_string())
  }
  fn minimized(&mut self, window: &NativeWindow) -> Result<bool, String> {
    window.is_minimized().map_err(|e| e.to_string())
  }
  fn lifetime(&mut self, window: &NativeWindow) -> Lifetime {
    Lifetime::observe(window)
  }
  fn displays(&mut self) -> anyhow::Result<DisplaySnapshot> {
    read_displays(&self.0)
  }
}

pub enum Decision {
  NoChange,
  Visibility {
    window: WindowContainer,
    visible: bool,
    generation: u64,
  },
  Read {
    id: uuid::Uuid,
    generation: u64,
    at: std::time::Instant,
  },
  Transaction,
}

/// Classifies conservatively before changing any model fields. Native
/// values are carried into the fallback so it cannot observe a different
/// frame twice.
pub fn prepare(
  event: &PlatformEvent,
  state: &WmState,
  config: &UserConfig,
  observer: &mut impl Observer,
  now: std::time::Instant,
) -> (Decision, Reads) {
  let mut reads = Reads::default();
  match event {
    PlatformEvent::DisplaySettingsChanged => {
      reads.displays = Some(match observer.displays() {
        Ok(displays) if !displays.is_empty() => displays,
        Ok(_) => return (Decision::NoChange, reads),
        Err(error) => {
          tracing::warn!(%error, "Display settings unavailable");
          return (Decision::NoChange, reads);
        }
      });
    }
    PlatformEvent::Window(WindowEvent::TitleChanged {
      window, ..
    }) => {
      if state.window_from_native(window).is_some() {
        reads.title = Some(observer.title(window));
      }
    }
    PlatformEvent::Mouse(MouseEvent::Move {
      pressed_buttons, ..
    }) if pressed_buttons.contains(&MouseButton::Left)
      || pressed_buttons.contains(&MouseButton::Right)
      || !state.is_focus_synced
      || !config.value.general.focus_follows_cursor =>
    {
      return (Decision::NoChange, reads)
    }
    PlatformEvent::Window(WindowEvent::Focused { window, .. }) => {
      reads.foreground = Some(observer.foreground());
      if reads.foreground.as_ref().and_then(|r| r.as_ref().ok())
        != Some(window)
      {
        return (Decision::NoChange, reads);
      }
      if state.window_from_native(window).is_some() {
        reads.visible = Some(observer.visible(window));
      }
    }
    PlatformEvent::Window(WindowEvent::MovedOrResized {
      window: native,
      is_interactive_start,
      is_interactive_end,
      ..
    }) => {
      if let Some(window) = state.window_from_native(native) {
        if window.app_hidden() {
          return (Decision::NoChange, reads);
        }
        if !is_interactive_start
          && !is_interactive_end
          && window.active_drag().is_none()
        {
          reads.frame = Some(observer.frame(native));
          reads.maximized = Some(observer.maximized(native));
          if !window.has_pending_dpi_adjustment()
            && reads.frame.as_ref().and_then(|r| r.as_ref().ok())
              == Some(&window.native_properties().frame)
            && reads
              .maximized
              .as_ref()
              .and_then(|r| r.as_ref().ok())
              .copied()
              == Some(window.native_properties().is_maximized)
          {
            return (Decision::NoChange, reads);
          }
        }
      } else if !is_interactive_end
        || config.value.general.managed_monitors.is_empty()
        || state.ignored_windows.contains(native)
      {
        return (Decision::NoChange, reads);
      }
    }
    PlatformEvent::Window(
      WindowEvent::Shown {
        window: native,
        is_cloak_event,
        ..
      }
      | WindowEvent::Hidden {
        window: native,
        is_cloak_event,
        ..
      },
    ) => {
      if let Some(window) = state.window_from_native(native) {
        let shown = matches!(
          event,
          PlatformEvent::Window(WindowEvent::Shown { .. })
        );
        if shown {
          let lifetime = observer.lifetime(native);
          let ended = lifetime.ended(&window);
          reads.lifetime = Some(lifetime);
          if ended {
            return (Decision::Transaction, reads);
          }
        }
        let operation = crate::sync_tasks::Operation::Visibility;
        if !window.app_hidden()
          && config.hide_method_for(&window) != HideMethod::PlaceInCorner
        {
          if let Some(task) = state
            .layout_memory
            .sync_tasks
            .failures
            .get(&(window.id(), operation))
          {
            let expected =
              window.workspace().is_some_and(|w| w.is_displayed());
            let transition = matches!(
              (window.display_state(), expected),
              (DisplayState::Showing, true)
                | (DisplayState::Hiding, false)
            );
            if transition
              && matches!(
                task.phase,
                crate::sync_tasks::Phase::Waiting
                  | crate::sync_tasks::Phase::Ready
                  | crate::sync_tasks::Phase::Exhausted
              )
              && task.desired
                == crate::commands::general::visibility_key(
                  expected,
                  &config.hide_method_for(&window),
                )
            {
              // These notifications belong to a transition; its poller
              // will handle events arriving faster than the
              // read budget.
              if task.last_read.is_some_and(|last| {
                now.saturating_duration_since(last).as_millis() < 16
              }) {
                return (Decision::NoChange, reads);
              }
              reads.visible = Some(observer.visible(native));
              if reads
                .visible
                .as_ref()
                .and_then(|r| r.as_ref().ok())
                .copied()
                == Some(expected)
              {
                return (
                  Decision::Visibility {
                    window,
                    visible: expected,
                    generation: task.generation,
                  },
                  reads,
                );
              }
              // Do not interpret an unknown or unconfirmed observation as
              // an application hide; the bounded
              // acknowledgement task owns it.
              return (
                Decision::Read {
                  id: window.id(),
                  generation: task.generation,
                  at: now,
                },
                reads,
              );
            }
          }
        }
        reads.visible = Some(observer.visible(native));
        if !shown
          && reads
            .visible
            .as_ref()
            .is_some_and(|visible| *visible == Ok(false))
          && classify_visibility(
            &window,
            &config.hide_method_for(&window),
            VisibilityEvent::Hidden,
            *is_cloak_event,
            false,
          ) == Action::Suspend
        {
          reads.minimized = Some(observer.minimized(native));
        }
      }
    }
    PlatformEvent::Window(WindowEvent::Destroyed {
      window_id, ..
    }) => {
      if let Some(window) = state
        .windows()
        .into_iter()
        .find(|window| window.native().id() == *window_id)
      {
        let lifetime = observer.lifetime(&window.native());
        #[cfg(target_os = "windows")]
        let ended = lifetime.ended(&window);
        reads.lifetime = Some(lifetime);
        #[cfg(target_os = "windows")]
        if !ended {
          return (Decision::NoChange, reads);
        }
      } else {
        return (Decision::NoChange, reads);
      }
    }
    _ => {}
  }
  (Decision::Transaction, reads)
}

/// Applies a prepared observation only to the same still-current request.
pub fn apply(decision: Decision, state: &mut WmState) {
  if let Decision::Read { id, generation, at } = decision {
    if let Some(task) = state
      .layout_memory
      .sync_tasks
      .failures
      .get_mut(&(id, crate::sync_tasks::Operation::Visibility))
    {
      if task.generation == generation {
        task.last_read = Some(at);
      }
    }
    return;
  }
  if let Decision::Visibility {
    window,
    visible,
    generation,
  } = decision
  {
    if state.layout_memory.sync_tasks.confirm(
      window.id(),
      crate::sync_tasks::Operation::Visibility,
      generation,
    ) {
      window.set_display_state(if visible {
        DisplayState::Shown
      } else {
        DisplayState::Hidden
      });
    }
  }
}
