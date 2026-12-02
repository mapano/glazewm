use anyhow::Context;
use tracing::{info, warn};
#[cfg(target_os = "windows")]
use wm_common::ParsedConfig;
use wm_common::WmEvent;

use crate::{
  commands::workspace::sort_workspaces,
  pending_sync::ReloadReset,
  traits::{CommonGetters, TilingSizeGetters, WindowGetters},
  user_config::UserConfig,
  wm::WindowManager,
  wm_state::WmState,
};

pub fn reload_config(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  info!("Config reloaded.");

  // Keep reference to old config for comparison.
  #[cfg(target_os = "windows")]
  let old_config = config.value.clone();

  // Re-evaluate user config file and set its values in state.
  config.reload()?;

  update_workspace_configs(state, config)?;

  update_container_gaps(state, config);

  #[cfg(target_os = "windows")]
  update_window_effects(&old_config, state, config)?;

  // Ensure all windows are shown when hide method is changed.
  #[cfg(target_os = "windows")]
  for window in state.windows() {
    let old_method = old_config
      .general
      .hide_method_for_process(&window.native_properties().process_name);
    let new_method = config.hide_method_for(&window);
    if old_method != new_method {
      // Native effects must wait behind platform_sync's desktop guard.
      state.pending_sync.queue_reload_reset(
        window.id(),
        ReloadReset {
          visibility: true,
          taskbar: true,
          ..ReloadReset::default()
        },
      );
      state
        .layout_memory
        .sync_tasks
        .cancel(window.id(), crate::sync_tasks::Operation::ReloadReset);
    }
  }

  // Ensure all windows are shown in taskbar when `show_all_in_taskbar` is
  // changed.
  #[cfg(target_os = "windows")]
  if old_config.general.show_all_in_taskbar
    != config.value.general.show_all_in_taskbar
    && config.value.general.show_all_in_taskbar
  {
    for window in state.windows() {
      state.pending_sync.queue_reload_reset(
        window.id(),
        ReloadReset {
          taskbar: true,
          ..ReloadReset::default()
        },
      );
      state
        .layout_memory
        .sync_tasks
        .cancel(window.id(), crate::sync_tasks::Operation::ReloadReset);
    }
  }

  // Clear active binding modes.
  state.binding_modes = Vec::new();

  // Redraw full container tree.
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone());

  // Emit the updated config.
  state.emit_event(WmEvent::UserConfigChanged {
    config_path: config
      .path
      .to_str()
      .context("Invalid config path.")?
      .to_string(),
    config_string: config.value_str.clone(),
    parsed_config: config.value.clone(),
  });

  // Run config reload commands.
  state.pending_sync.defer_reload_commands(
    config.value.general.config_reload_commands.clone(),
  );
  run_deferred_reload_commands(state, config)?;

  #[cfg(target_os = "windows")]
  if old_config.general.game_desktop.game_processes
    != config.value.general.game_desktop.game_processes
  {
    // The selected app can already be fullscreen behind the assignment
    // dialog. Reclassify once rather than waiting for another focus event.
    for window in state.dispatcher.visible_windows()? {
      if let Err(error) =
        crate::game_desktop::route_window(&window, state, config)
      {
        warn!(
          ?error,
          "Could not reclassify application after config reload"
        );
      }
    }
  }

  Ok(())
}

pub(crate) fn run_deferred_reload_commands(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  #[cfg(target_os = "windows")]
  if state.game_desktop.suspended {
    return Ok(());
  }
  if state.is_paused {
    return Ok(());
  }
  let commands = state.pending_sync.take_reload_commands();
  if commands.is_empty() {
    return Ok(());
  }
  WindowManager::run_commands(
    &commands,
    state.focused_container().context("No focused container.")?,
    state,
    config,
  )?;
  Ok(())
}

/// Update configs of active workspaces.
fn update_workspace_configs(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspaces = state.workspaces();

  for workspace in &workspaces {
    let monitor = workspace.monitor().context("No monitor.")?;

    let workspace_config = config
      .value
      .workspaces
      .iter()
      .find(|config| config.name == workspace.config().name)
      .or_else(|| {
        // When the workspace config is not found, the current name of the
        // workspace has been removed. So, we reassign the first suitable
        // workspace config to the workspace.
        config
          .workspace_config_for_monitor(&monitor, &workspaces)
          .or_else(|| config.next_inactive_workspace_config(&workspaces))
      });

    match workspace_config {
      None => {
        warn!(
          "Unable to update workspace config. No available workspace configs."
        );
      }
      Some(workspace_config) => {
        if *workspace_config != workspace.config() {
          workspace.set_config(workspace_config.clone());

          sort_workspaces(&monitor, config)?;

          state.emit_event(WmEvent::WorkspaceUpdated {
            updated_workspace: workspace.to_dto()?,
          });
        }
      }
    }
  }

  Ok(())
}

