use std::time::Instant;

use anyhow::Context;
use wm_common::{
  CursorJumpTrigger, HideMethod, UniqueExt, WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_common::{DisplayState, WindowEffectConfig};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
#[cfg(target_os = "windows")]
use wm_platform::{
  CornerStyle, OpacityValue, WorkspaceAnimationDcompFrame,
  WorkspaceAnimationDcompOverlay, WorkspaceAnimationOverlay,
};
use wm_platform::{Rect, WindowZOrder};

use crate::{
  models::{Container, WindowContainer},
  sync_tasks::Operation,
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

#[cfg(target_os = "windows")]
mod animation;
mod effects;

pub(crate) use effects::visibility_key;
use effects::{
  DesktopInterruption, DesktopScope, Executor, FocusTarget, NativeEffects,
  OsEffects, WindowPlan,
};

pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let backed_off = state
    .layout_memory
    .global_sync_failure
    .as_ref()
    .is_some_and(|failure| {
      failure.attempts >= 5 || failure.next_attempt > Instant::now()
    });
  #[cfg(target_os = "windows")]
  {
    if let Err(error) = state
      .game_desktop
      .refresh(&config.value.general.game_desktop)
    {
      state.game_desktop.report(&error);
      return if backed_off {
        Ok(())
      } else {
        finish_sync(Err(error), state)
      };
    }
    if state.game_desktop.suspended {
      return Ok(());
    }
  }
  // Publish committed logical focus even while native work is in backoff.
  // An OS focus acknowledgement may arrive before the next retry and
  // clear needs_focus_update; it must not swallow the IPC notification.
  if state.pending_sync.needs_focus_notification() {
    if let Some(focused) = state.focused_container() {
      let focused = match focused.to_dto() {
        Ok(focused) => focused,
        Err(_) if backed_off => return Ok(()),
        Err(error) => return finish_sync(Err(error), state),
      };
      state.emit_event(WmEvent::FocusChanged {
        focused_container: focused,
      });
    }
    state.pending_sync.acknowledge_focus_notification();
  }
  if backed_off {
    return Ok(());
  }
  // Unit-test command flows use a value-only backend. They cannot invoke
  // a desktop setter even when fixtures contain real-looking handles.
  #[cfg(test)]
  {
    let _ = config;
    state.test_platform_sync.attempts += 1;
    state.test_platform_sync.last_layout =
      Some(crate::layout_memory::LayoutSnapshot::capture(state));
    if let Some(error) = &state.test_platform_sync.failure {
      return finish_sync(Err(anyhow::anyhow!("{error}")), state);
    }
    state.pending_sync.clear();
    return finish_sync(Ok(()), state);
  }
  #[allow(unreachable_code)]
  {
    let adapter = OsEffects(state.dispatcher.clone());
    let scope = DesktopScope::Unrestricted;
    #[cfg(target_os = "windows")]
    let scope = if config.value.general.game_desktop.enabled {
      DesktopScope::Work(state.game_desktop.home)
    } else {
      scope
    };
    let executor = Executor::new(&adapter, scope);
    let result = platform_sync_native(state, config, &executor);
    match executor.interruption() {
      Some(DesktopInterruption::Unavailable(error)) => {
        return finish_sync(Err(error), state)
      }
      #[cfg(target_os = "windows")]
      Some(DesktopInterruption::Changed(current)) => {
        state.game_desktop.observe_desktop(current)
      }
      _ => {}
    }
    finish_sync(result, state)
  }
}

/// Advances due native work without running commands or model
/// transactions.
pub fn retry_pending_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if state.is_paused {
    return Ok(());
  }
  #[cfg(target_os = "windows")]
  if state.game_desktop.suspended {
    // The game-desktop poller requests a redraw on return to Work.
    return Ok(());
  }
  let now = std::time::Instant::now();
  let due = state.layout_memory.sync_tasks.due(now);
  for &(id, operation) in &due {
    if let Some(container) = state.container_by_id(id) {
      match operation {
        Operation::Focus => {
          state.pending_sync.queue_focus_retry();
        }
        Operation::Cursor => {
          state.pending_sync.queue_cursor_jump();
        }
        Operation::Minimize => {}
        Operation::ZOrder => {
          if let Some(workspace) = container.workspace() {
            state.pending_sync.queue_workspace_to_reorder(workspace);
          }
        }
        _ => {
          state.pending_sync.queue_container_to_redraw(container);
        }
      }
    } else {
      state
        .layout_memory
        .sync_tasks
        .failures
        .remove(&(id, operation));
    }
  }
  let global_due = state
    .layout_memory
    .global_sync_failure
    .as_ref()
    .is_some_and(|failure| {
      failure.attempts < 5 && failure.next_attempt <= now
    });
  if !due.is_empty() || global_due {
    platform_sync(state, config)?;
  }
  Ok(())
}

