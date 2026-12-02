//! Pure integration adapter: cached window data + inert unique handles.
//! No hooks, processes, real windows, or platform synchronization are
//! started.
use wm_common::{
  FloatingStateConfig, ParsedConfig, TilingMethod, WindowState,
};
use wm_platform::{Dispatcher, NativeWindow, Point, Rect};

use crate::{
  commands::{
    container::{
      attach_container, detach_container, flatten_child_split_containers,
    },
    window::{attach_bsp_container, update_window_state},
  },
  layout::{self, TreeCheckpoint},
  layout_memory::{self, LayoutSnapshot},
  models::{Container, Monitor, TilingWindow, Workspace},
  traits::{
    CommonGetters, PositionGetters, TilingSizeGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

pub(crate) fn fixture() -> (
  WmState,
  UserConfig,
  Workspace,
  Workspace,
  TilingWindow,
  TilingWindow,
) {
  let a = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(101))
    .title("A".into())
    .call();
  let b = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(102))
    .title("B".into())
    .call();
  let one = Workspace::mock()
    .name("1".into())
    .tiling_containers(vec![a.clone().into()])
    .call();
  let two = Workspace::mock().name("2".into()).call();
  one.set_tiling_method(TilingMethod::Bsp);
  two.set_tiling_method(TilingMethod::Bsp);
  let monitor = Monitor::mock()
    .working_area(Rect::from_xy(0, 0, 1200, 800))
    .workspaces(vec![one.clone(), two.clone()])
    .call();
  let (events, _) = tokio::sync::mpsc::unbounded_channel();
  let (exit, _) = tokio::sync::mpsc::unbounded_channel();
  let state = WmState::new(Dispatcher::mock(), events, exit);
  attach_container(
    &monitor.into(),
    &state.root_container.clone().into(),
    None,
  )
  .unwrap();
  let mut value = ParsedConfig::default();
  // Restoration tests explicitly opt into retaining layouts.
  value.general.remember_window_layout = true;
  value.window_behavior.tiling_method = TilingMethod::Bsp;
  value.workspaces = vec![one.config(), two.config()];
  let config = UserConfig::for_tests(value);
  attach_bsp_container(
    &b.clone().into(),
    &a.clone().into(),
    &config.value.gaps,
  )
  .unwrap();
  (state, config, one, two, a, b)
}

pub(crate) fn manager(mut state: WmState) -> crate::wm::WindowManager {
  let event_rx = state.test_event_receiver();
  let (_, exit_rx) = tokio::sync::mpsc::unbounded_channel();
  crate::wm::WindowManager {
    state,
    event_rx,
    exit_rx,
    unmanaged_event_summary: Default::default(),
  }
}

#[test]
fn cleanup_recovers_a_missed_application_after_transient_admission_failure(
) {
  let (state, mut config, one, two, a, b) = fixture();
  let mut wm = manager(state);
  let native = NativeWindow::mock_with_id(919766);
  let recovered = TilingWindow::mock()
    .native(native.clone())
    .title("Code".into())
    .call();
  let candidates = vec![
    a.native().clone(),
    b.native().clone(),
    native.clone(),
    native.clone(),
  ];
  let mut attempts = 0;
  wm.reconcile_unmanaged_windows(
    candidates.clone(),
    &mut config,
    |_, _, _| {
      attempts += 1;
      anyhow::bail!(
        "Shell ownership unavailable during application startup"
      )
    },
  )
  .unwrap();
  assert_eq!(attempts, 2);
  assert!(wm.state.window_from_native(&native).is_none());
  wm.reconcile_unmanaged_windows(
    candidates,
    &mut config,
    |_, state, _| {
      attempts += 1;
      attach_container(
        &recovered.clone().into(),
        &two.clone().into(),
        None,
      )?;
      assert_eq!(state.windows().len(), 3);
      Ok(())
    },
  )
  .unwrap();
  // Existing and already recovered HWNDs are skipped.
  assert_eq!(attempts, 3);
  assert_eq!(
    wm.state
      .window_from_native(&native)
      .unwrap()
      .workspace()
      .unwrap()
      .id(),
    two.id()
  );
  assert_eq!(a.workspace().unwrap().id(), one.id());
  assert_eq!(b.workspace().unwrap().id(), one.id());
  layout::validate(&wm.state.root_container.clone().into()).unwrap();
}

#[test]
fn reconciliation_rolls_back_a_failed_candidate_without_losing_another_recovery(
) {
  let (state, mut config, _, two, _, _) = fixture();
  let mut wm = manager(state);
  let bad = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(901))
    .call();
  let good = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(902))
    .call();
  let candidates = vec![bad.native().clone(), good.native().clone()];
  wm.reconcile_unmanaged_windows(
    candidates,
    &mut config,
    |native, _, _| {
      let window = if native == *bad.native() { &bad } else { &good };
      attach_container(&window.clone().into(), &two.clone().into(), None)?;
      anyhow::ensure!(native != *bad.native(), "Failed after attachment");
      Ok(())
    },
  )
  .unwrap();
  assert!(wm.state.window_from_native(&bad.native()).is_none());
  assert!(wm.state.window_from_native(&good.native()).is_some());
  layout::validate(&wm.state.root_container.clone().into()).unwrap();
}

#[test]
fn reconciliation_never_admits_windows_while_paused() {
  let (state, mut config, _, _, _, _) = fixture();
  let mut wm = manager(state);
  let candidates = vec![NativeWindow::mock_with_id(919766)];
  wm.state.is_paused = true;
  wm.reconcile_unmanaged_windows(candidates, &mut config, |_, _, _| {
    panic!("Paused admission")
  })
  .unwrap();
  assert_eq!(wm.state.windows().len(), 2);
}