/// Updates outer gap of workspaces and inner gaps of tiling containers.
fn update_container_gaps(state: &mut WmState, config: &UserConfig) {
  let tiling_containers = state
    .root_container
    .self_and_descendants()
    .filter_map(|container| container.as_tiling_container().ok());

  for container in tiling_containers {
    container.set_gaps_config(config.value.gaps.clone());
  }

  for workspace in state.workspaces() {
    workspace.set_gaps_config(config.value.gaps.clone());
    workspace.set_tiling_method(
      config.value.window_behavior.tiling_method.clone(),
    );
  }
}

#[cfg(target_os = "windows")]
fn update_window_effects(
  old_config: &ParsedConfig,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  let window_effects = &config.value.window_effects;
  let old_window_effects = &old_config.window_effects;

  // Window border effects are left at system defaults if disabled in the
  // config. However, when transitioning from colored borders to having
  // them disabled, it's best to reset to the system defaults.
  if !window_effects.focused_window.border.enabled
    && old_window_effects.focused_window.border.enabled
  {
    if let Ok(window) = focused_container.as_window_container() {
      state.pending_sync.queue_reload_reset(
        window.id(),
        ReloadReset {
          border: true,
          ..ReloadReset::default()
        },
      );
      state
        .layout_memory
        .sync_tasks
        .cancel(window.id(), crate::sync_tasks::Operation::ReloadReset);
    }
  }

  if !window_effects.other_windows.border.enabled
    && old_window_effects.other_windows.border.enabled
  {
    let unfocused_windows = state
      .windows()
      .into_iter()
      .filter(|window| window.id() != focused_container.id());

    for window in unfocused_windows {
      state.pending_sync.queue_reload_reset(
        window.id(),
        ReloadReset {
          border: true,
          ..ReloadReset::default()
        },
      );
      state
        .layout_memory
        .sync_tasks
        .cancel(window.id(), crate::sync_tasks::Operation::ReloadReset);
    }
  }

  state.pending_sync.queue_all_effects_update();

  Ok(())
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use wm_common::{HideMethod, InvokeCommand};

  use super::*;

  #[test]
  fn game_desktop_reload_defers_visibility_taskbar_borders_and_reload_commands(
  ) {
    let (mut state, mut config, _, _, a, b) =
      crate::layout_integration_tests::fixture();
    config.value.general.game_desktop.enabled = true;
    config.value.general.hide_method = HideMethod::Cloak;
    config.value.general.show_all_in_taskbar = false;
    config.value.window_effects.focused_window.border.enabled = true;
    config.value.window_effects.other_windows.border.enabled = true;
    let directory = std::env::temp_dir()
      .join(format!("glazewm-reload-game-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    config.path = directory.join("config.yaml");
    std::fs::write(&config.path, "general:\n  game_desktop: {enabled: true}\n  hide_method: hide\n  show_all_in_taskbar: true\n  config_reload_commands: ['wm-redraw']\nwindow_behavior:\n  tiling_method: bsp\nwindow_effects:\n  focused_window:\n    border: {enabled: false}\n  other_windows:\n    border: {enabled: false}\nworkspaces:\n  - name: '1'\n  - name: '2'\n").unwrap();
    state.game_desktop.suspended = true;
    reload_config(&mut state, &mut config).unwrap();
    assert_eq!(config.value.general.hide_method, HideMethod::Hide);
    for id in [a.id(), b.id()] {
      assert_eq!(
        state.pending_sync.reload_resets().get(&id),
        Some(&ReloadReset {
          visibility: true,
          taskbar: true,
          border: true,
        })
      );
    }
    crate::commands::general::platform_sync(&mut state, &config).unwrap();
    assert_eq!(state.test_platform_sync.attempts, 0);
    assert_eq!(state.pending_sync.reload_resets().len(), 2);
    let deferred = state.pending_sync.take_reload_commands();
    assert_eq!(deferred, vec![InvokeCommand::WmRedraw]);
    state.pending_sync.defer_reload_commands(deferred);
    state.game_desktop.suspended = false;
    run_deferred_reload_commands(&mut state, &mut config).unwrap();
    assert!(state.pending_sync.take_reload_commands().is_empty());
    crate::commands::general::platform_sync(&mut state, &config).unwrap();
    assert_eq!(state.test_platform_sync.attempts, 1);
    assert!(state.pending_sync.reload_resets().is_empty());
    std::fs::remove_file(&config.path).unwrap();
    std::fs::remove_dir(&directory).unwrap();
  }
}