fn finish_sync(
  result: anyhow::Result<()>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  match &result {
    Ok(()) => state.layout_memory.reset_global_sync_failure(),
    Err(error) => {
      let previous = state
        .layout_memory
        .global_sync_failure
        .as_ref()
        .map_or(0, |f| f.attempts);
      state.layout_memory.global_sync_failure =
        Some(crate::layout_memory::SyncFailure {
          attempts: previous + 1,
          next_attempt: std::time::Instant::now()
            + std::time::Duration::from_millis(
              50 * 3u64.pow(previous.min(4)),
            ),
          error: error.to_string(),
        });
    }
  }
  result
}

#[cfg(target_os = "windows")]
fn restore_released_window(
  window: &WindowContainer,
) -> anyhow::Result<()> {
  use wm_platform::WindowRecoveryEffect;

  let native = window.native();
  native.set_cloaked(false)?;
  if !window.app_hidden()
    && window.state() != WindowState::Minimized
    && window.display_state() != DisplayState::Shown
    && !native.is_minimized()?
  {
    native.show()?;
  }
  for result in [
    WindowRecoveryEffect::Taskbar.apply(&native),
    WindowRecoveryEffect::Border.apply(&native),
    WindowRecoveryEffect::Opacity.apply(&native),
    native.set_corner_style(&CornerStyle::Default),
    native.set_title_bar_visibility(true),
    native.set_z_order(&WindowZOrder::Normal),
  ] {
    if let Err(error) = result {
      tracing::debug!(%error, id = %window.id(), "Could not reset a released window effect");
    }
  }
  Ok(())
}