/// Disabling layout memory never reads or replaces an existing layout
/// file.
#[test]
fn disabled_layout_memory_leaves_saved_file_untouched() {
  let (mut state, mut config, _, _, _, _) = fixture();
  config.value.general.remember_window_layout = false;
  let directory = std::env::temp_dir()
    .join(format!("glazewm-no-history-{}", uuid::Uuid::new_v4()));
  std::fs::create_dir_all(&directory).unwrap();
  config.path = directory.join("config.yaml");
  let path = layout_memory::LayoutMemory::path(&config);
  // Invalid JSON proves loading was skipped rather than merely successful.
  std::fs::write(&path, b"do not load or replace").unwrap();
  state.layout_memory.load(&config);
  assert!(state.layout_memory.saved.is_none());
  assert!(state.layout_memory.error.is_none());
  state.layout_memory.dirty_since = Some(std::time::Instant::now());
  crate::wm::WindowManager::save_layout(&mut state, &config).unwrap();
  assert_eq!(std::fs::read(&path).unwrap(), b"do not load or replace");
  assert!(state.layout_memory.dirty_since.is_none());
  std::fs::remove_file(&path).unwrap();
  crate::wm::WindowManager::save_layout(&mut state, &config).unwrap();
  assert!(!path.exists());
  std::fs::remove_dir(&directory).unwrap();
}

/// Windows return to the current tree without retaining an earlier layout.
#[test]
fn disabled_layout_memory_retiles_without_snapshots() {
  let (mut state, mut config, _, _, a, _) = fixture();
  assert!(!ParsedConfig::default().general.remember_window_layout);
  config.value.general.remember_window_layout = false;
  let floating = update_window_state(
    a.into(),
    WindowState::Floating(FloatingStateConfig::default()),
    &mut state,
    &config,
  )
  .unwrap();
  assert!(state.layout_memory.temporary.is_empty());
  assert!(floating
    .as_non_tiling_window()
    .unwrap()
    .insertion_target()
    .is_none());
  update_window_state(floating, WindowState::Tiling, &mut state, &config)
    .unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
  assert!(state.layout_memory.temporary.is_empty());
}

/// Edits with memory disabled do not populate undo or schedule
/// persistence.
#[test]
fn disabled_layout_memory_does_not_record_edits() {
  let (state, mut config, _, _, a, _) = fixture();
  config.value.general.remember_window_layout = false;
  let mut wm = manager(state);
  wm.state.is_paused = true;
  wm.transaction(&mut config, "resize without history".into(), |_, _| {
    crate::commands::container::resize_tiling_container(&a.into(), 0.7);
    Ok(())
  })
  .unwrap();
  assert!(wm.state.layout_memory.undo.is_empty());
  assert!(wm.state.layout_memory.redo.is_empty());
  assert!(wm.state.layout_memory.drag_before.is_none());
  assert!(wm.state.layout_memory.dirty_since.is_none());
}

/// Adds another level to the existing BSP fixture and assigns uneven
/// sizes.
fn nested_fixture() -> (WmState, UserConfig, TilingWindow) {
  let (state, config, _, _, a, b) = fixture();
  crate::commands::container::resize_tiling_container(
    &a.clone().into(),
    0.6217009,
  );
  let c = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(103))
    .call();
  attach_bsp_container(&c.into(), &b.into(), &config.value.gaps).unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
  (state, config, a)
}

