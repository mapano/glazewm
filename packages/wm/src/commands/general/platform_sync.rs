#[cfg(target_os = "windows")]
use std::{thread, time::Duration};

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
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  if state.pending_sync.needs_focus_update() {
    sync_focus(&focused_container, state)?;
  }

  if !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty()
  {
    redraw_containers(&focused_container, state, config)?;
  }

  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
  {
    jump_cursor(focused_container.clone(), state, config)?;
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

  state.pending_sync.clear();

  Ok(())
}

fn sync_focus(
  focused_container: &Container,
  state: &mut WmState,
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
    tracing::info!("Setting focus to window: {window}");
    window.native().focus()
  } else {
    tracing::info!("Setting focus to the desktop window.");
    state.dispatcher.reset_focus()
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set focus: {}", err);
  }

  state.emit_event(WmEvent::FocusChanged {
    focused_container: focused_container.to_dto()?,
  });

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
    .unique_by(|workspace| workspace.id());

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
    if should_bring_to_front && !windows_to_redraw.contains(window) {
      tracing::info!("Updating window z-order: {window}");

      if let Err(err) = window.native().set_z_order(&z_order) {
        tracing::warn!("Failed to set window z-order: {}", err);
      }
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

    if let Err(err) =
      reposition_window(window, *hide_corner, &z_order, is_visible, config)
    {
      tracing::warn!("Failed to set window position: {}", err);
    }

    // Whether the window is either transitioning to or from fullscreen.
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
    if config.value.general.hide_method == HideMethod::Cloak
      && !config.value.general.show_all_in_taskbar
      && matches!(
        window.display_state(),
        DisplayState::Showing | DisplayState::Hiding
      )
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  #[cfg(target_os = "windows")]
  animate_workspace_slide_overlays(slide_overlays, config);

  Ok(())
}

#[cfg(target_os = "windows")]
enum WorkspaceSlideOverlay {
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

  if animation.renderer == WorkspaceSwitchAnimationRenderer::Dcomp {
    return capture_workspace_dcomp_slide_overlays(
      workspace_transition,
      config,
    );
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
fn animate_workspace_slide_overlays(
  slide_overlays: Vec<WorkspaceSlideOverlay>,
  config: &UserConfig,
) {
  if slide_overlays.is_empty() {
    return;
  }

  let animation = &config.value.general.workspace_switch_animation;
  let duration_ms = animation.duration_ms.max(1);
  let frame_interval_ms = animation.frame_interval_ms.max(1);
  let frame_count = duration_ms.div_ceil(frame_interval_ms).max(1);

  let has_gdi_overlay = slide_overlays
    .iter()
    .any(|overlay| matches!(overlay, WorkspaceSlideOverlay::Gdi { .. }));

  if has_gdi_overlay {
    for frame in 0..=frame_count {
      let progress = frame as f64 / frame_count as f64;
      let eased = 1. - (1. - progress).powi(3);

      for slide_overlay in &slide_overlays {
        if let WorkspaceSlideOverlay::Gdi {
          overlay,
          direction,
          slide_distance,
        } = slide_overlay
        {
          let offset = (-(*direction as f64)
            * *slide_distance as f64
            * eased)
            .round() as i32;

          if let Err(err) = overlay.set_offset_x(offset) {
            tracing::warn!(
              "Failed to move workspace slide overlay: {}",
              err
            );
          }
        }
      }

      if frame < frame_count {
        thread::sleep(Duration::from_millis(frame_interval_ms));
      }
    }
  }

  for slide_overlay in slide_overlays {
    if let WorkspaceSlideOverlay::DcompPending {
      mut overlay,
      old_frame,
      direction,
    } = slide_overlay
    {
      let result = overlay
        .capture_frame_behind(old_frame.rect())
        .and_then(|new_frame| {
          overlay.prepare_slide(&old_frame, &new_frame, direction)
        })
        .and_then(|()| {
          overlay.animate_slide(
            Duration::from_millis(duration_ms),
            Duration::from_millis(frame_interval_ms),
          )
        });

      if let Err(err) = result {
        tracing::warn!(
          "Failed to run DComp workspace slide animation: {}",
          err
        );
      }
    }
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
  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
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
          !fullscreen.maximized && window.native().is_maximized()?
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

          // When there's a mismatch between the DPI of the monitor and the
          // window, the window might be sized incorrectly after the first
          // move. If we set the position twice, inconsistencies after the
          // first move are resolved.
          if window.has_pending_dpi_adjustment() {
            window.native().set_window_pos(z_order, &rect, swp_flags)?;
          }
        }
      }

      // Set visibility based on the hide method.
      if config.value.general.hide_method == HideMethod::Cloak {
        window.native().set_cloaked(!is_visible)?;
      } else if is_visible {
        window.native().show()?;
      } else {
        window.native().hide()?;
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