fn platform_sync_native(
  state: &mut WmState,
  config: &UserConfig,
  executor: &Executor<'_, impl NativeEffects>,
) -> anyhow::Result<()> {
  if !executor.allowed() {
    return Ok(());
  }
  let now = Instant::now();
  let mut release_error = None;
  for release in state.pending_sync.released_windows.clone() {
    if !executor.allowed() {
      return Ok(());
    }
    let window = &release.window;
    let native = window.native();
    if state.window_from_native(&native).is_none()
      && !crate::events::window_lifecycle::Lifetime::observe(&native)
        .ended(window)
    {
      let restored = (|| -> anyhow::Result<()> {
        if let Some(frame) = release.restore_frame {
          native.set_frame(&frame)?;
        }
        #[cfg(target_os = "windows")]
        restore_released_window(window)?;
        Ok(())
      })();
      if let Err(error) = restored {
        release_error.get_or_insert_with(|| {
          error
            .context(format!("Restoring released window {}", window.id()))
        });
        continue;
      }
    }
    state
      .pending_sync
      .released_windows
      .retain(|pending| pending.window.id() != window.id());
  }
  if let Some(error) = release_error {
    return Err(error);
  }
  // This is reached only after the native work-desktop guard. Reload
  // itself plans changes and never shows/cloaks/reorders work windows.
  #[cfg(target_os = "windows")]
  for (id, reset) in state.pending_sync.reload_resets().clone() {
    if !executor.allowed() {
      return Ok(());
    }
    let Some(window) = state
      .container_by_id(id)
      .and_then(|container| container.as_window_container().ok())
    else {
      state.pending_sync.acknowledge_reload_reset(id);
      continue;
    };
    if state.layout_memory.sync_tasks.execute(
      id,
      Operation::ReloadReset,
      format!("{reset:?}"),
      Instant::now(),
      || {
        let native = window.native();
        if reset.visibility {
          native.set_cloaked(false)?;
          native.show()?;
        }
        if reset.taskbar {
          native.set_taskbar_visibility(true)?;
        }
        if reset.border {
          native.set_border_color(None)?;
        }
        Ok(())
      },
    ) {
      state.pending_sync.acknowledge_reload_reset(id);
    }
  }
  let minimize = state
    .pending_sync
    .windows_to_minimize()
    .cloned()
    .collect::<Vec<_>>();
  for window in minimize {
    if window.is_detached() || window.state() != WindowState::Minimized {
      state.pending_sync.acknowledge_minimize(window.id());
      state
        .layout_memory
        .sync_tasks
        .failures
        .remove(&(window.id(), Operation::Minimize));
      continue;
    }
    if state.layout_memory.sync_tasks.drive_guarded(
      window.id(),
      Operation::Minimize,
      "minimized".into(),
      std::time::Instant::now(),
      std::time::Duration::from_millis(250),
      || window.native().is_minimized().context("observe minimize"),
      || executor.allowed(),
      || {
        window
          .native()
          .minimize()
          .context("minimize")
          .map(|()| crate::sync_tasks::NativeAttempt::Applied)
      },
    ) {
      state.pending_sync.acknowledge_minimize(window.id());
    }
    if executor.stopped() {
      return Ok(());
    }
  }
  let Some(focused_container) = state.focused_container() else {
    state.pending_sync.acknowledge_focus();
    state.pending_sync.acknowledge_redraw();
    state.pending_sync.acknowledge_effects();
    state.prev_effects_window = None;
    return Ok(());
  };
  state
    .layout_memory
    .sync_tasks
    .retain_target(Operation::Focus, focused_container.id());
  state
    .layout_memory
    .sync_tasks
    .retain_target(Operation::Cursor, focused_container.id());

  if !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty()
  {
    redraw_containers(&focused_container, state, config, executor, now)?;
    if executor.stopped() {
      return Ok(());
    }
    state.pending_sync.acknowledge_redraw();
  }

  if state.pending_sync.needs_focus_update() {
    let target = FocusTarget::from_container(&focused_container);
    if executor.synchronize_focus(
      focused_container.id(),
      &target,
      &mut state.layout_memory.sync_tasks,
      now,
    ) {
      state.pending_sync.acknowledge_focus();
    }
  }
  if !executor.allowed() {
    return Ok(());
  }
  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
  {
    let mut tasks = std::mem::take(&mut state.layout_memory.sync_tasks);
    tasks.retain_target(Operation::Cursor, focused_container.id());
    tasks.execute(
      focused_container.id(),
      Operation::Cursor,
      focused_container.id().to_string(),
      std::time::Instant::now(),
      || jump_cursor(focused_container.clone(), state, config),
    );
    state.layout_memory.sync_tasks = tasks;
  }

  if state.pending_sync.needs_focused_effect_update()
    || state.pending_sync.needs_all_effects_update()
  {
    // Keep reference to the previous window that had focus effects
    // applied.
    let prev_effects_window = state.prev_effects_window.clone();

    if let Ok(window) = focused_container.as_window_container() {
      if !executor.allowed() {
        return Ok(());
      }
      apply_window_effects(&window, true, config);
      state.prev_effects_window = Some(window.clone());
    } else {
      state.prev_effects_window = None;
    }

    // Get windows that should have the unfocused border applied to them.
    // For the sake of performance, we only update the border of the
    // previously focused window. If the `reset_window_effects` flag is
    // passed, the unfocused border is applied to all unfocused windows.
    let unfocused_windows =
      if state.pending_sync.needs_all_effects_update() {
        state.windows()
      } else {
        prev_effects_window.into_iter().collect()
      }
      .into_iter()
      .filter(|window| window.id() != focused_container.id());

    for window in unfocused_windows {
      if !executor.allowed() {
        return Ok(());
      }
      apply_window_effects(&window, false, config);
    }
  }

  state.pending_sync.acknowledge_effects();

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::commands::container::detach_container;

  #[test]
  fn z_order_ignores_a_removed_workspace() {
    let (mut state, _, one, two, _, _) =
      crate::layout_integration_tests::fixture();
    state.pending_sync.queue_workspace_to_reorder(one.clone());
    detach_container(one.into()).unwrap();
    let windows =
      super::windows_to_bring_to_front(&two.into(), &state).unwrap();
    assert!(windows.is_empty());
  }

  #[test]
  fn geometry_ack_allows_only_one_pixel_per_edge() {
    let expected = Rect::from_xy(100, 200, 600, 400);
    assert!(rect_matches(&Rect::from_xy(101, 199, 600, 400), &expected));
    assert!(!rect_matches(&Rect::from_xy(102, 200, 600, 400), &expected));
    assert!(!rect_matches(&Rect::from_xy(100, 200, 602, 400), &expected));
  }
}
/// Confirms all four edges with only the allowed pixel rounding tolerance.
pub(crate) fn rect_matches(actual: &Rect, expected: &Rect) -> bool {
  [
    actual.left as i64 - expected.left as i64,
    actual.right as i64 - expected.right as i64,
    actual.top as i64 - expected.top as i64,
    actual.bottom as i64 - expected.bottom as i64,
  ]
  .iter()
  .all(|delta| delta.abs() <= 1)
}