#[test]
fn nested_removal_preserves_proportion_sum() {
  let (state, _, a) = nested_fixture();
  detach_container(a.into()).unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn nested_replacement_preserves_proportions() {
  let (state, _, a) = nested_fixture();
  let replacement = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(104))
    .call();
  crate::commands::container::replace_container(
    &replacement.clone().into(),
    &a.parent().unwrap(),
    a.index(),
  )
  .unwrap();
  assert!((replacement.tiling_size() - 0.6217009).abs() < 0.001);
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn nested_minimize_restore_preserves_proportions() {
  let (mut state, config, a) = nested_fixture();
  let expected = LayoutSnapshot::capture(&state);
  let minimized = update_window_state(
    a.into(),
    WindowState::Minimized,
    &mut state,
    &config,
  )
  .unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
  update_window_state(minimized, WindowState::Tiling, &mut state, &config)
    .unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
  assert_eq!(expected, LayoutSnapshot::capture(&state));
}

#[test]
fn redraw_excludes_windows_inside_a_detached_subtree() {
  let (mut state, _, one, _, a, _) = fixture();
  let split = a.parent().unwrap();
  state.pending_sync.queue_container_to_redraw(split.clone());
  detach_container(split).unwrap();
  assert!(!a.is_detached());
  assert!(a.workspace().is_none());
  assert!(state.windows_to_redraw().is_empty());
  assert_eq!(one.child_count(), 0);
}

#[test]
fn logical_focus_is_published_once_even_when_native_sync_is_blocked() {
  let (state, config, _, two, _, _) = fixture();
  let mut wm = manager(state);
  wm.state.test_finish_initialization();
  crate::commands::workspace::focus_workspace(
    crate::models::WorkspaceTarget::Name(two.config().name),
    &mut wm.state,
    &config,
  )
  .unwrap();
  wm.state.layout_memory.global_sync_failure =
    Some(layout_memory::SyncFailure {
      attempts: 5,
      next_attempt: std::time::Instant::now(),
      error: "native backend unavailable".into(),
    });
  crate::commands::general::platform_sync(&mut wm.state, &config).unwrap();
  let event = wm.event_rx.try_recv().unwrap();
  let wm_common::WmEvent::FocusChanged {
    focused_container: wm_common::ContainerDto::Workspace(workspace),
  } = event
  else {
    panic!("Expected focus on the empty target workspace")
  };
  assert_eq!(workspace.id, two.id());
  assert!(workspace.has_focus);
  assert!(workspace.is_displayed);
  assert!(wm.state.pending_sync.needs_focus_update());
  assert_eq!(wm.state.test_platform_sync.attempts, 0);
  wm.state.pending_sync.queue_focus_retry();
  crate::commands::general::platform_sync(&mut wm.state, &config).unwrap();
  assert!(wm.event_rx.try_recv().is_err());
}

#[test]
fn native_focus_ack_does_not_swallow_pending_ipc_notification() {
  let (state, config, _, _, _, _) = fixture();
  let mut wm = manager(state);
  wm.state.test_finish_initialization();
  wm.state.pending_sync.queue_focus_change();
  wm.state.pending_sync.acknowledge_focus();
  assert!(wm.state.pending_sync.has_changes());
  crate::commands::general::platform_sync(&mut wm.state, &config).unwrap();
  assert!(matches!(
    wm.event_rx.try_recv().unwrap(),
    wm_common::WmEvent::FocusChanged { .. }
  ));
  assert!(wm.event_rx.try_recv().is_err());
}

#[test]
fn redraw_resolves_replaced_windows_and_deduplicates_requests() {
  let (mut state, config, one, _, a, _) = fixture();
  state.pending_sync.queue_container_to_redraw(a.clone());
  let replacement = update_window_state(
    a.clone().into(),
    WindowState::Floating(FloatingStateConfig::default()),
    &mut state,
    &config,
  )
  .unwrap();
  state.pending_sync.clear();
  state.pending_sync.queue_container_to_redraw(a.clone());
  let redraw = state.windows_to_redraw();
  assert_eq!(redraw.len(), 1);
  assert_eq!(redraw[0].state(), replacement.state());
  assert_eq!(redraw[0].workspace().unwrap().id(), one.id());
  state.pending_sync.queue_container_to_redraw(one);
  let redraw = state.windows_to_redraw();
  assert_eq!(redraw.iter().filter(|w| w.id() == a.id()).count(), 1);
}

#[test]
fn sync_backoff_survives_event_bursts_and_stops_after_five_attempts() {
  let (mut state, config, one, two, _, _) = fixture();
  state
    .pending_sync
    .queue_workspace_transition(one.clone(), two.clone())
    .queue_container_to_redraw(one)
    .queue_focus_change();
  state.pending_sync.acknowledge_redraw();
  assert!(state.pending_sync.workspace_transition().is_none());
  assert!(state.pending_sync.needs_focus_update());
  state.test_platform_sync.failure = Some("Access denied".into());
  for expected in 1..=5 {
    if let Some(failure) = state.layout_memory.global_sync_failure.as_mut()
    {
      failure.next_attempt = std::time::Instant::now();
    }
    assert!(crate::commands::general::platform_sync(&mut state, &config)
      .is_err());
    // Make time deterministic: simulate many events before the retry
    // deadline.
    state
      .layout_memory
      .global_sync_failure
      .as_mut()
      .unwrap()
      .next_attempt =
      std::time::Instant::now() + std::time::Duration::from_secs(60);
    for _ in 0..100 {
      crate::commands::general::platform_sync(&mut state, &config)
        .unwrap();
    }
    assert_eq!(state.test_platform_sync.attempts, expected);
  }
  state
    .layout_memory
    .global_sync_failure
    .as_mut()
    .unwrap()
    .next_attempt = std::time::Instant::now();
  crate::commands::general::platform_sync(&mut state, &config).unwrap();
  assert_eq!(state.test_platform_sync.attempts, 5);
  assert!(state.pending_sync.has_changes());

  // Characterize the remaining global-gate limitation: even after the
  // backend recovers, fresh work for another workspace cannot run until
  // an explicit command resets the exhausted global failure.
  state.test_platform_sync.failure = None;
  state.pending_sync.queue_container_to_redraw(two);
  crate::commands::general::platform_sync(&mut state, &config).unwrap();
  assert_eq!(state.test_platform_sync.attempts, 5);
  assert!(state.pending_sync.has_changes());
}

#[test]
fn initial_ignore_rules_are_detected_before_window_mutations() {
  let (_, _, _, _, a, _) = fixture();
  let value: ParsedConfig = serde_yaml::from_str("workspaces:\n  - name: '1'\nwindow_rules:\n  - commands: ['move --workspace 1', 'ignore']\n    match:\n      - window_title: {equals: A}\n  - commands: ['set-floating']\n    match:\n      - window_title: {equals: A}\n").unwrap();
  let config = UserConfig::for_tests(value);
  assert!(config.ignores_on_manage(&a.native_properties()));
  a.update_native_properties(|properties| {
    properties.title = "Unmatched".into()
  });
  assert!(!config.ignores_on_manage(&a.native_properties()));
}

#[test]
fn command_batch_rolls_back_before_platform_sync() {
  use wm_common::InvokeCommand;
  let (state, mut config, one, _, a, _) = fixture();
  let mut wm = manager(state);
  let before = LayoutSnapshot::capture(&wm.state);
  let commands = vec![
    InvokeCommand::ToggleTilingDirection,
    InvokeCommand::Swap {
      direction: None,
      container_id: Some(uuid::Uuid::new_v4()),
    },
  ];
  assert!(wm
    .process_commands(&commands, Some(a.id()), &mut config)
    .is_err());
  assert_eq!(LayoutSnapshot::capture(&wm.state), before);
  assert!(one.next_split_direction(a.id()).is_none());
  assert_eq!(wm.state.test_platform_sync.attempts, 0);
  assert!(wm.state.layout_memory.undo.is_empty());
  assert!(wm
    .state
    .layout_memory
    .history
    .back()
    .unwrap()
    .result
    .contains("rolled back"));
}

#[test]
fn reload_keeps_manual_positions_and_bad_config_keeps_last_good_value() {
  use wm_common::InvokeCommand;
  let (state, mut config, one, _, a, b) = fixture();
  let path = std::env::temp_dir()
    .join(format!("glazewm-config-test-{}.yaml", uuid::Uuid::new_v4()));
  std::fs::write(&path, "workspaces:\n  - name: '1'\n  - name: '2'\nwindow_behavior:\n  tiling_method: bsp\nwindow_rules:\n  - commands: ['move --workspace 2']\n    match:\n      - window_title: {equals: A}\n").unwrap();
  config.path = path.clone();
  let mut wm = manager(state);
  wm.process_commands(
    &vec![InvokeCommand::WmReloadConfig],
    Some(a.id()),
    &mut config,
  )
  .unwrap();
  assert_eq!(a.workspace().unwrap().id(), one.id());
  assert_eq!(b.workspace().unwrap().id(), one.id());
  let good = config.value_str.clone();
  std::fs::write(&path, "workspaces: [").unwrap();
  assert!(wm
    .process_commands(
      &vec![InvokeCommand::WmReloadConfig],
      Some(a.id()),
      &mut config
    )
    .is_err());
  assert_eq!(config.value_str, good);
  assert_eq!(a.workspace().unwrap().id(), one.id());
  std::fs::remove_file(path).unwrap();
}

#[test]
fn global_pause_binding_overrides_conflicting_resize_mode() {
  let value: ParsedConfig = serde_yaml::from_str("workspaces:\n  - name: '1'\nkeybindings:\n  - bindings: ['alt+shift+p']\n    commands: ['wm-toggle-pause']\nbinding_modes:\n  - name: resize\n    keybindings:\n      - bindings: ['alt+shift+p']\n        commands: ['resize --width +2%']\n").unwrap();
  let config = UserConfig::for_tests(value);
  let active = config
    .active_keybinding_configs(&config.value.binding_modes, true)
    .collect::<Vec<_>>();
  assert_eq!(active.len(), 1);
  assert_eq!(
    active[0].commands,
    vec![wm_common::InvokeCommand::WmTogglePause]
  );
}

#[test]
fn inactive_workspace_keeps_lock_and_direction_without_keep_alive() {
  use crate::traits::TilingDirectionGetters;
  let (mut state, config, _, two, _, _) = fixture();
  two.set_tiling_direction(wm_common::TilingDirection::Vertical);
  two.set_layout_locked(true).unwrap();
  crate::commands::workspace::deactivate_workspace(two, &mut state)
    .unwrap();
  assert!(state.workspace_by_name("2").is_none());
  let saved = LayoutSnapshot::capture(&state);
  assert!(
    saved
      .workspaces
      .iter()
      .find(|w| w.name == "2")
      .unwrap()
      .locked
  );
  crate::commands::workspace::activate_workspace(
    Some("2"),
    None,
    &mut state,
    &config,
  )
  .unwrap();
  let restored = state.workspace_by_name("2").unwrap();
  assert!(restored.is_layout_locked());
  assert_eq!(
    restored.tiling_direction(),
    wm_common::TilingDirection::Vertical
  );
}

#[test]
fn command_undo_redo_retains_new_window_and_sync_failure_retains_work() {
  use wm_common::InvokeCommand;
  let (state, mut config, _, two, a, b) = fixture();
  let mut wm = manager(state);
  let before = (a.to_rect().unwrap(), b.to_rect().unwrap());
  wm.state.test_platform_sync.failure =
    Some("Injected transient setter failure".into());
  assert!(
    wm.process_commands(
      &vec![InvokeCommand::Swap {
        direction: None,
        container_id: Some(b.id())
      }],
      Some(a.id()),
      &mut config
    )
    .unwrap()
    .sync_pending
  );
  assert!(wm.state.pending_sync.has_changes());
  assert_ne!(a.to_rect().unwrap(), before.0);
  wm.state.test_platform_sync.failure = None;
  wm.state
    .layout_memory
    .global_sync_failure
    .as_mut()
    .unwrap()
    .next_attempt = std::time::Instant::now();
  crate::commands::general::platform_sync(&mut wm.state, &config).unwrap();
  assert!(!wm.state.pending_sync.has_changes());
  wm.process_commands(
    &vec![InvokeCommand::WmLayoutUndo],
    Some(a.id()),
    &mut config,
  )
  .unwrap();
  assert_eq!((a.to_rect().unwrap(), b.to_rect().unwrap()), before);
  let extra = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(103))
    .title("C".into())
    .call();
  attach_container(&extra.clone().into(), &two.into(), None).unwrap();
  wm.process_commands(
    &vec![InvokeCommand::WmLayoutRedo],
    Some(a.id()),
    &mut config,
  )
  .unwrap();
  assert_eq!(wm.state.windows().len(), 3);
  assert!(wm.state.container_by_id(extra.id()).is_some());
  layout::validate(&wm.state.root_container.clone().into()).unwrap();
}

