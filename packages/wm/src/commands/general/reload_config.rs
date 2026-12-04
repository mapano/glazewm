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
  // Keep reference to old config for comparison.
  let old_config = config.value.clone();

  // Re-evaluate user config file and set its values in state.
  config.reload()?;

  if old_config.general.managed_monitors
    != config.value.general.managed_monitors
  {
    let displays = crate::events::read_displays(&state.dispatcher)?;
    crate::events::handle_display_settings_changed(
      state, config, displays,
    )?;
  }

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
    parsed_config: serde_json::to_value(&config.value)?,
  });

  // Run config reload commands.
  state.pending_sync.defer_reload_commands(
    config.value.general.config_reload_commands.clone(),
  );
  run_deferred_reload_commands(state, config)?;

  #[cfg(target_os = "windows")]
  if old_config.general.game_desktop.enabled
    != config.value.general.game_desktop.enabled
    || old_config.general.game_desktop.game_processes
      != config.value.general.game_desktop.game_processes
    || old_config.general.game_desktop.routing_monitors
      != config.value.general.game_desktop.routing_monitors
    || old_config.general.game_desktop.preferred_monitor
      != config.value.general.game_desktop.preferred_monitor
  {
    // Enumerate and route native windows only after a successful commit.
    state.pending_sync.reclassify_games =
      config.value.general.game_desktop.enabled;
  }

  info!("Config reloaded.");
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
    state
      .focused_container()
      .unwrap_or_else(|| state.root_container.clone().into()),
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
  use std::{fs, path::PathBuf};

  use wm_common::{HideMethod, InvokeCommand, WindowRuleEvent};

  use super::*;
  use crate::{
    layout_integration_tests::{fixture, manager},
    layout_memory::LayoutSnapshot,
  };

  const WORKSPACES: &str = "workspaces:\n  - name: '1'\n  - name: '2'\n";

  struct Profile(PathBuf);

  impl Profile {
    fn new() -> Self {
      Self(
        std::env::temp_dir()
          .join(format!("glazewm-reload-{}.yaml", uuid::Uuid::new_v4())),
      )
    }

    fn write(&self, text: &str) {
      fs::write(&self.0, text).unwrap();
    }
  }

  impl Drop for Profile {
    fn drop(&mut self) {
      let _ = fs::remove_file(&self.0);
    }
  }

  #[test]
  fn older_config_keeps_rule_order_and_default_game_settings() {
    let profile = Profile::new();
    profile.write(&format!(
      r#"
general:
  window_animations: true
  hide_method: hide
{WORKSPACES}window_rules:
  - commands: ['move --workspace 2', 'set-floating']
    match: [{{window_title: {{equals: A}}}}]
  - commands: ['move --workspace 1']
    match:
      - window_title: {{regex: '^A$'}}
  - commands: ['ignore']
    match:
      - window_title: {{equals: blocked}}
"#
    ));
    let config = UserConfig::new(Some(profile.0.clone())).unwrap();
    let (_, _, _, _, a, _) = fixture();
    let a: crate::models::WindowContainer = a.into();
    let properties = a.native_properties();
    assert!(!config.value.general.game_desktop.enabled);
    assert!(config.value.general.game_desktop.game_processes.is_empty());
    assert_eq!(config.value.general.hide_method, HideMethod::Hide);
    assert_eq!(
      config
        .initial_workspace_name_for_window(&properties)
        .as_deref(),
      Some("2")
    );
    let matching =
      config.pending_window_rules(&a, &WindowRuleEvent::Manage);
    assert_eq!(matching, config.value.window_rules[..2]);
    assert!(!config.ignores_on_manage(&properties));
    let mut blocked = properties;
    blocked.title = "blocked".into();
    assert!(config.ignores_on_manage(&blocked));
  }

  #[test]
  fn missing_or_invalid_reload_keeps_live_settings_without_creating_sample(
  ) {
    let (mut state, _, _, _, a, _) = fixture();
    state.test_finish_initialization();
    let profile = Profile::new();
    let good = format!("general: {{hide_method: hide}}\n{WORKSPACES}");
    profile.write(&good);
    let mut config = UserConfig::new(Some(profile.0.clone())).unwrap();
    let mut wm = manager(state);
    let before = LayoutSnapshot::capture(&wm.state);
    fs::remove_file(&profile.0).unwrap();
    let commands = vec![InvokeCommand::WmReloadConfig];
    assert!(wm
      .process_commands(&commands, Some(a.id()), &mut config)
      .is_err());
    assert!(!profile.0.exists());
    for bad in [
      "workspaces: [".to_owned(),
      format!("{WORKSPACES}window_rules:\n  - commands: ['move --workspace nowhere']\n    match: []\n"),
      format!("general: {{game_desktop: {{work_desktop: invalid}}}}\n{WORKSPACES}"),
      format!("general: {{config_reload_commands: [wm-reload-config]}}\n{WORKSPACES}"),
    ] {
      profile.write(&bad);
      assert!(wm.process_commands(&commands, Some(a.id()), &mut config).is_err());
      assert_eq!(fs::read_to_string(&profile.0).unwrap(), bad);
      assert_eq!(config.value_str, good);
      assert_eq!(config.value.general.hide_method, HideMethod::Hide);
      assert_eq!(LayoutSnapshot::capture(&wm.state), before);
      assert_eq!(wm.state.test_platform_sync.attempts, 0);
      assert!(wm.event_rx.try_recv().is_err());
    }
  }

  #[test]
  fn rejected_reload_restores_the_rule_cache_workspaces_and_pending_work()
  {
    let (mut state, _, one, _, a, _) = fixture();
    state.test_finish_initialization();
    let profile = Profile::new();
    let good = format!("{WORKSPACES}window_rules:\n  - commands: ['move --workspace 2']\n    match: [{{window_title: {{equals: A}}}}]\n");
    profile.write(&good);
    let mut config = UserConfig::new(Some(profile.0.clone())).unwrap();
    let previous = one.config();
    let mut wm = manager(state);
    let original = LayoutSnapshot::capture(&wm.state);
    profile.write("workspaces:\n  - name: '1'\n    display_name: Changed\n  - name: '2'\ngeneral:\n  hide_method: hide\n  config_reload_commands: ['wm-layout-restore']\nwindow_rules:\n  - commands: ['move --workspace 1']\n    match: [{window_title: {equals: A}}]\n");
    let error = wm
      .process_commands(
        &vec![InvokeCommand::WmReloadConfig],
        Some(a.id()),
        &mut config,
      )
      .unwrap_err();
    assert!(
      format!("{error:#}").contains("Layout restoration is disabled")
    );
    assert_eq!(config.value_str, good);
    assert_eq!(one.config(), previous);
    assert_eq!(
      config
        .initial_workspace_name_for_window(&a.native_properties())
        .as_deref(),
      Some("2")
    );
    assert_eq!(LayoutSnapshot::capture(&wm.state), original);
    assert!(!wm.state.has_pending_platform_sync());
    assert!(wm.event_rx.try_recv().is_err());
  }

  #[test]
  fn native_failure_after_reload_keeps_the_new_configuration_and_reports_pending_sync(
  ) {
    let (mut state, _, _, _, a, _) = fixture();
    state.test_finish_initialization();
    state.test_platform_sync.failure = Some("native sync failed".into());
    let profile = Profile::new();
    profile.write(WORKSPACES);
    let mut config = UserConfig::new(Some(profile.0.clone())).unwrap();
    let mut wm = manager(state);
    let updated = format!("general:\n  hide_method: hide\n  game_desktop: {{enabled: true, game_processes: [MyGame]}}\n{WORKSPACES}");
    profile.write(&updated);
    let result = wm
      .process_commands(
        &vec![InvokeCommand::WmReloadConfig],
        Some(a.id()),
        &mut config,
      )
      .unwrap();
    assert!(result.sync_pending);
    assert_eq!(config.value_str, updated);
    assert!(wm.state.pending_sync.reclassify_games);
    assert_eq!(wm.state.test_platform_sync.attempts, 1);
    assert!(std::iter::from_fn(|| wm.event_rx.try_recv().ok()).any(|event| matches!(event, WmEvent::UserConfigChanged { config_string, .. } if config_string == updated)));
  }

  #[test]
  fn failed_reload_hooks_deferred_while_paused_are_rolled_back_once() {
    let (mut state, _, _, _, a, _) = fixture();
    state.test_finish_initialization();
    state.is_paused = true;
    let profile = Profile::new();
    profile.write(WORKSPACES);
    let mut config = UserConfig::new(Some(profile.0.clone())).unwrap();
    let mut wm = manager(state);
    let updated = format!("general:\n  hide_method: hide\n  config_reload_commands: ['move --workspace 2', 'wm-layout-restore']\n{WORKSPACES}");
    profile.write(&updated);
    assert!(wm
      .process_commands(
        &vec![InvokeCommand::WmReloadConfig],
        Some(a.id()),
        &mut config
      )
      .is_ok());
    assert_eq!(wm.state.test_platform_sync.attempts, 0);
    assert!(wm.state.pending_sync.has_reload_commands());
    assert_eq!(config.value_str, updated);
    assert!(matches!(
      wm.event_rx.try_recv().unwrap(),
      WmEvent::UserConfigChanged { .. }
    ));
    let before = LayoutSnapshot::capture(&wm.state);
    wm.state.pending_sync.reset_after_pause();
    wm.state.is_paused = false;
    wm.apply_deferred_reload_commands(&mut config);
    assert_eq!(LayoutSnapshot::capture(&wm.state), before);
    assert!(!wm.state.pending_sync.has_reload_commands());
    assert_eq!(config.value_str, updated);
    assert!(wm
      .state
      .layout_memory
      .error
      .as_ref()
      .unwrap()
      .contains("Layout restoration is disabled"));
    let history = wm.state.layout_memory.history.len();
    wm.apply_deferred_reload_commands(&mut config);
    assert_eq!(wm.state.layout_memory.history.len(), history);
  }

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