/// Finds windows that should be brought to the top of their workspace's
/// z-order.
///
/// Windows are brought to front if they match the focused window's state
/// (floating/tiling) and any of these conditions are met:
///  * Focus has changed to a different window.
///  * Focused window's state has changed (e.g. tiling -> floating).
///  * Focused window has moved to a different workspace.
fn windows_to_bring_to_front(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowContainer>> {
  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // Add focused workspace if there's been a focus change.
  let workspaces_to_reorder = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .chain(
      state
        .pending_sync
        .needs_focus_update()
        .then_some(&focused_workspace),
    )
    .unique_by(|workspace| workspace.id())
    .filter_map(|workspace| {
      state
        .container_by_id(workspace.id())
        .and_then(|container| container.as_workspace().cloned())
    });

  // Bring forward windows that match the focused state. Only do this for
  // tiling/floating windows.
  let windows_to_bring_to_front = workspaces_to_reorder
    .flat_map(|workspace| {
      let focused_descendant = workspace
        .descendant_focus_order()
        .next()
        .and_then(|container| container.as_window_container().ok());

      match focused_descendant {
        Some(focused_descendant) => workspace
          .descendants()
          .filter_map(|descendant| descendant.as_window_container().ok())
          .filter(|window| {
            let is_floating_or_tiling = matches!(
              window.state(),
              WindowState::Floating(_) | WindowState::Tiling
            );

            is_floating_or_tiling
              && window.state().is_same_state(&focused_descendant.state())
          })
          .collect(),
        None => vec![],
      }
    })
    .collect::<Vec<_>>();

  Ok(windows_to_bring_to_front)
}

#[allow(clippy::too_many_lines)]
fn redraw_containers(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
  executor: &Executor<'_, impl NativeEffects>,
  now: Instant,
) -> anyhow::Result<()> {
  let windows_to_redraw = state.windows_to_redraw();
  let windows_to_bring_to_front =
    windows_to_bring_to_front(focused_container, state)?;
  // Reordering is a derived task: if the workspace's focused window type
  // changed, obsolete z-order failures must not keep the retry timer busy.
  let reordered = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .map(CommonGetters::id)
    .collect::<Vec<_>>();
  let obsolete = state
    .windows()
    .into_iter()
    .filter(|window| {
      window
        .workspace()
        .is_some_and(|workspace| reordered.contains(&workspace.id()))
        && !windows_to_bring_to_front
          .iter()
          .any(|eligible| eligible.id() == window.id())
    })
    .map(|window| window.id())
    .collect::<Vec<_>>();
  state
    .layout_memory
    .sync_tasks
    .failures
    .retain(|(id, operation), _| {
      *operation != Operation::ZOrder || !obsolete.contains(id)
    });

  let windows_to_update = {
    let mut windows = windows_to_redraw
      .iter()
      .chain(&windows_to_bring_to_front)
      .unique_by(|window| window.id())
      .collect::<Vec<_>>();

    let descendant_focus_order = state
      .root_container
      .descendant_focus_order()
      .collect::<Vec<_>>();

    // Sort the windows to update by their focus order. The most recently
    // focused window will be updated first.
    // TODO: To reduce flicker, redraw windows that will be shown first,
    // then redraw the ones to be hidden last.
    windows.sort_by_key(|window| {
      descendant_focus_order
        .iter()
        .position(|order| order.id() == window.id())
    });

    windows
  };

  // Get monitors by their optimal hide corner.
  let monitors_by_hide_corner = state.monitors_by_hide_corner();

  #[cfg(target_os = "windows")]
  if state.pending_sync.workspace_transition().is_some() {
    state.workspace_animation = None;
  }

  #[cfg(target_os = "windows")]
  let slide_overlays = capture_workspace_slide_overlays(
    &windows_to_update,
    state.pending_sync.workspace_transition(),
    config,
    || executor.allowed(),
  );

  for window in windows_to_update.iter().rev() {
    if window.app_hidden() {
      state.layout_memory.sync_tasks.failures.retain(
        |(id, operation), _| {
          *id != window.id()
            || !matches!(
              operation,
              Operation::Geometry
                | Operation::Visibility
                | Operation::ZOrder
            )
        },
      );
      continue;
    }
    let should_bring_to_front = windows_to_bring_to_front.contains(window);

    let workspace =
      window.workspace().context("Window has no workspace.")?;

    let monitor = window.monitor().context("No monitor.")?;
    let hide_corner = monitors_by_hide_corner
      .iter()
      .find(|(m, _)| m.id() == monitor.id())
      .map(|(_, hide_corner)| hide_corner)
      .context("Monitor not found in hide corner map.")?;

    // Whether the window should be shown above all other windows.
    let z_order = match window.state() {
      WindowState::Floating(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      WindowState::Fullscreen(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      _ if should_bring_to_front => {
        let focused_descendant = workspace
          .descendant_focus_order()
          .next()
          .and_then(|container| container.as_window_container().ok());

        if let Some(focused_descendant) = focused_descendant {
          if window.id() == focused_descendant.id() {
            WindowZOrder::Normal
          } else {
            WindowZOrder::AfterWindow(focused_descendant.native().id())
          }
        } else {
          WindowZOrder::Normal
        }
      }
      _ => WindowZOrder::Normal,
    };

    // Set the z-order of the window.
    //
    // NOTE: macOS doesn't have a robust public API for setting the z-order
    // of a window. See `NativeWindow::raise` for more details.
    #[cfg(target_os = "windows")]
    if should_bring_to_front {
      if !executor.allowed() {
        return Ok(());
      }
      tracing::info!("Updating window z-order: {window}");

      state.layout_memory.sync_tasks.execute(
        window.id(),
        Operation::ZOrder,
        format!("{z_order:?}"),
        std::time::Instant::now(),
        || window.native().set_z_order(&z_order).context("z-order"),
      );
    }

    // Skip updating the window's position if it only required a z-order
    // change.
    if !windows_to_redraw.contains(window) {
      continue;
    }

    let is_visible = workspace.is_displayed();
    let hide_method = config.hide_method_for(window);
    let plan = WindowPlan::build(
      window,
      is_visible,
      *hide_corner,
      hide_method,
      z_order,
    );
    executor.synchronize_window(
      window,
      &plan,
      &mut state.layout_memory.sync_tasks,
      now,
    );
    if executor.stopped() {
      return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
      let is_transitioning_fullscreen =
        match (window.prev_state(), window.state()) {
          (Some(_), WindowState::Fullscreen(s)) if !s.maximized => true,
          (Some(WindowState::Fullscreen(_)), _) => true,
          _ => false,
        };

      if is_transitioning_fullscreen && executor.allowed() {
        if let Err(err) = window.native().mark_fullscreen(matches!(
          window.state(),
          WindowState::Fullscreen(_)
        )) {
          tracing::warn!("Failed to mark window as fullscreen: {}", err);
        }
      }
    }

    // Skip setting taskbar visibility if the window is hidden (has no
    // effect). Since cloaked windows are normally always visible in the
    // taskbar, we only need to set visibility if `show_all_in_taskbar` is
    // `false`.
    #[cfg(target_os = "windows")]
    if config.hide_method_for(&window) == HideMethod::Cloak
      && !config.value.general.show_all_in_taskbar
      && executor.allowed()
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  #[cfg(target_os = "windows")]
  if !slide_overlays.is_empty() && executor.allowed() {
    start_workspace_slide_overlays(slide_overlays, state, config);
  }

  Ok(())
}

#[cfg(target_os = "windows")]
enum WorkspaceSlideOverlay {
  DcompReady {
    _overlay: WorkspaceAnimationDcompOverlay,
  },
  Gdi {
    overlay: WorkspaceAnimationOverlay,
    direction: i32,
    slide_distance: i32,
  },
  DcompPending {
    overlay: WorkspaceAnimationDcompOverlay,
    old_frame: WorkspaceAnimationDcompFrame,
    direction: i32,
  },
}

#[cfg(target_os = "windows")]
fn capture_workspace_slide_overlays(
  windows_to_update: &[&WindowContainer],
  workspace_transition: Option<&crate::pending_sync::WorkspaceTransition>,
  config: &UserConfig,
  allowed: impl Fn() -> bool,
) -> Vec<WorkspaceSlideOverlay> {
  if !config.value.general.workspace_switch_animation.enabled || !allowed()
  {
    return Vec::new();
  }
  match animation::capture(
    &config.value.general.workspace_switch_animation,
    || {
      capture_workspace_dcomp_slide_overlays(
        workspace_transition,
        config,
        &allowed,
      )
    },
    || {
      if !allowed() {
        return Ok(Vec::new());
      }
      capture_workspace_gdi_slide_overlays(
        windows_to_update,
        workspace_transition,
        config,
      )
    },
  ) {
    Ok(mut overlays) => {
      overlays.retain(|entry| {
        if !allowed() {
          return false;
        }
        if let WorkspaceSlideOverlay::Gdi { overlay, .. } = entry {
          if let Err(error) = overlay.show_at_offset_x(0) {
            tracing::warn!(%error, "Failed to show workspace slide overlay");
            return false;
          }
        }
        true
      });
      overlays
    }
    Err(error) => {
      tracing::warn!(%error, "Failed to capture workspace slide overlay");
      Vec::new()
    }
  }
}

#[cfg(target_os = "windows")]
fn capture_workspace_gdi_slide_overlays(
  windows_to_update: &[&WindowContainer],
  workspace_transition: Option<&crate::pending_sync::WorkspaceTransition>,
  config: &UserConfig,
) -> anyhow::Result<Vec<WorkspaceSlideOverlay>> {
  if let Some(workspace_transition) = workspace_transition {
    return capture_workspace_transition_slide_overlay(
      workspace_transition,
      config,
    );
  }

  let transition_windows = windows_to_update
    .iter()
    .filter_map(|window| {
      let workspace = window.workspace()?;
      let monitor = window.monitor()?;
      let is_entering = workspace.is_displayed()
        && matches!(
          window.display_state(),
          DisplayState::Hidden | DisplayState::Hiding
        );
      let is_leaving = !workspace.is_displayed()
        && matches!(
          window.display_state(),
          DisplayState::Shown | DisplayState::Showing
        );

      (is_entering || is_leaving).then_some((
        (*window).clone(),
        workspace,
        monitor,
        is_entering,
      ))
    })
    .collect::<Vec<_>>();

  if transition_windows.is_empty() {
    return Ok(Vec::new());
  }

  let mut slide_overlays = Vec::new();
  let mut monitor_ids = Vec::new();
  for (_, _, monitor, _) in &transition_windows {
    if !monitor_ids.contains(&monitor.id()) {
      monitor_ids.push(monitor.id());
    }
  }

  for monitor_id in monitor_ids {
    let monitor_windows = transition_windows
      .iter()
      .filter(|(_, _, monitor, _)| monitor.id() == monitor_id)
      .collect::<Vec<_>>();

    let entering_workspace = monitor_windows
      .iter()
      .find(|(_, _, _, is_entering)| *is_entering)
      .map(|(_, workspace, _, _)| workspace.clone());
    let leaving_workspace = monitor_windows
      .iter()
      .find(|(_, _, _, is_entering)| !*is_entering)
      .map(|(_, workspace, _, _)| workspace.clone());

    let (Some(entering_workspace), Some(leaving_workspace)) =
      (entering_workspace, leaving_workspace)
    else {
      continue;
    };

    let entering_index =
      workspace_config_index(config, &entering_workspace.config().name);
    let leaving_index =
      workspace_config_index(config, &leaving_workspace.config().name);

    let direction = match (entering_index, leaving_index) {
      (Some(entering), Some(leaving)) if entering < leaving => -1,
      _ => 1,
    };

    let animation_rect = entering_workspace.to_rect()?;
    let overlay = WorkspaceAnimationOverlay::capture(&animation_rect)?;

    slide_overlays.push(WorkspaceSlideOverlay::Gdi {
      overlay,
      direction,
      slide_distance: animation_rect.width(),
    });
  }

  Ok(slide_overlays)
}

#[cfg(target_os = "windows")]
fn capture_workspace_transition_slide_overlay(
  workspace_transition: &crate::pending_sync::WorkspaceTransition,
  config: &UserConfig,
) -> anyhow::Result<Vec<WorkspaceSlideOverlay>> {
  let entering_index = workspace_config_index(
    config,
    &workspace_transition.entering.config().name,
  );
  let leaving_index = workspace_config_index(
    config,
    &workspace_transition.leaving.config().name,
  );

  let direction = match (entering_index, leaving_index) {
    (Some(entering), Some(leaving)) if entering < leaving => -1,
    _ => 1,
  };

  let animation_rect = workspace_transition.entering.to_rect()?;
  let overlay = WorkspaceAnimationOverlay::capture(&animation_rect)?;

  Ok(vec![WorkspaceSlideOverlay::Gdi {
    overlay,
    direction,
    slide_distance: animation_rect.width(),
  }])
}

#[cfg(target_os = "windows")]
fn capture_workspace_dcomp_slide_overlays(
  workspace_transition: Option<&crate::pending_sync::WorkspaceTransition>,
  config: &UserConfig,
  allowed: impl Fn() -> bool,
) -> anyhow::Result<Vec<WorkspaceSlideOverlay>> {
  if let Some(workspace_transition) = workspace_transition {
    let entering_index = workspace_config_index(
      config,
      &workspace_transition.entering.config().name,
    );
    let leaving_index = workspace_config_index(
      config,
      &workspace_transition.leaving.config().name,
    );
    let direction = match (entering_index, leaving_index) {
      (Some(entering), Some(leaving)) if entering < leaving => -1,
      _ => 1,
    };
    let animation_rect = workspace_transition.entering.to_rect()?;
    let old_frame =
      WorkspaceAnimationDcompFrame::capture(&animation_rect)?;
    if !allowed() {
      return Ok(Vec::new());
    }
    let overlay = WorkspaceAnimationDcompOverlay::hold(&old_frame)?;

    return Ok(vec![WorkspaceSlideOverlay::DcompPending {
      overlay,
      old_frame,
      direction,
    }]);
  }

  Ok(Vec::new())
}

#[cfg(target_os = "windows")]
pub struct WorkspaceAnimation {
  active: Option<animation::Animation<WorkspaceSlideOverlay>>,
}

#[cfg(target_os = "windows")]
impl WorkspaceAnimation {
  pub(crate) fn next_frame_at(
    &self,
    effects_enabled: bool,
    now: Instant,
  ) -> Option<Instant> {
    self.active.as_ref().map(|animation| {
      if effects_enabled {
        animation.next_frame_at()
      } else {
        now
      }
    })
  }
}

/// Prepares resources on their owning thread and starts compositor-driven
/// animation. Only the GDI fallback requires per-frame ticks.
#[cfg(target_os = "windows")]
fn start_workspace_slide_overlays(
  overlays: Vec<WorkspaceSlideOverlay>,
  state: &mut WmState,
  config: &UserConfig,
) {
  state.workspace_animation = animation::Animation::start(
    overlays,
    &config.value.general.workspace_switch_animation,
    Instant::now,
    |entry, duration| match entry {
      WorkspaceSlideOverlay::DcompPending {
        mut overlay,
        old_frame,
        direction,
      } => {
        overlay.start_transition(&old_frame, direction, duration)?;
        Ok(WorkspaceSlideOverlay::DcompReady { _overlay: overlay })
      }
      active => Ok(active),
    },
  )
  .map(|active| WorkspaceAnimation {
    active: Some(active),
  });
}

/// Releases completed overlays and advances the GDI fallback. DComp
/// frames are evaluated by Windows independently of this event loop.
#[cfg(target_os = "windows")]
pub fn advance_workspace_animation(
  state: &mut WmState,
  config: &UserConfig,
) {
  let Some(animation) = state.workspace_animation.as_mut() else {
    return;
  };
  let enabled = !state.is_paused
    && !state.game_desktop.suspended
    && config.value.general.workspace_switch_animation.enabled;
  animation::Animation::advance(
    &mut animation.active,
    Instant::now(),
    enabled,
    |overlay, progress| match overlay {
      WorkspaceSlideOverlay::Gdi {
        overlay,
        direction,
        slide_distance,
      } => {
        let eased = 1.0 - (1.0 - progress).powi(3);
        Ok(overlay.set_offset_x(
          (-(*direction as f32) * *slide_distance as f32 * eased).round()
            as i32,
        )?)
      }
      _ => Ok(()),
    },
  );
  if animation.active.is_none() {
    state.workspace_animation = None;
  }
}
#[cfg(target_os = "windows")]
fn workspace_config_index(
  config: &UserConfig,
  workspace_name: &str,
) -> Option<usize> {
  config
    .value
    .workspaces
    .iter()
    .position(|workspace| workspace.name == workspace_name)
}

fn jump_cursor(
  focused_container: Container,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cursor_jump = &config.value.general.cursor_jump;

  let jump_target = match cursor_jump.trigger {
    CursorJumpTrigger::WindowFocus => Some(focused_container),
    CursorJumpTrigger::MonitorFocus => {
      let target_monitor =
        focused_container.monitor().context("No monitor.")?;

      let cursor_monitor = state
        .dispatcher
        .cursor_position()
        .ok()
        .and_then(|pos| state.monitor_at_point(&pos));

      // Jump to the target monitor if the cursor is not already on it.
      cursor_monitor
        .filter(|monitor| monitor.id() != target_monitor.id())
        .map(|_| target_monitor.into())
    }
  };

  if let Some(jump_target) = jump_target {
    let center = jump_target.to_rect()?.center_point();

    if let Err(err) = state.dispatcher.set_cursor_position(&center) {
      tracing::warn!("Failed to set cursor position: {}", err);
    }
  }

  Ok(())
}

fn apply_window_effects(
  // LINT: `window` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  window: &WindowContainer,
  is_focused: bool,
  config: &UserConfig,
) {
  let window_effects = &config.value.window_effects;

  // LINT: `effect_config` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  let effect_config = if is_focused {
    &window_effects.focused_window
  } else {
    &window_effects.other_windows
  };

  // Skip if both focused + non-focused window effects are disabled.
  #[cfg(target_os = "windows")]
  if window_effects.focused_window.border.enabled
    || window_effects.other_windows.border.enabled
  {
    apply_border_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.hide_title_bar.enabled
    || window_effects.other_windows.hide_title_bar.enabled
  {
    apply_hide_title_bar_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.corner_style.enabled
    || window_effects.other_windows.corner_style.enabled
  {
    apply_corner_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.transparency.enabled
    || window_effects.other_windows.transparency.enabled
  {
    apply_transparency_effect(window, effect_config);
  }
}

#[cfg(target_os = "windows")]
fn apply_border_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let border_color = if effect_config.border.enabled {
    Some(&effect_config.border.color)
  } else {
    None
  };

  _ = window.native().set_border_color(border_color);

  let native = window.native().clone();
  let border_color = border_color.cloned();

  // Re-apply border color after a short delay to better handle
  // windows that change it themselves.
  tokio::task::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    _ = native.set_border_color(border_color.as_ref());
  });
}

#[cfg(target_os = "windows")]
fn apply_hide_title_bar_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  _ = window
    .native()
    .set_title_bar_visibility(!effect_config.hide_title_bar.enabled);
}

#[cfg(target_os = "windows")]
fn apply_corner_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let corner_style = if effect_config.corner_style.enabled {
    &effect_config.corner_style.style
  } else {
    &CornerStyle::Default
  };

  _ = window.native().set_corner_style(corner_style);
}

#[cfg(target_os = "windows")]
fn apply_transparency_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let transparency = if effect_config.transparency.enabled {
    &effect_config.transparency.opacity
  } else {
    // Reset the transparency to default.
    &OpacityValue::from_alpha(u8::MAX)
  };

  _ = window.native().set_transparency(transparency);
}