#[test]
fn drop_all_four_sides_keeps_unique_tree() {
  for (x, y) in [(1, 400), (1198, 400), (600, 1), (600, 798)] {
    let (mut state, config, one, _, a, _) = fixture();
    let floating = update_window_state(
      a.into(),
      WindowState::Floating(FloatingStateConfig::default()),
      &mut state,
      &config,
    )
    .unwrap();
    flatten_child_split_containers(&one.clone().into()).unwrap();
    let window = crate::events::drop_at(
      floating.as_non_tiling_window().unwrap(),
      &Point { x, y },
      &mut state,
      &config,
    )
    .unwrap();
    layout::validate(&state.root_container.clone().into()).unwrap();
    assert_eq!(state.windows().len(), 2);
    assert_eq!(window.state(), WindowState::Tiling);
    detach_container(window.into()).unwrap();
    flatten_child_split_containers(&one.into()).unwrap();
    layout::validate(&state.root_container.clone().into()).unwrap();
  }
}

#[test]
fn temporary_float_restores_proportions_on_hidden_workspace() {
  let (mut state, config, one, two, a, b) = fixture();
  crate::commands::container::resize_tiling_container(
    &a.clone().into(),
    0.7,
  );
  let before = (a.to_rect().unwrap(), b.to_rect().unwrap());
  let floating = update_window_state(
    a.into(),
    WindowState::Floating(FloatingStateConfig::default()),
    &mut state,
    &config,
  )
  .unwrap();
  crate::commands::container::set_focused_descendant(&two.into(), None);
  assert!(!one.is_displayed());
  let restored = update_window_state(
    floating,
    WindowState::Tiling,
    &mut state,
    &config,
  )
  .unwrap();
  assert_eq!(before, (restored.to_rect().unwrap(), b.to_rect().unwrap()));
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn temporary_position_survives_serialization_and_new_container_ids() {
  let (mut source, config, _, _, a, b) = fixture();
  crate::commands::container::resize_tiling_container(
    &a.clone().into(),
    0.7,
  );
  let expected = (a.to_rect().unwrap(), b.to_rect().unwrap());
  update_window_state(
    a.into(),
    WindowState::Floating(FloatingStateConfig::default()),
    &mut source,
    &config,
  )
  .unwrap();
  let bytes =
    serde_json::to_vec(&LayoutSnapshot::capture(&source)).unwrap();
  let snapshot: LayoutSnapshot = serde_json::from_slice(&bytes).unwrap();
  assert_eq!(snapshot.temporary.len(), 1);
  let (mut restarted, config, _, _, a, b) = fixture();
  layout_memory::restore(&snapshot, &mut restarted, &config).unwrap();
  let floating = restarted.window_from_native(&a.native()).unwrap();
  let restored = update_window_state(
    floating,
    WindowState::Tiling,
    &mut restarted,
    &config,
  )
  .unwrap();
  assert_eq!(
    expected,
    (restored.to_rect().unwrap(), b.to_rect().unwrap())
  );
  layout::validate(&restarted.root_container.clone().into()).unwrap();
}

#[test]
fn legacy_layout_without_optional_fields_restores_window_order_and_sizes(
) -> anyhow::Result<()> {
  let (mut state, config, workspace, _, a, b) = fixture();
  let snapshot: LayoutSnapshot = serde_json::from_str(
    r#"{
      "version": 1,
      "workspaces": [{
        "name": "1", "monitor": "", "direction": "vertical", "locked": false,
        "children": [
          {"size": 0.75, "direction": null, "children": [],
           "window": {"id": "00000000-0000-4000-8000-000000000001",
                      "handle": 501, "process": "", "class": "", "title": "B"},
           "state": {"type": "tiling"}, "floating": null},
          {"size": 0.25, "direction": null, "children": [],
           "window": {"id": "00000000-0000-4000-8000-000000000002",
                      "handle": 502, "process": "", "class": "", "title": "A"},
           "state": {"type": "tiling"}, "floating": null}
        ]
      }]
    }"#,
  )?;

  layout_memory::restore(&snapshot, &mut state, &config)?;

  assert_eq!(
    workspace
      .children()
      .iter()
      .map(CommonGetters::id)
      .collect::<Vec<_>>(),
    vec![b.id(), a.id()]
  );
  assert_eq!(b.tiling_size().to_bits(), 0.75_f32.to_bits());
  assert_eq!(a.tiling_size().to_bits(), 0.25_f32.to_bits());
  assert!(b.to_rect()?.y() < a.to_rect()?.y());
  assert!(state.layout_memory.unresolved.is_empty());
  layout::validate(&state.root_container.as_container())
}

