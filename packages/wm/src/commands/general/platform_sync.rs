#[cfg(target_os = "windows")]
use std::time::{Duration, Instant};

use anyhow::Context;
use wm_common::{
  CursorJumpTrigger, DisplayState, HideCorner, HideMethod, UniqueExt,
  WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_common::{WindowEffectConfig, WorkspaceSwitchAnimationRenderer};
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

pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  #[cfg(target_os = "windows")]
  {
    if let Err(error) = state
      .game_desktop
      .refresh(&config.value.general.game_desktop)
    {
      state.game_desktop.report(&error);
    }
    if state.game_desktop.suspended {
      return Ok(());
    }
  }
  let backed_off = state
    .layout_memory
    .global_sync_failure
    .as_ref()
    .is_some_and(|failure| {
      failure.attempts >= 5
        || failure.next_attempt > std::time::Instant::now()
    });
  // Publish committed logical focus even while native work is in backoff.
  // An OS focus acknowledgement may arrive before the next retry and
  // clear needs_focus_update; it must not swallow the IPC notification.
  if state.pending_sync.needs_focus_notification() {
    let focused = state
      .focused_container()
      .context("No focused container.")
      .and_then(|focused| focused.to_dto());
    let focused = match focused {
      Ok(focused) => focused,
      Err(_) if backed_off => return Ok(()),
      Err(error) => return finish_sync(Err(error), state),
    };
    state.emit_event(WmEvent::FocusChanged {
      focused_container: focused,
    });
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
    let result = platform_sync_native(state, config);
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
  let redraw_due = state
    .layout_memory
    .sync_failures
    .iter()
    .filter(|(_, failure)| {
      failure.attempts < 5 && failure.next_attempt <= now
    })
    .map(|(id, _)| *id)
    .collect::<Vec<_>>();
  for &id in &redraw_due {
    if let Some(window) = state.container_by_id(id) {
      state.pending_sync.queue_container_to_redraw(window);
    } else {
      state.layout_memory.sync_failures.remove(&id);
    }
  }
  let global_due = state
    .layout_memory
    .global_sync_failure
    .as_ref()
    .is_some_and(|failure| {
      failure.attempts < 5 && failure.next_attempt <= now
    });
  if !redraw_due.is_empty() || !due.is_empty() || global_due {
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

fn platform_sync_native(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  // This is reached only after the native work-desktop guard. Reload
  // itself plans changes and never shows/cloaks/reorders work windows.
  #[cfg(target_os = "windows")]
  for (id, reset) in state.pending_sync.reload_resets().clone() {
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
    if state.layout_memory.sync_tasks.drive(
      window.id(),
      Operation::Minimize,
      "minimized".into(),
      std::time::Instant::now(),
      std::time::Duration::from_millis(250),
      || window.native().is_minimized().context("observe minimize"),
      || window.native().minimize().context("minimize"),
    ) {
      state.pending_sync.acknowledge_minimize(window.id());
    }
  }
  let focused_container =
    state.focused_container().context("No focused container.")?;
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
    redraw_containers(&focused_container, state, config)?;
    state.pending_sync.acknowledge_redraw();
  }

  if state.pending_sync.needs_focus_update() {
    let id = focused_container.id();
    state
      .layout_memory
      .sync_tasks
      .retain_target(Operation::Focus, id);
    if state.layout_memory.sync_tasks.drive(
      id,
      Operation::Focus,
      id.to_string(),
      std::time::Instant::now(),
      std::time::Duration::from_millis(250),
      || {
        let observed = state.dispatcher.focused_window()?;
        match focused_container.as_window_container() {
          Ok(window) => Ok(observed == *window.native()),
          Err(_) => Ok(observed.is_desktop_window()?),
        }
      },
      || sync_focus(&focused_container, state.dispatcher.clone()),
    ) {
      state.pending_sync.acknowledge_focus();
    }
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
      apply_window_effects(&window, false, config);
    }
  }

  state.pending_sync.acknowledge_effects();

  Ok(())
}

/// Reads through an owned native handle, releasing the model borrow before
/// acknowledging visibility. The reader is injectable without desktop
/// APIs.
fn reconcile_visibility(
  window: &WindowContainer,
  expected: bool,
  read: impl FnOnce(&wm_platform::NativeWindow) -> wm_platform::Result<bool>,
) {
  let native = window.native().clone();
  if let Ok(observed) = read(&native) {
    if observed == expected {
      window.set_display_state(if observed {
        DisplayState::Shown
      } else {
        DisplayState::Hidden
      });
    }
  }
}

#[cfg(test)]
mod visibility_tests {
  #[cfg(target_os = "windows")]
  #[test]
  fn resize_borders_do_not_trigger_redundant_geometry_setters() {
    let (mut state, config, _, _, tiling, _) =
      crate::layout_integration_tests::fixture();
    let window: WindowContainer = tiling.into();
    window.update_native_properties(|p| {
      p.shadow_borders = wm_platform::RectDelta::new(
        wm_platform::LengthValue::from_px(7),
        wm_platform::LengthValue::from_px(0),
        wm_platform::LengthValue::from_px(7),
        wm_platform::LengthValue::from_px(7),
      );
    });
    let visible_frame = window.to_rect().unwrap();
    let outer_frame = visible_frame
      .apply_delta(&window.total_border_delta().unwrap(), None);
    let confirm = |rect: &Rect| {
      geometry_rect_is_confirmed(
        &window,
        HideCorner::BottomLeft,
        true,
        &config,
        rect,
      )
    };
    assert!(
      !confirm(&visible_frame).unwrap(),
      "Old DWM read falsely rejected the correct layout"
    );
    assert!(confirm(&outer_frame).unwrap());
    let wrong = Rect::from_xy(
      outer_frame.x() + 3,
      outer_frame.y(),
      outer_frame.width(),
      outer_frame.height(),
    );
    assert!(
      !confirm(&wrong).unwrap(),
      "Actual displacement must still be detected"
    );
    for _ in 0..100 {
      assert!(state.layout_memory.sync_tasks.drive(
        window.id(),
        Operation::Geometry,
        "same target".into(),
        Instant::now(),
        Duration::from_millis(500),
        || confirm(&outer_frame),
        || panic!("An already correct window must not be repositioned"),
      ));
    }
    assert!(state.layout_memory.sync_tasks.failures.is_empty());
  }
  #[test]
  fn alt_tab_minimize_does_not_trigger_geometry_or_restore() {
    let window: WindowContainer = TilingWindow::mock().call().into();
    window.update_native_properties(|p| p.is_minimized = false);
    apply_geometry_if_allowed(&window, true, true, || {
      panic!("An unprocessed native minimize must not be reversed")
    })
    .unwrap();
    window.update_native_properties(|p| p.is_minimized = true);
    apply_geometry_if_allowed(&window, false, true, || {
      panic!("A hidden workspace must not restore a minimized window")
    })
    .unwrap();
    let calls = std::cell::Cell::new(0);
    apply_geometry_if_allowed(&window, true, true, || {
      calls.set(calls.get() + 1);
      Ok(())
    })
    .unwrap();
    assert_eq!(
      calls.get(),
      1,
      "Explicit restoration must remain possible"
    );
    window.update_native_properties(|p| p.is_minimized = false);
    apply_geometry_if_allowed(&window, true, false, || {
      calls.set(calls.get() + 1);
      Ok(())
    })
    .unwrap();
    assert_eq!(calls.get(), 2, "Normal geometry must remain possible");
  }
  #[test]
  fn z_order_ignores_a_removed_workspace() {
    use crate::commands::container::detach_container;
    let (mut state, _, one, two, _, _) =
      crate::layout_integration_tests::fixture();
    state.pending_sync.queue_workspace_to_reorder(one.clone());
    detach_container(one.into()).unwrap();
    let windows =
      super::windows_to_bring_to_front(&two.into(), &state).unwrap();
    assert!(windows.is_empty());
  }
  use super::*;
  use crate::models::TilingWindow;

  #[test]
  fn geometry_ack_allows_only_one_pixel_per_edge() {
    let expected = Rect::from_xy(100, 200, 600, 400);
    assert!(rect_matches(&Rect::from_xy(101, 199, 600, 400), &expected));
    assert!(!rect_matches(&Rect::from_xy(102, 200, 600, 400), &expected));
    assert!(!rect_matches(&Rect::from_xy(100, 200, 602, 400), &expected));
  }

  #[test]
  fn native_observation_releases_model_before_acknowledgement() {
    let window: WindowContainer = TilingWindow::mock().call().into();
    window.set_display_state(DisplayState::Showing);
    reconcile_visibility(&window, true, |_| {
      // This mutation also proves no model borrow survives in the reader.
      window.set_has_pending_dpi_adjustment(false);
      Ok(true)
    });
    assert_eq!(window.display_state(), DisplayState::Shown);
    window.set_display_state(DisplayState::Hiding);
    reconcile_visibility(&window, false, |_| Ok(false));
    assert_eq!(window.display_state(), DisplayState::Hidden);
  }

  #[test]
  fn failed_or_stale_observation_does_not_acknowledge_visibility() {
    let window: WindowContainer = TilingWindow::mock().call().into();
    window.set_display_state(DisplayState::Showing);
    reconcile_visibility(&window, true, |_| Ok(false));
    assert_eq!(window.display_state(), DisplayState::Showing);
    reconcile_visibility(&window, true, |_| {
      Err(wm_platform::Error::ChannelSend)
    });
    assert_eq!(window.display_state(), DisplayState::Showing);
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

/// Observes the actual geometry; no setters are performed while waiting.
fn geometry_is_confirmed(
  window: &WindowContainer,
  corner: HideCorner,
  visible: bool,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  if window.state() == WindowState::Minimized {
    return Ok(window.native().is_minimized()?);
  }
  if window.native().is_minimized()? {
    return Ok(false);
  }
  let expected_maximized = matches!(window.state(), WindowState::Fullscreen(state) if state.maximized);
  #[cfg(target_os = "windows")]
  let expected_maximized = expected_maximized
    && window
      .native()
      .has_window_style(wm_platform::WS_MAXIMIZEBOX);
  if window.native().is_maximized()? != expected_maximized {
    return Ok(false);
  }
  // SetWindowPos receives outer window bounds, including invisible resize
  // borders. DWM's visible frame is not comparable with that target.
  #[cfg(target_os = "windows")]
  let actual = window.native().frame_with_shadows()?;
  #[cfg(not(target_os = "windows"))]
  let actual = window.native().frame()?;
  geometry_rect_is_confirmed(window, corner, visible, config, &actual)
}

/// Compares a native outer rectangle with the exact geometry setter
/// target.
fn geometry_rect_is_confirmed(
  window: &WindowContainer,
  corner: HideCorner,
  visible: bool,
  config: &UserConfig,
  actual: &Rect,
) -> anyhow::Result<bool> {
  let mut expected = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);
  if config.hide_method_for(&window) == HideMethod::PlaceInCorner
    && !visible
  {
    let monitor = window
      .monitor()
      .context("No monitor")?
      .native_properties()
      .working_area;
    let frame = window.native_properties().frame;
    let x = match corner {
      HideCorner::BottomLeft => monitor.left + 1 - frame.width(),
      HideCorner::BottomRight => monitor.right - 1,
    };
    expected =
      Rect::from_xy(x, monitor.bottom - 1, frame.width(), frame.height());
  }
  if window.active_drag().is_some() {
    return Ok(
      (actual.width() as i64 - expected.width() as i64).abs() <= 1
        && (actual.height() as i64 - expected.height() as i64).abs() <= 1,
    );
  }
  let confirmed = rect_matches(actual, &expected);
  if !confirmed {
    tracing::debug!(window_id = %window.id(), process = %window.native_properties().process_name,
      ?actual, ?expected, borders = ?window.total_border_delta()?,
      "Native geometry differs from committed layout");
  }
  Ok(confirmed)
}

fn sync_focus(
  focused_container: &Container,
  dispatcher: wm_platform::Dispatcher,
) -> anyhow::Result<()> {
  let native_window = focused_container.as_window_container().ok();

  // Sets focus to the appropriate target:
  // - If the container is a window, focuses that window.
  // - If the container is a workspace, "resets" focus by focusing the
  //   desktop window.
  //
  // In either case, a `PlatformEvent::WindowFocused` event is subsequently
  // triggered.
  let result = if let Some(window) = native_window {
    anyhow::ensure!(
      window.workspace().is_some_and(|w| w.is_displayed()),
      "Focus target workspace is not displayed"
    );
    anyhow::ensure!(
      window.native().is_visible()?,
      "Focus target visibility is not confirmed"
    );
    tracing::info!("Setting focus to window: {window}");
    window.native().focus()
  } else {
    tracing::info!("Setting focus to the desktop window.");
    dispatcher.reset_focus()
  };

  result.context("Failed to set focus")?;

  Ok(())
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
  let slide_overlays = match capture_workspace_slide_overlays(
    &windows_to_update,
    state.pending_sync.workspace_transition(),
    config,
  ) {
    Ok(overlays) => overlays,
    Err(err) => {
      tracing::warn!("Failed to capture workspace slide overlay: {}", err);
      Vec::new()
    }
  };

  #[cfg(target_os = "windows")]
  for slide_overlay in &slide_overlays {
    if let WorkspaceSlideOverlay::Gdi { overlay, .. } = slide_overlay {
      if let Err(err) = overlay.show_at_offset_x(0) {
        tracing::warn!("Failed to show workspace slide overlay: {}", err);
      }
    }
  }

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

    // Transition display state depending on whether window will be
    // shown or hidden.
    window.set_display_state(
      match (window.display_state(), workspace.is_displayed()) {
        (DisplayState::Hidden | DisplayState::Hiding, true) => {
          DisplayState::Showing
        }
        (DisplayState::Shown | DisplayState::Showing, false) => {
          DisplayState::Hiding
        }
        _ => window.display_state(),
      },
    );

    let is_visible = matches!(
      window.display_state(),
      DisplayState::Showing | DisplayState::Shown
    );

    let desired = format!(
      "{:?}:{:?}:{:?}:{is_visible}:{:?}",
      window.to_rect(),
      window.state(),
      z_order,
      config.hide_method_for(&window)
    );
    if window.state() == WindowState::Minimized {
      state
        .layout_memory
        .sync_tasks
        .cancel(window.id(), Operation::Geometry);
    }
    if window.state() != WindowState::Minimized
      && state.layout_memory.sync_tasks.drive(
        window.id(),
        Operation::Geometry,
        desired,
        std::time::Instant::now(),
        std::time::Duration::from_millis(500),
        || geometry_is_confirmed(window, *hide_corner, is_visible, config),
        || {
          reposition_window(
            window,
            *hide_corner,
            &z_order,
            is_visible,
            config,
          )
          .context("geometry/restore")
        },
      )
    {
      window.set_has_pending_dpi_adjustment(false);
    }

    // Visibility can complete even when geometry fails.
    #[cfg(target_os = "windows")]
    if config.hide_method_for(&window) != HideMethod::PlaceInCorner {
      if state.layout_memory.sync_tasks.drive(
        window.id(),
        Operation::Visibility,
        format!("{is_visible}:{:?}", config.hide_method_for(&window)),
        std::time::Instant::now(),
        std::time::Duration::from_millis(250),
        || {
          Ok(
            window.native().is_visible().context("read visibility")?
              == is_visible,
          )
        },
        || {
          let native = window.native().clone();
          tracing::info!(window_id = %window.id(), process = %window.native_properties().process_name,
            visible = is_visible, method = ?config.hide_method_for(&window),
            "Applying native window visibility");
          if config.hide_method_for(&window) == HideMethod::Cloak {
            native.set_cloaked(!is_visible).context("set cloak")
          } else if is_visible {
            native.set_cloaked(false).context("clear cloak before show")?;
            native.show().context("show")
          } else {
            native.hide().context("hide")?;
            native.set_cloaked(false).context("clear cloak after hide")
          }
        },
      ) {
        reconcile_visibility(window, is_visible, |_| Ok(is_visible));
      }
    } // Whether the window is either transitioning to or from fullscreen.
      // TODO: This check can be improved since `prev_state` can be
      // fullscreen without it needing to be marked as not fullscreen.
    #[cfg(target_os = "windows")]
    {
      let is_transitioning_fullscreen =
        match (window.prev_state(), window.state()) {
          (Some(_), WindowState::Fullscreen(s)) if !s.maximized => true,
          (Some(WindowState::Fullscreen(_)), _) => true,
          _ => false,
        };

      if is_transitioning_fullscreen {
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
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  #[cfg(target_os = "windows")]
  start_workspace_slide_overlays(slide_overlays, state, config);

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
) -> anyhow::Result<Vec<WorkspaceSlideOverlay>> {
  let animation = &config.value.general.workspace_switch_animation;
  if !animation.enabled {
    return Ok(Vec::new());
  }

  match animation.renderer {
    WorkspaceSwitchAnimationRenderer::Dcomp => {
      return capture_workspace_dcomp_slide_overlays(
        workspace_transition,
        config,
      );
    }
    WorkspaceSwitchAnimationRenderer::Auto => {
      match capture_workspace_dcomp_slide_overlays(
        workspace_transition,
        config,
      ) {
        Ok(overlays) if !overlays.is_empty() => return Ok(overlays),
        Ok(_) => {}
        Err(err) => tracing::warn!(
          "DComp workspace animation unavailable; falling back to GDI: {}",
          err
        ),
      }
    }
    WorkspaceSwitchAnimationRenderer::Gdi => {}
  }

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
  overlays: Vec<WorkspaceSlideOverlay>,
  started: Instant,
  last_frame: Instant,
  duration: Duration,
  interval: Duration,
}

/// Prepares resources on their owning thread and starts compositor-driven
/// animation. Only the GDI fallback requires per-frame ticks.
#[cfg(target_os = "windows")]
fn start_workspace_slide_overlays(
  overlays: Vec<WorkspaceSlideOverlay>,
  state: &mut WmState,
  config: &UserConfig,
) {
  if overlays.is_empty() {
    return;
  }
  let duration = Duration::from_millis(
    config
      .value
      .general
      .workspace_switch_animation
      .duration_ms
      .max(1),
  );
  let mut ready = Vec::new();
  for overlay in overlays {
    match overlay {
      WorkspaceSlideOverlay::DcompPending {
        mut overlay,
        old_frame,
        direction,
      } => {
        let result = overlay
          .capture_frame_behind(old_frame.rect())
          .and_then(|new_frame| {
            overlay.prepare_slide(&old_frame, &new_frame, direction)
          })
          .and_then(|()| overlay.start_slide(duration));
        match result {
          Ok(()) => ready
            .push(WorkspaceSlideOverlay::DcompReady { _overlay: overlay }),
          Err(error) => {
            tracing::warn!("Animation preparation failed: {error}")
          }
        }
      }
      overlay => ready.push(overlay),
    }
  }
  if ready.is_empty() {
    state.workspace_animation = None;
    return;
  }
  let now = Instant::now();
  state.workspace_animation = Some(WorkspaceAnimation {
    overlays: ready,
    started: now,
    last_frame: now,
    duration,
    interval: Duration::from_millis(
      config
        .value
        .general
        .workspace_switch_animation
        .frame_interval_ms
        .max(1),
    ),
  });
}

/// Releases completed overlays and advances the GDI fallback. DComp
/// frames are evaluated by Windows independently of this event loop.
#[cfg(target_os = "windows")]
pub fn advance_workspace_animation(state: &mut WmState) {
  if state.is_paused || state.game_desktop.suspended {
    state.workspace_animation = None;
    return;
  }
  let Some(animation) = state.workspace_animation.as_mut() else {
    return;
  };
  if animation.last_frame.elapsed() < animation.interval {
    return;
  }
  animation.last_frame = Instant::now();
  let progress = (animation.started.elapsed().as_secs_f32()
    / animation.duration.as_secs_f32())
  .min(1.0);
  let mut failed = false;
  for overlay in &animation.overlays {
    let result = match overlay {
      WorkspaceSlideOverlay::Gdi {
        overlay,
        direction,
        slide_distance,
      } => {
        let eased = 1.0 - (1.0 - progress).powi(3);
        overlay.set_offset_x(
          (-(*direction as f32) * *slide_distance as f32 * eased).round()
            as i32,
        )
      }
      WorkspaceSlideOverlay::DcompReady { .. } => continue,
      WorkspaceSlideOverlay::DcompPending { .. } => continue,
    };
    if let Err(error) = result {
      tracing::warn!("Animation frame failed: {error}");
      failed = true;
    }
  }
  if failed || progress >= 1.0 {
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

fn reposition_window(
  window: &WindowContainer,
  hide_corner: HideCorner,
  // LINT: `z_order` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  z_order: &WindowZOrder,
  is_visible: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let native_minimized = window.native().is_minimized()?;
  apply_geometry_if_allowed(window, is_visible, native_minimized, || {
    reposition_window_inner(
      window,
      hide_corner,
      z_order,
      is_visible,
      config,
    )
  })
}

/// Defers geometry when an application minimized itself before its event
/// reached the model. Only an already-observed minimize followed by a
/// visible non-minimized target authorizes restoring the window.
fn apply_geometry_if_allowed(
  window: &WindowContainer,
  is_visible: bool,
  native_minimized: bool,
  apply: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
  if native_minimized
    && (!window.native_properties().is_minimized
      || !is_visible
      || window.state() == WindowState::Minimized)
  {
    tracing::debug!(window_id = %window.id(), "Deferred geometry for minimized window");
    return Ok(());
  }
  apply()
}

/// Applies geometry after checking for an asynchronous native minimize.
fn reposition_window_inner(
  window: &WindowContainer,
  hide_corner: HideCorner,
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  z_order: &WindowZOrder,
  is_visible: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  tracing::info!(window_id = %window.id(), process = %window.native_properties().process_name,
    state = ?window.state(), visible = is_visible, target = ?rect,
    "Applying native window geometry");

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.hide_method_for(&window) == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    // Even though the window size is unchanged, `NativeWindow::set_frame`
    // is used instead of `NativeWindow::reposition` because the latter
    // resulted in occasional incorrect positionings on macOS.
    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(());
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
  } else {
    #[cfg(target_os = "macos")]
    window.native().set_frame(&rect)?;

    #[cfg(target_os = "windows")]
    {
      use wm_platform::{
        SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOCOPYBITS, SWP_NOSENDCHANGING, WS_MAXIMIZEBOX,
      };

      // Restore window if it's minimized/maximized and shouldn't be. This
      // is needed to be able to move and resize it.
      let should_restore = match &window.state() {
        // Need to restore window if transitioning from maximized
        // fullscreen to non-maximized fullscreen.
        WindowState::Fullscreen(fullscreen) => {
          window.native().is_minimized()?
            || (!fullscreen.maximized && window.native().is_maximized()?)
        }
        // No need to restore window if it'll be minimized. Transitioning
        // from maximized to minimized works without having to
        // restore.
        WindowState::Minimized => false,
        _ => {
          window.native().is_minimized()?
            || window.native().is_maximized()?
        }
      };

      if should_restore {
        // Restoring to position has the same effect as `ShowWindow` with
        // `SW_RESTORE`, but doesn't cause a flicker.
        window.native().restore(Some(&rect))?;
      }

      let mut swp_flags = SWP_NOACTIVATE
        | SWP_NOCOPYBITS
        | SWP_NOSENDCHANGING
        | SWP_ASYNCWINDOWPOS;

      match &window.state() {
        WindowState::Minimized => {
          if !window.native().is_minimized()? {
            window.native().minimize()?;
          }
        }
        WindowState::Fullscreen(fullscreen)
          if fullscreen.maximized
            && window.native().has_window_style(WS_MAXIMIZEBOX) =>
        {
          if !window.native().is_maximized()? {
            window.native().maximize()?;
          }

          window.native().set_window_pos(z_order, &rect, swp_flags)?;
        }
        _ => {
          swp_flags |= SWP_FRAMECHANGED;

          window.native().set_window_pos(z_order, &rect, swp_flags)?;

          // DPI changes may complete asynchronously. The geometry task
          // observes the result and retries after its acknowledgement
          // deadline instead of issuing a second unaccounted-for setter.
        }
      }
    }
  }

  Ok(())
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
