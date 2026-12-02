//! Isolated observer and release benchmarks. No real desktop APIs.
use std::time::{Duration, Instant};

use wm_platform::{
  NativeWindow, PlatformEvent, Rect, WindowEvent, WindowEventNotification,
};

use crate::{
  event_preparation::{self, Observer},
  layout_memory::LayoutSnapshot,
  traits::{CommonGetters, WindowGetters},
};

thread_local! {
  pub static CAPTURES: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

pub struct FakeObserver {
  pub frame: Rect,
  pub maximized: bool,
  pub visible: Result<bool, String>,
  pub foreground: NativeWindow,
  pub reads: usize,
  pub title: String,
  pub minimized: Result<bool, String>,
  pub lifetime: crate::events::window_lifecycle::Lifetime,
  pub displays: Result<crate::events::DisplaySnapshot, String>,
}
impl Observer for FakeObserver {
  fn frame(&mut self, _: &NativeWindow) -> Result<Rect, String> {
    self.reads += 1;
    Ok(self.frame.clone())
  }
  fn maximized(&mut self, _: &NativeWindow) -> Result<bool, String> {
    self.reads += 1;
    Ok(self.maximized)
  }
  fn visible(&mut self, _: &NativeWindow) -> Result<bool, String> {
    self.reads += 1;
    self.visible.clone()
  }
  fn foreground(&mut self) -> Result<NativeWindow, String> {
    self.reads += 1;
    Ok(self.foreground.clone())
  }
  fn title(&mut self, _: &NativeWindow) -> Result<String, String> {
    self.reads += 1;
    Ok(self.title.clone())
  }
  fn minimized(&mut self, _: &NativeWindow) -> Result<bool, String> {
    self.minimized.clone()
  }
  fn lifetime(
    &mut self,
    _: &NativeWindow,
  ) -> crate::events::window_lifecycle::Lifetime {
    self.lifetime.clone()
  }
  fn displays(
    &mut self,
  ) -> anyhow::Result<crate::events::DisplaySnapshot> {
    self.displays.clone().map_err(anyhow::Error::msg)
  }
}

/// Builds a many-window fixture using inert identities and cached
/// properties.
fn fixture(
  count: usize,
  history: usize,
) -> (
  crate::wm::WindowManager,
  crate::user_config::UserConfig,
  NativeWindow,
  FakeObserver,
) {
  let (mut state, config, workspace, _, a, _) =
    crate::layout_integration_tests::fixture();
  let mut bsp_targets = std::collections::VecDeque::from(state.windows());
  for index in 2..count {
    let window = crate::models::TilingWindow::mock()
      .native(NativeWindow::mock_with_id(101 + index as isize))
      .call();
    if count > 100 {
      // A flat split cannot hold >100 children at the 1% minimum size.
      // Use a balanced BSP tree for the stress fixture.
      let sibling = bsp_targets.pop_front().unwrap();
      crate::commands::window::attach_bsp_container(
        &window.clone().into(),
        &sibling.clone().try_into().unwrap(),
        &config.value.gaps,
      )
      .unwrap();
      bsp_targets.push_back(sibling);
      bsp_targets.push_back(window.into());
    } else {
      crate::commands::container::attach_container(
        &window.into(),
        &workspace.clone().into(),
        None,
      )
      .unwrap();
    }
  }
  let snapshot = LayoutSnapshot::capture(&state);
  for _ in 0..history {
    state.layout_memory.undo.push_back(snapshot.clone().into());
  }
  let native = a.native().clone();
  let observer = FakeObserver {
    frame: a.native_properties().frame,
    maximized: a.native_properties().is_maximized,
    visible: Ok(true),
    foreground: native.clone(),
    reads: 0,
    title: "A".into(),
    minimized: Ok(false),
    lifetime: crate::events::window_lifecycle::Lifetime::Live {
      process: None,
      class: None,
    },
    displays: Ok(Vec::new()),
  };
  (
    crate::layout_integration_tests::manager(state),
    config,
    native,
    observer,
  )
}

fn moved(native: &NativeWindow) -> PlatformEvent {
  PlatformEvent::Window(WindowEvent::MovedOrResized {
    window: native.clone(),
    is_interactive_start: false,
    is_interactive_end: false,
    notification: WindowEventNotification(None),
  })
}

#[test]
fn unmanaged_movement_storm_preserves_model_without_native_reads() {
  let (mut wm, mut config, _, mut observer) = fixture(10, 0);
  let before = LayoutSnapshot::capture(&wm.state);
  let native = NativeWindow::mock_with_id(999_999);
  let now = Instant::now();
  CAPTURES.set((0, 0));
  for _ in 0..100_000 {
    wm.process_observed_event(
      moved(&native),
      &mut config,
      &mut observer,
      now,
    )
    .unwrap();
  }
  assert_eq!(observer.reads, 0);
  assert_eq!(CAPTURES.get(), (0, 0));
  assert_eq!(LayoutSnapshot::capture(&wm.state), before);
  assert!(wm.state.layout_memory.dirty_since.is_none());
  assert!(wm.event_rx.try_recv().is_err());
}

#[test]
fn duplicate_stream_has_zero_checkpoints_and_preserves_layout_history_and_save(
) {
  let (mut wm, mut config, native, mut observer) = fixture(100, 50);
  let before = LayoutSnapshot::capture(&wm.state);
  CAPTURES.set((0, 0));
  for _ in 0..1000 {
    wm.process_observed_event(
      moved(&native),
      &mut config,
      &mut observer,
      Instant::now(),
    )
    .unwrap();
  }
  assert_eq!(CAPTURES.get(), (0, 0));
  assert_eq!(observer.reads, 2000);
  assert_eq!(LayoutSnapshot::capture(&wm.state), before);
  assert_eq!(wm.state.layout_memory.undo.len(), 50);
  assert!(wm.state.layout_memory.dirty_since.is_none());
  assert!(wm.event_rx.try_recv().is_err());
}

#[cfg(target_os = "windows")]
#[test]
fn visibility_ack_uses_current_generation_and_does_not_repeat_setter() {
  use crate::sync_tasks::Operation;
  let (mut wm, mut config, native, mut observer) = fixture(10, 0);
  let window = wm.state.window_from_native(&native).unwrap();
  let visible = window.workspace().unwrap().is_displayed();
  window.set_display_state(if visible {
    wm_common::DisplayState::Showing
  } else {
    wm_common::DisplayState::Hiding
  });
  let now = Instant::now();
  let desired =
    format!("{visible}:{:?}", config.value.general.hide_method);
  config.value.general.hide_method = wm_common::HideMethod::Cloak;
  let desired = if desired.ends_with("Cloak") {
    desired
  } else {
    format!("{visible}:Cloak")
  };
  let mut setters = 0;
  wm.state.layout_memory.sync_tasks.drive(
    window.id(),
    Operation::Visibility,
    desired,
    now,
    Duration::from_millis(250),
    || Ok(false),
    || {
      setters += 1;
      Ok(())
    },
  );
  observer.visible = Err("temporarily unavailable".into());
  let event = PlatformEvent::Window(WindowEvent::Shown {
    window: native,
    is_cloak_event: true,
    notification: WindowEventNotification(None),
  });
  CAPTURES.set((0, 0));
  for _ in 0..1000 {
    wm.process_observed_event(
      event.clone(),
      &mut config,
      &mut observer,
      now + Duration::from_millis(16),
    )
    .unwrap();
  }
  assert_eq!(observer.reads, 1);
  assert_eq!(setters, 1);
  observer.visible = Ok(visible);
  wm.process_observed_event(
    event,
    &mut config,
    &mut observer,
    now + Duration::from_millis(32),
  )
  .unwrap();
  assert_eq!(CAPTURES.get(), (0, 0));
  assert!(!wm
    .state
    .layout_memory
    .sync_tasks
    .failures
    .contains_key(&(window.id(), Operation::Visibility)));
  assert_eq!(wm.state.layout_memory.undo.len(), 0);
  assert!(wm.state.layout_memory.dirty_since.is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn corner_placement_does_not_wait_for_visibility_acknowledgement() {
  use wm_common::{DisplayState, HideMethod};

  let (mut wm, mut config, native, mut observer) = fixture(10, 0);
  config.value.general.hide_method = HideMethod::Cloak;
  let window = wm.state.window_from_native(&native).unwrap();
  let visible = window.workspace().unwrap().is_displayed();
  window.set_display_state(if visible {
    DisplayState::Showing
  } else {
    DisplayState::Hiding
  });
  assert_eq!(config.hide_method_for(&window), HideMethod::PlaceInCorner);
  let now = Instant::now();
  wm.state.layout_memory.sync_tasks.drive(
    window.id(),
    crate::sync_tasks::Operation::Visibility,
    format!("{visible}:PlaceInCorner"),
    now,
    Duration::from_millis(250),
    || Ok(false),
    || Ok(()),
  );

  let event = PlatformEvent::Window(WindowEvent::Shown {
    window: native,
    is_cloak_event: false,
    notification: WindowEventNotification(None),
  });
  let (decision, reads) = event_preparation::prepare(
    &event,
    &wm.state,
    &config,
    &mut observer,
    now + Duration::from_millis(16),
  );
  assert!(matches!(decision, event_preparation::Decision::Transaction));
  assert!(reads.visible.is_some());
  assert_eq!(observer.reads, 1);
}

#[test]
fn config_and_history_backup_is_independent_after_mutation() {
  let (mut wm, mut config, _, _) = fixture(10, 50);
  let saved_config = config.clone();
  let saved_memory = wm.state.layout_memory.clone();
  config.value.general.focus_follows_cursor =
    !config.value.general.focus_follows_cursor;
  wm.state
    .layout_memory
    .undo
    .back_mut()
    .unwrap()
    .workspaces
    .clear();
  assert_ne!(
    config.value.general.focus_follows_cursor,
    saved_config.value.general.focus_follows_cursor
  );
  assert!(!saved_memory.undo.back().unwrap().workspaces.is_empty());
}

#[test]
fn title_metadata_saves_without_undo_but_title_rules_remain_transactional()
{
  let (mut wm, mut config, native, mut observer) = fixture(10, 0);
  observer.title = "Renamed".into();
  let event = PlatformEvent::Window(WindowEvent::TitleChanged {
    window: native.clone(),
    notification: WindowEventNotification(None),
  });
  wm.process_observed_event(
    event.clone(),
    &mut config,
    &mut observer,
    Instant::now(),
  )
  .unwrap();
  assert_eq!(observer.reads, 1);
  assert!(wm.state.layout_memory.dirty_since.is_some());
  assert!(wm.state.layout_memory.undo.is_empty());
  let yaml = "general:\n  remember_window_layout: true\nworkspaces:\n  - name: '1'\n  - name: '2'\nwindow_rules:\n  - commands: ['move --workspace 2']\n    on: ['title_change']\n    match:\n      - window_title: {equals: Renamed}\n";
  config = crate::user_config::UserConfig::for_tests(
    serde_yaml::from_str(yaml).unwrap(),
  );
  CAPTURES.set((0, 0));
  wm.process_observed_event(
    event,
    &mut config,
    &mut observer,
    Instant::now(),
  )
  .unwrap();
  assert!(CAPTURES.get().0 > 0);
  assert_eq!(
    wm.state
      .window_from_native(&native)
      .unwrap()
      .workspace()
      .unwrap()
      .config()
      .name,
    "2"
  );
  assert_eq!(wm.state.layout_memory.undo.len(), 1);
}

#[test]
fn failing_command_batch_restores_shared_config_history_and_tree_after_reload(
) {
  use wm_common::InvokeCommand;
  let (mut wm, mut config, native, _) = fixture(10, 50);
  let id = wm.state.window_from_native(&native).unwrap().id();
  let path = std::env::temp_dir()
    .join(format!("glazewm-cow-{}.yaml", uuid::Uuid::new_v4()));
  let mut changed = config.value.clone();
  changed.general.focus_follows_cursor =
    !changed.general.focus_follows_cursor;
  std::fs::write(&path, serde_yaml::to_string(&changed).unwrap()).unwrap();
  config.path = path.clone();
  let before = LayoutSnapshot::capture(&wm.state);
  let previous = config.clone();
  assert!(wm
    .process_commands(
      &vec![
        InvokeCommand::WmReloadConfig,
        InvokeCommand::Swap {
          direction: None,
          container_id: Some(uuid::Uuid::new_v4())
        }
      ],
      Some(id),
      &mut config
    )
    .is_err());
  assert_eq!(
    config.value.general.focus_follows_cursor,
    previous.value.general.focus_follows_cursor
  );
  assert_eq!(config.value_str, previous.value_str);
  assert_eq!(LayoutSnapshot::capture(&wm.state), before);
  assert_eq!(wm.state.layout_memory.undo.len(), 50);
  assert!(wm.event_rx.try_recv().is_err());
  std::fs::remove_file(path).unwrap();
}

#[test]
fn paused_liveness_and_stale_focus_skip_transactions() {
  let (mut wm, mut config, native, mut observer) = fixture(10, 0);
  wm.state.is_paused = true;
  CAPTURES.set((0, 0));
  wm.process_observed_event(
    PlatformEvent::Window(WindowEvent::Destroyed {
      window_id: native.id(),
      notification: WindowEventNotification(None),
    }),
    &mut config,
    &mut observer,
    Instant::now(),
  )
  .unwrap();
  assert_eq!(
    wm.state
      .layout_memory
      .paused_liveness
      .get(&(native.id().0 as i64)),
    Some(&false)
  );
  wm.state.is_paused = false;
  observer.foreground = NativeWindow::mock_with_id(9999);
  wm.process_observed_event(
    PlatformEvent::Window(WindowEvent::Focused {
      window: native,
      notification: WindowEventNotification(None),
    }),
    &mut config,
    &mut observer,
    Instant::now(),
  )
  .unwrap();
  assert_eq!(CAPTURES.get(), (0, 0));
}

#[test]
fn prepared_and_full_paths_agree_on_layout_focus_history_save_and_events()
{
  let (mut wm, _, native, mut observer) = fixture(10, 0);
  let mut config = crate::user_config::UserConfig::for_tests(serde_yaml::from_str(
    "workspaces:\n  - name: '1'\n  - name: '2'\nwindow_rules:\n  - commands: ['move --workspace 2']\n    on: ['title_change']\n    match:\n      - window_title: {equals: Renamed}\n"
  ).unwrap());
  for event in [
    moved(&native),
    PlatformEvent::Window(WindowEvent::TitleChanged {
      window: native.clone(),
      notification: WindowEventNotification(None),
    }),
  ] {
    observer.title = "Renamed".into();
    let tree = crate::layout::TreeCheckpoint::capture(
      &wm.state.root_container.clone().into(),
    )
    .unwrap();
    let memory = wm.state.layout_memory.clone();
    let pending = wm.state.pending_sync.clone();
    let config_before = config.clone();
    let recent = wm.state.recent_workspace_name.clone();
    let focus_synced = wm.state.is_focus_synced;
    wm.process_reference_event(event.clone(), &mut config, &mut observer)
      .unwrap();
    let expected = LayoutSnapshot::capture(&wm.state);
    let expected_focus = wm.state.focused_container().map(|c| c.id());
    let expected_undo = wm.state.layout_memory.undo.len();
    let expected_dirty = wm.state.layout_memory.dirty_since.is_some();
    let mut emitted = Vec::new();
    while let Ok(event) = wm.event_rx.try_recv() {
      emitted.push(serde_json::to_value(event).unwrap());
    }
    tree.restore();
    wm.state.layout_memory = memory;
    wm.state.pending_sync = pending;
    wm.state.recent_workspace_name = recent;
    wm.state.is_focus_synced = focus_synced;
    config = config_before;
    wm.process_observed_event(
      event,
      &mut config,
      &mut observer,
      Instant::now(),
    )
    .unwrap();
    assert_eq!(LayoutSnapshot::capture(&wm.state), expected);
    assert_eq!(
      wm.state.focused_container().map(|c| c.id()),
      expected_focus
    );
    assert_eq!(wm.state.layout_memory.undo.len(), expected_undo);
    assert_eq!(
      wm.state.layout_memory.dirty_since.is_some(),
      expected_dirty
    );
    let mut actual = Vec::new();
    while let Ok(event) = wm.event_rx.try_recv() {
      actual.push(serde_json::to_value(event).unwrap());
    }
    assert_eq!(actual, emitted);
  }
}

/// Emulates the original deep backups while keeping the current safe
/// handler.
#[cfg(target_os = "windows")]
fn baseline(
  wm: &mut crate::wm::WindowManager,
  config: &mut crate::user_config::UserConfig,
  event: &PlatformEvent,
  observer: &mut FakeObserver,
) {
  let histories = wm
    .state
    .layout_memory
    .undo
    .iter()
    .map(|s| (**s).clone())
    .collect::<Vec<_>>();
  let config_copy = (**config).clone();
  wm.transaction(config, "benchmark".into(), |wm, config| {
    let (decision, _) = event_preparation::prepare(
      event,
      &wm.state,
      config,
      observer,
      Instant::now(),
    );
    assert!(!matches!(
      decision,
      event_preparation::Decision::Transaction
    ));
    event_preparation::apply(decision, &mut wm.state);
    Ok(())
  })
  .unwrap();
  std::hint::black_box((histories, config_copy));
}

fn p95(mut samples: Vec<u128>) -> u128 {
  samples.sort_unstable();
  samples[samples.len() * 95 / 100]
}
fn median(mut samples: Vec<u128>) -> u128 {
  samples.sort_unstable();
  samples[samples.len() / 2]
}

/// Recreates a waiting visibility operation outside the timed section.
#[cfg(target_os = "windows")]
fn ack_event(
  wm: &mut crate::wm::WindowManager,
  config: &crate::user_config::UserConfig,
  native: &NativeWindow,
  observer: &mut FakeObserver,
) -> PlatformEvent {
  let window = wm.state.window_from_native(native).unwrap();
  let visible = window.workspace().unwrap().is_displayed();
  window.set_display_state(if visible {
    wm_common::DisplayState::Showing
  } else {
    wm_common::DisplayState::Hiding
  });
  observer.visible = Ok(visible);
  wm.state.layout_memory.sync_tasks.drive(
    window.id(),
    crate::sync_tasks::Operation::Visibility,
    format!("{visible}:{:?}", config.value.general.hide_method),
    Instant::now() - Duration::from_millis(20),
    Duration::from_millis(250),
    || Ok(false),
    || Ok(()),
  );
  PlatformEvent::Window(WindowEvent::Shown {
    window: native.clone(),
    is_cloak_event: true,
    notification: WindowEventNotification(None),
  })
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "release-only isolated performance measurement"]
fn event_release_benchmark() {
  assert!(!cfg!(debug_assertions), "run with --release");
  for count in [10, 50, 100] {
    for history in [0, 50] {
      let (mut wm, mut config, native, mut observer) =
        fixture(count, history);
      config.value.general.hide_method = wm_common::HideMethod::Cloak;
      let event = moved(&native);
      let mut old = Vec::new();
      let mut new = Vec::new();
      for _ in 0..5 {
        let mut slow = Vec::new();
        let mut fast = Vec::new();
        for index in 0..100 {
          let slow_event = if index % 2 == 0 {
            event.clone()
          } else {
            ack_event(&mut wm, &config, &native, &mut observer)
          };
          let start = Instant::now();
          baseline(&mut wm, &mut config, &slow_event, &mut observer);
          slow.push(start.elapsed().as_nanos());
          let fast_event = if index % 2 == 0 {
            event.clone()
          } else {
            ack_event(&mut wm, &config, &native, &mut observer)
          };
          let start = Instant::now();
          wm.process_observed_event(
            fast_event,
            &mut config,
            &mut observer,
            Instant::now(),
          )
          .unwrap();
          fast.push(start.elapsed().as_nanos());
        }
        old.push(p95(slow));
        new.push(p95(fast));
      }
      let old = median(old);
      let new = median(new);
      let root = wm.state.root_container.clone().into();
      let start = Instant::now();
      for _ in 0..100 {
        std::hint::black_box(
          crate::layout::TreeCheckpoint::capture(&root).unwrap(),
        );
      }
      let checkpoint = start.elapsed().as_nanos() / 100;
      let start = Instant::now();
      for _ in 0..100 {
        std::hint::black_box(LayoutSnapshot::capture(&wm.state));
      }
      let snapshot = start.elapsed().as_nanos() / 100;
      let start = Instant::now();
      for _ in 0..100 {
        crate::layout::validate(&root).unwrap();
      }
      let validation = start.elapsed().as_nanos() / 100;
      let start = Instant::now();
      for _ in 0..100 {
        std::hint::black_box(event_preparation::prepare(
          &event,
          &wm.state,
          &config,
          &mut observer,
          Instant::now(),
        ));
      }
      let classification = start.elapsed().as_nanos() / 100;
      let start = Instant::now();
      for _ in 0..100 {
        crate::commands::general::platform_sync(&mut wm.state, &config)
          .unwrap();
      }
      let sync = start.elapsed().as_nanos() / 100;
      println!("BENCH windows={count} history={history} baseline_p95_ns={old} optimized_p95_ns={new} classification_ns={classification} checkpoint_ns={checkpoint} snapshot_ns={snapshot} validation_ns={validation} adapter_sync_ns={sync}");
      if count == 100 && history == 50 {
        assert!(new * 2 <= old);
      }

      // Structural command control: same real transaction and swap, with
      // reconstructed deep backups in the baseline. No native windows.
      let windows = wm.state.windows();
      let subject = windows[0].id();
      let commands = vec![wm_common::InvokeCommand::Swap {
        direction: None,
        container_id: Some(windows[1].id()),
      }];
      let mut structural_old = Vec::new();
      let mut structural_new = Vec::new();
      for _ in 0..5 {
        let mut old_times = Vec::new();
        let mut new_times = Vec::new();
        for _ in 0..30 {
          wm.state.layout_memory.undo.truncate(history);
          let start = Instant::now();
          let copies = wm
            .state
            .layout_memory
            .undo
            .iter()
            .map(|s| (**s).clone())
            .collect::<Vec<_>>();
          let config_copy = (*config).clone();
          wm.process_commands(&commands, Some(subject), &mut config)
            .unwrap();
          std::hint::black_box((copies, config_copy));
          old_times.push(start.elapsed().as_nanos());
          wm.state.layout_memory.undo.truncate(history);
          let start = Instant::now();
          wm.process_commands(&commands, Some(subject), &mut config)
            .unwrap();
          new_times.push(start.elapsed().as_nanos());
        }
        structural_old.push(p95(old_times));
        structural_new.push(p95(new_times));
      }
      let old = median(structural_old);
      let new = median(structural_new);
      println!("STRUCTURAL windows={count} history={history} baseline_p95_ns={old} optimized_p95_ns={new}");
      assert!(
        new * 100 <= old * 110,
        "structural regression >10%: {count}/{history}"
      );
    }
  }
}

/// Measures redraw selection and committed workspace changes, including
/// focus event serialization but excluding Win32, rendering and sockets.
#[test]
#[ignore = "release-only isolated performance measurement"]
fn workspace_release_benchmark() {
  assert!(!cfg!(debug_assertions), "run with --release");
  for count in [10, 50, 100, 250] {
    let (mut wm, mut config, _, _) = fixture(count, 50);
    wm.state.test_finish_initialization();
    let workspaces = wm.state.workspaces();
    for workspace in &workspaces {
      let mut value = workspace.config();
      value.keep_alive = true;
      workspace.set_config(value);
    }
    let windows = wm.state.windows();
    for (scenario, expected) in
      [("single", 1), ("workspace", count), ("overlap", count)]
    {
      wm.state.pending_sync.clear();
      if scenario == "single" {
        wm.state
          .pending_sync
          .queue_container_to_redraw(windows[0].clone());
      } else {
        wm.state
          .pending_sync
          .queue_container_to_redraw(workspaces[0].clone());
        if scenario == "overlap" {
          wm.state
            .pending_sync
            .queue_containers_to_redraw(windows.clone());
        }
      }
      assert_eq!(wm.state.windows_to_redraw().len(), expected);
      let mut series = Vec::new();
      for round in 0..6 {
        let mut samples = Vec::with_capacity(100);
        for _ in 0..100 {
          let start = Instant::now();
          for _ in 0..20 {
            std::hint::black_box(wm.state.windows_to_redraw());
          }
          samples.push(start.elapsed().as_nanos() / 20);
        }
        if round != 0 {
          series.push(p95(samples));
        }
      }
      println!(
        "REDRAW windows={count} scenario={scenario} p95_ns={}",
        median(series)
      );
    }
    wm.state.pending_sync.clear();
    let mut series = Vec::new();
    let mut event_bytes = 0;
    for round in 0..6 {
      let mut samples = Vec::with_capacity(100);
      for index in 0..100 {
        let target = workspaces[(index + 1) % 2].config().name;
        let start = Instant::now();
        wm.transaction(
          &mut config,
          "benchmark-workspace".into(),
          |wm, config| {
            crate::commands::workspace::focus_workspace(
              crate::models::WorkspaceTarget::Name(target),
              &mut wm.state,
              config,
            )
          },
        )
        .unwrap();
        let mut focus_events = 0;
        while let Ok(event) = wm.event_rx.try_recv() {
          if matches!(event, wm_common::WmEvent::FocusChanged { .. }) {
            focus_events += 1;
          }
          event_bytes +=
            std::hint::black_box(serde_json::to_vec(&event).unwrap())
              .len();
        }
        samples.push(start.elapsed().as_nanos());
        assert_eq!(focus_events, 1);
      }
      if round != 0 {
        series.push(p95(samples));
      }
    }
    println!("WORKSPACE windows={count} history=50 p95_ns={} events=600 serialized_bytes={event_bytes}", median(series));
  }
}