#[test]
fn missing_workspace_does_not_detach_an_exact_match() -> anyhow::Result<()>
{
  let (mut state, config, one, _, a, _) = fixture();
  let before = LayoutSnapshot::capture(&state);
  let mut snapshot = before.clone();
  snapshot.workspaces.retain(|layout| layout.name == "1");
  snapshot.workspaces[0].name = "retired".into();
  state.pending_sync.clear();

  layout_memory::restore(&snapshot, &mut state, &config)?;

  assert_eq!(a.workspace().unwrap().id(), one.id());
  assert_eq!(LayoutSnapshot::capture(&state), before);
  assert!(!state.pending_sync.has_changes());
  assert!(state.layout_memory.deferred.is_empty());
  assert_eq!(
    state.layout_memory.unresolved,
    vec!["retired: workspace no longer configured"]
  );
  layout::validate(&state.root_container.as_container())
}

#[test]
#[cfg(target_os = "windows")]
fn unplugged_monitor_is_remembered_while_the_layout_stays_visible(
) -> anyhow::Result<()> {
  let (mut state, config, one, _, a, _) = fixture();
  let monitor = one.monitor().unwrap();
  let mut properties = monitor.native_properties();
  properties.device_path = Some("connected display".into());
  monitor.set_native_properties(properties);
  let monitor_key = monitor.native_properties().stable_key();
  let before = a.to_rect()?;
  let mut snapshot = LayoutSnapshot::capture(&state);
  snapshot.workspaces.retain(|layout| layout.name == "1");
  snapshot.workspaces[0].monitor = "unplugged display".into();

  layout_memory::restore(&snapshot, &mut state, &config)?;

  assert_eq!(one.monitor().unwrap().id(), monitor.id());
  assert_eq!(a.to_rect()?, before);
  assert_eq!(
    LayoutSnapshot::capture(&state).workspaces[0].monitor,
    "unplugged display"
  );
  assert!(state.layout_memory.unresolved.is_empty());

  snapshot.workspaces[0].monitor = monitor_key.clone();
  layout_memory::restore(&snapshot, &mut state, &config)?;

  assert!(!state.layout_memory.monitor_homes.contains_key("1"));
  assert_eq!(
    LayoutSnapshot::capture(&state).workspaces[0].monitor,
    monitor_key
  );
  layout::validate(&state.root_container.as_container())
}

#[test]
fn delayed_window_recovers_its_saved_slot_in_an_untouched_layout(
) -> anyhow::Result<()> {
  let (mut state, config, _, _, a, b) = fixture();
  crate::commands::container::resize_tiling_container(
    &a.clone().into(),
    0.7,
  );
  let expected = (a.to_rect()?, b.to_rect()?);
  let snapshot = LayoutSnapshot::capture(&state);
  detach_container(a.into())?;
  layout_memory::restore(&snapshot, &mut state, &config)?;
  assert_eq!(state.layout_memory.deferred.len(), 1);
  let before_admission = LayoutSnapshot::capture(&state);

  let returning = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(105))
    .title("A".into())
    .call();
  attach_bsp_container(
    &returning.clone().into(),
    &b.clone().into(),
    &config.value.gaps,
  )?;
  layout_memory::restore_later_window(
    &returning.clone().into(),
    &before_admission,
    &mut state,
    &config,
  )?;

  assert_eq!((returning.to_rect()?, b.to_rect()?), expected);
  assert!(state.layout_memory.deferred.is_empty());
  assert!(state.layout_memory.unresolved.is_empty());
  layout::validate(&state.root_container.as_container())
}

#[test]
fn several_delayed_windows_preserve_the_same_manual_edit(
) -> anyhow::Result<()> {
  let (mut state, config, one, _, a, b) = fixture();
  let c = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(103))
    .title("C".into())
    .call();
  attach_bsp_container(
    &c.clone().into(),
    &b.clone().into(),
    &config.value.gaps,
  )?;
  let saved = LayoutSnapshot::capture(&state);
  detach_container(a.into())?;
  detach_container(b.into())?;
  layout_memory::restore(&saved, &mut state, &config)?;
  assert_eq!(state.layout_memory.deferred[0].pending_ids.len(), 2);

  let manual = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(104))
    .title("Manual".into())
    .call();
  attach_bsp_container(
    &manual.clone().into(),
    &c.into(),
    &config.value.gaps,
  )?;
  for (handle, title) in [(105, "A"), (106, "B")] {
    let before_admission = LayoutSnapshot::capture(&state);
    let returning = TilingWindow::mock()
      .native(NativeWindow::mock_with_id(handle))
      .title(title.into())
      .call();
    attach_bsp_container(
      &returning.clone().into(),
      &manual.clone().into(),
      &config.value.gaps,
    )?;
    let expected =
      layout_memory::WorkspaceLayout::capture(&one).tiling_signature();
    layout_memory::restore_later_window(
      &returning.into(),
      &before_admission,
      &mut state,
      &config,
    )?;
    assert_eq!(
      layout_memory::WorkspaceLayout::capture(&one).tiling_signature(),
      expected
    );
  }

  assert!(state.layout_memory.deferred.is_empty());
  layout::validate(&state.root_container.as_container())
}

#[test]
fn ambiguous_restarted_windows_are_not_assigned_by_order() {
  let (source, _, _, _, a, b) = fixture();
  a.update_native_properties(|p| p.title = "Identical".into());
  b.update_native_properties(|p| p.title = "Identical".into());
  let snapshot = LayoutSnapshot::capture(&source);
  let (mut restarted, config, _, two, a, b) = fixture();
  a.update_native_properties(|p| p.title = "Identical".into());
  b.update_native_properties(|p| p.title = "Identical".into());
  crate::commands::window::move_window_to_workspace(
    a.clone().into(),
    crate::models::WorkspaceTarget::Name("2".into()),
    &mut restarted,
    &config,
  )
  .unwrap();
  layout_memory::restore(&snapshot, &mut restarted, &config).unwrap();
  assert_eq!(a.workspace().unwrap().id(), two.id());
  assert_eq!(restarted.layout_memory.unresolved.len(), 2);
  assert_eq!(restarted.windows().len(), 2);
  layout::validate(&restarted.root_container.clone().into()).unwrap();
}

#[test]
fn title_fallback_cannot_steal_another_windows_exact_identity() {
  let (mut state, config, _, _, a, b) = fixture();
  let saved = LayoutSnapshot::capture(&state);
  detach_container(a.into()).unwrap();
  b.update_native_properties(|properties| properties.title = "A".into());
  layout_memory::restore(&saved, &mut state, &config).unwrap();
  assert_eq!(state.windows().len(), 1);
  assert_eq!(state.windows()[0].id(), b.id());
  assert_eq!(state.layout_memory.unresolved.len(), 1);
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn snapshot_file_keeps_previous_good_backup_and_rejects_invalid_write() {
  let (state, _, _, _, a, _) = fixture();
  let directory = std::env::temp_dir()
    .join(format!("glazewm-layout-test-{}", uuid::Uuid::new_v4()));
  std::fs::create_dir(&directory).unwrap();
  let path = directory.join("test.layout.json");
  let first = LayoutSnapshot::capture(&state);
  layout_memory::write_snapshot(&path, &first).unwrap();
  crate::commands::container::resize_tiling_container(&a.into(), 0.7);
  let mut second = LayoutSnapshot::capture(&state);
  layout_memory::write_snapshot(&path, &second).unwrap();
  let backup: LayoutSnapshot = serde_json::from_slice(
    &std::fs::read(path.with_extension("json.bak")).unwrap(),
  )
  .unwrap();
  assert_eq!(backup, first);
  let good_bytes = std::fs::read(&path).unwrap();
  second.version = 999;
  assert!(layout_memory::write_snapshot(&path, &second).is_err());
  assert_eq!(std::fs::read(&path).unwrap(), good_bytes);
  std::fs::remove_file(&path).unwrap();
  std::fs::remove_file(path.with_extension("json.bak")).unwrap();
  std::fs::remove_dir(directory).unwrap();
}

#[test]
fn locked_geometry_tracks_monitor_origin_without_rearranging_slots() {
  let (state, _, one, _, _, b) = fixture();
  one.set_layout_locked(true).unwrap();
  let before = b.to_rect().unwrap();
  let monitor = state.monitors().remove(0);
  let mut properties = monitor.native_properties();
  properties.working_area = Rect::from_xy(1600, 0, 1200, 800);
  monitor.set_native_properties(properties);
  let after = b.to_rect().unwrap();
  assert_eq!(after.x(), before.x() + 1600);
  assert_eq!(after.width(), before.width());
  assert_eq!(after.height(), before.height());
}

#[test]
fn snapshot_restores_cross_workspace_move_and_keeps_new_window() {
  let (mut state, config, _, two, a, _) = fixture();
  let saved = LayoutSnapshot::capture(&state);
  crate::commands::window::move_window_to_workspace(
    a.clone().into(),
    crate::models::WorkspaceTarget::Name("2".into()),
    &mut state,
    &config,
  )
  .unwrap();
  let extra = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(103))
    .title("C".into())
    .call();
  attach_container(&extra.clone().into(), &two.into(), None).unwrap();
  layout_memory::restore(&saved, &mut state, &config).unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
  assert_eq!(a.workspace().unwrap().config().name, "1");
  assert_eq!(extra.workspace().unwrap().config().name, "2");
  assert_eq!(state.windows().len(), 3);
}

#[test]
fn lock_preserves_geometry_and_persisted_empty_slot() {
  let (mut state, config, one, _, a, b) = fixture();
  one.set_layout_locked(true).unwrap();
  let before = b.to_rect().unwrap();
  detach_container(a.into()).unwrap();
  assert_eq!(b.to_rect().unwrap(), before);
  let saved = LayoutSnapshot::capture(&state);
  layout_memory::restore(&saved, &mut state, &config).unwrap();
  assert_eq!(b.to_rect().unwrap(), before);
  layout::validate(&state.root_container.clone().into()).unwrap();
  one.set_layout_locked(false).unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn randomized_swaps_and_rollbacks_preserve_tree() {
  let (state, _, one, _, a, b) = fixture();
  let root: Container = state.root_container.clone().into();
  let mut seed = 741u64;
  for _ in 0..1000 {
    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let saved = TreeCheckpoint::capture(&root).unwrap();
    crate::commands::container::swap(&a.clone().into(), &b.clone().into())
      .unwrap();
    if seed & 1 == 0 {
      a.set_tiling_size(f32::NAN);
      saved.restore();
    }
    layout::validate(&root).unwrap();
    assert_eq!(
      one
        .descendants()
        .filter(Container::is_tiling_window)
        .count(),
      2
    );
  }
}

#[test]
fn multiple_temporary_windows_restore_original_ratios() {
  let (mut state, config, _, _, a, b) = fixture();
  crate::commands::container::resize_tiling_container(
    &a.clone().into(),
    0.7,
  );
  let original = (a.to_rect().unwrap(), b.to_rect().unwrap());
  let a = update_window_state(
    a.into(),
    WindowState::Floating(FloatingStateConfig::default()),
    &mut state,
    &config,
  )
  .unwrap();
  let b = update_window_state(
    b.into(),
    WindowState::Floating(FloatingStateConfig::default()),
    &mut state,
    &config,
  )
  .unwrap();
  let b = update_window_state(b, WindowState::Tiling, &mut state, &config)
    .unwrap();
  assert_eq!(
    state.window_from_native(&a.native()).unwrap().state(),
    WindowState::Floating(FloatingStateConfig::default())
  );
  let a = update_window_state(a, WindowState::Tiling, &mut state, &config)
    .unwrap();
  assert_eq!(original, (a.to_rect().unwrap(), b.to_rect().unwrap()));
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn pending_app_returns_without_rearranging_manually_edited_layout() {
  let (mut state, config, one, _, a, b) = fixture();
  let snapshot = LayoutSnapshot::capture(&state);
  detach_container(a.into()).unwrap();
  layout_memory::restore(&snapshot, &mut state, &config).unwrap();
  let c = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(104))
    .title("C".into())
    .call();
  attach_bsp_container(
    &c.clone().into(),
    &b.clone().into(),
    &config.value.gaps,
  )
  .unwrap();
  let before = LayoutSnapshot::capture(&state);
  let returning = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(105))
    .title("A".into())
    .call();
  attach_bsp_container(
    &returning.clone().into(),
    &c.clone().into(),
    &config.value.gaps,
  )
  .unwrap();
  layout_memory::restore_later_window(
    &returning.into(),
    &before,
    &mut state,
    &config,
  )
  .unwrap();
  layout::validate(&state.root_container.clone().into()).unwrap();
  assert_eq!(
    one
      .descendants()
      .filter(Container::is_tiling_window)
      .count(),
    3
  );
}

#[test]
fn corrupt_or_future_snapshot_is_rejected_before_mutation() {
  let (state, _, _, _, _, _) = fixture();
  let mut snapshot = LayoutSnapshot::capture(&state);
  snapshot.version = 999;
  assert!(snapshot.validate().is_err());
  snapshot.version = 1;
  snapshot.workspaces[0].children[0].size = -0.5;
  assert!(snapshot.validate().is_err());
}

#[test]
fn serialization_roundtrip_and_bounded_history() {
  let (state, _, _, _, a, b) = fixture();
  let snapshot = LayoutSnapshot::capture(&state);
  let encoded = serde_json::to_vec(&snapshot).unwrap();
  let decoded: LayoutSnapshot = serde_json::from_slice(&encoded).unwrap();
  assert_eq!(snapshot, decoded);
  let mut memory = layout_memory::LayoutMemory::default();
  for _ in 0..230 {
    let before = LayoutSnapshot::capture(&state);
    crate::commands::container::swap(&a.clone().into(), &b.clone().into())
      .unwrap();
    memory.record(before, &LayoutSnapshot::capture(&state), "swap".into());
  }
  assert_eq!(memory.undo.len(), 50);
  assert_eq!(memory.history.len(), 200);
}

#[test]
fn one_shot_direction_is_consumed_only_by_insertion() {
  use crate::traits::TilingDirectionGetters;
  let (state, config, one, _, a, _) = fixture();
  one.set_next_split_direction(
    a.id(),
    Some(wm_common::TilingDirection::Vertical),
  );
  let c = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(103))
    .call();
  attach_bsp_container(&c.into(), &a.clone().into(), &config.value.gaps)
    .unwrap();
  assert_eq!(
    a.direction_container().unwrap().tiling_direction(),
    wm_common::TilingDirection::Vertical
  );
  assert!(one.next_split_direction(a.id()).is_none());
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn moving_all_nested_bsp_windows_leaves_no_stale_slots() {
  let (mut state, mut config, one, two, a, b) = fixture();
  config.value.general.remember_window_layout = false;
  let c = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(103))
    .call();
  let d = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(104))
    .call();
  attach_bsp_container(
    &c.clone().into(),
    &b.clone().into(),
    &config.value.gaps,
  )
  .unwrap();
  attach_container(&d.into(), &two.clone().into(), None).unwrap();
  for window in [a.clone(), b, c] {
    crate::commands::window::move_window_to_workspace(
      window.into(),
      crate::models::WorkspaceTarget::Name("2".into()),
      &mut state,
      &config,
    )
    .unwrap();
    layout::validate(&state.root_container.clone().into()).unwrap();
  }
  assert_eq!(
    one.child_count(),
    0,
    "An empty workspace must not retain a split occupying a tile"
  );
  crate::commands::window::move_window_to_workspace(
    a.clone().into(),
    crate::models::WorkspaceTarget::Name("1".into()),
    &mut state,
    &config,
  )
  .unwrap();
  assert_eq!(a.to_rect().unwrap(), one.to_rect().unwrap());
}

#[test]
fn repeated_workspace_assignment_reapplies_the_current_layout() {
  let (mut state, mut config, _, _, a, b) = fixture();
  config.value.general.toggle_workspace_on_refocus = false;
  assert!(state.windows_to_redraw().is_empty());
  state.layout_memory.sync_tasks.execute(
    a.id(),
    crate::sync_tasks::Operation::Geometry,
    "stale".into(),
    std::time::Instant::now(),
    || anyhow::bail!("Application was not ready"),
  );
  crate::commands::window::move_window_to_workspace(
    a.clone().into(),
    crate::models::WorkspaceTarget::Name("1".into()),
    &mut state,
    &config,
  )
  .unwrap();
  let redraw = state.windows_to_redraw();
  assert!(redraw.iter().any(|w| w.id() == a.id()));
  assert!(redraw.iter().any(|w| w.id() == b.id()));
  assert!(!state
    .layout_memory
    .sync_tasks
    .failures
    .contains_key(&(a.id(), crate::sync_tasks::Operation::Geometry)));
}

#[test]
fn bsp_workspace_move_uses_destination_slots_instead_of_old_window_size() {
  let (mut state, mut config, one, two, a, b) = fixture();
  config.value.general.remember_window_layout = false;
  let c = TilingWindow::mock()
    .native(NativeWindow::mock_with_id(103))
    .call();
  attach_container(&c.clone().into(), &two.clone().into(), None).unwrap();
  crate::commands::container::resize_tiling_container(
    &a.clone().into(),
    0.8,
  );
  a.update_native_properties(|p| {
    p.frame = Rect::from_xy(10, 20, 200, 300)
  });
  crate::commands::window::move_window_to_workspace(
    a.clone().into(),
    crate::models::WorkspaceTarget::Name("2".into()),
    &mut state,
    &config,
  )
  .unwrap();
  assert_eq!(b.to_rect().unwrap(), one.to_rect().unwrap());
  let destination = two.to_rect().unwrap();
  assert_eq!(a.to_rect().unwrap().height(), destination.height());
  assert!(
    (a.to_rect().unwrap().width() - c.to_rect().unwrap().width()).abs()
      <= 1
  );
  assert_eq!(a.to_rect().unwrap().right, destination.right);
  assert_eq!(c.to_rect().unwrap().left, destination.left);
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn randomized_moves_resizes_and_restore_sequences() {
  let (mut state, config, _, _, _, _) = fixture();
  let mut seed = 93u64;
  for step in 0..400 {
    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let windows = state.windows();
    let window = windows[(seed as usize) % windows.len()].clone();
    match (seed >> 8) % 4 {
      0 => {
        if let Ok(tiling) = window.as_tiling_container() {
          crate::commands::container::resize_tiling_container(
            &tiling,
            0.1 + ((seed >> 16) % 80) as f32 / 100.0,
          );
        }
      }
      1 => {
        let target = if window.workspace().unwrap().config().name == "1" {
          "2"
        } else {
          "1"
        };
        crate::commands::window::move_window_to_workspace(
          window,
          crate::models::WorkspaceTarget::Name(target.into()),
          &mut state,
          &config,
        )
        .unwrap();
      }
      2 => {
        let target = if window.state() == WindowState::Tiling {
          WindowState::Floating(FloatingStateConfig::default())
        } else {
          WindowState::Tiling
        };
        update_window_state(window, target, &mut state, &config).unwrap();
      }
      _ => {
        let snapshot = LayoutSnapshot::capture(&state);
        layout_memory::restore(&snapshot, &mut state, &config).unwrap();
      }
    }
    layout::validate(&state.root_container.clone().into()).unwrap_or_else(
      |e| {
        panic!(
          "step {step}, operation {}: {e}; tree {:?}",
          (seed >> 8) % 4,
          LayoutSnapshot::capture(&state)
        )
      },
    );
    assert_eq!(state.windows().len(), 2);
  }
}
