use std::time::Instant;

use wm_common::{
  DisplayState, FloatingStateConfig, HideMethod, WindowState, WmEvent,
};
use wm_platform::{
  Display, NativeWindow, PlatformEvent, Rect, WindowEvent,
  WindowEventNotification,
};

use crate::{
  commands::{
    container::{attach_container, move_container_within_tree},
    window::update_window_state,
  },
  event_performance_tests::FakeObserver,
  events::window_lifecycle::Lifetime,
  layout,
  layout_integration_tests::{fixture, manager},
  models::NativeMonitorProperties,
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm::WindowManager,
};

fn observer(window: &NativeWindow) -> FakeObserver {
  FakeObserver {
    frame: Rect::from_xy(0, 0, 300, 200),
    maximized: false,
    minimized: Ok(false),
    visible: Ok(true),
    foreground: window.clone(),
    reads: 0,
    title: String::new(),
    lifetime: Lifetime::Live {
      process: None,
      class: None,
    },
    displays: Ok(Vec::new()),
  }
}

fn send(
  wm: &mut WindowManager,
  config: &mut UserConfig,
  receiver: &mut FakeObserver,
  event: PlatformEvent,
) {
  wm.process_observed_event(event, config, receiver, Instant::now())
    .unwrap();
  layout::validate(&wm.state.root_container.clone().into()).unwrap();
}

fn shown(window: &NativeWindow) -> PlatformEvent {
  PlatformEvent::Window(WindowEvent::Shown {
    window: window.clone(),
    is_cloak_event: false,
    notification: WindowEventNotification(None),
  })
}

fn hidden(window: &NativeWindow, is_cloak_event: bool) -> PlatformEvent {
  PlatformEvent::Window(WindowEvent::Hidden {
    window: window.clone(),
    is_cloak_event,
    notification: WindowEventNotification(None),
  })
}

#[test]
fn application_hide_and_show_restore_the_same_window_and_split() {
  let (state, mut config, _, _, a, _) = fixture();
  let mut wm = manager(state);
  let native = a.native().clone();
  let id = a.id();
  let mut source = observer(&native);
  config.value.general.hide_method = HideMethod::Cloak;
  a.set_display_state(DisplayState::Shown);
  let before = crate::layout_memory::LayoutSnapshot::capture(&wm.state);
  source.visible = Ok(false);
  send(&mut wm, &mut config, &mut source, hidden(&native, true));
  assert!(!wm.state.window_from_native(&native).unwrap().app_hidden());

  source.minimized = Ok(true);
  send(&mut wm, &mut config, &mut source, hidden(&native, false));
  assert!(!wm.state.window_from_native(&native).unwrap().app_hidden());

  source.minimized = Ok(false);
  source.visible = Err("observation unavailable".into());
  send(&mut wm, &mut config, &mut source, hidden(&native, false));
  assert!(!wm.state.window_from_native(&native).unwrap().app_hidden());

  source.visible = Ok(false);
  send(&mut wm, &mut config, &mut source, hidden(&native, false));
  let suspended = wm.state.window_from_native(&native).unwrap();
  assert_eq!(suspended.id(), id);
  assert!(suspended.app_hidden());
  assert_eq!(suspended.display_state(), DisplayState::Hidden);
  assert!(matches!(suspended.state(), WindowState::Floating(_)));
  send(&mut wm, &mut config, &mut source, hidden(&native, false));
  source.visible = Ok(true);
  send(&mut wm, &mut config, &mut source, shown(&native));
  let restored = wm.state.window_from_native(&native).unwrap();
  assert_eq!(restored.id(), id);
  assert!(!restored.app_hidden());
  assert_eq!(restored.state(), WindowState::Tiling);
  assert_eq!(
    crate::layout_memory::LayoutSnapshot::capture(&wm.state),
    before
  );
}

#[test]
fn recycled_handle_drops_the_old_window_and_ignores_its_delayed_destroy() {
  let (mut state, mut config, _, two, a, _) = fixture();
  state.test_finish_initialization();
  let mut wm = manager(state);
  let native = a.native().clone();
  a.update_native_properties(|p| {
    p.process_identity = Some("old process".into());
  });
  let mut source = observer(&native);
  source.lifetime = Lifetime::Live {
    process: Some("new process".into()),
    class: None,
  };
  let close = PlatformEvent::Window(WindowEvent::Destroyed {
    window_id: native.id(),
    notification: WindowEventNotification(None),
  });
  send(&mut wm, &mut config, &mut source, close.clone());
  assert!(wm.state.window_from_native(&native).is_none());
  assert!(std::iter::from_fn(|| wm.event_rx.try_recv().ok()).any(|event| matches!(
    event, WmEvent::WindowUnmanaged { unmanaged_id, .. } if unmanaged_id == a.id()
  )));

  let replacement = crate::models::TilingWindow::mock()
    .native(native.clone())
    .call();
  replacement.update_native_properties(|p| {
    p.process_identity = Some("new process".into());
  });
  let id = replacement.id();
  wm.reconcile_unmanaged_windows(
    vec![native.clone(), native.clone()],
    &mut config,
    |_, _, _| {
      attach_container(
        &replacement.clone().into(),
        &two.clone().into(),
        None,
      )
    },
  )
  .unwrap();
  assert_ne!(id, a.id());
  send(&mut wm, &mut config, &mut source, close.clone());
  assert_eq!(wm.state.window_from_native(&native).unwrap().id(), id);

  source.lifetime = Lifetime::Closed;
  send(&mut wm, &mut config, &mut source, close);
  assert!(wm.state.window_from_native(&native).is_none());
}

fn display(
  handle: isize,
  x: i32,
  dpi: u32,
) -> (Display, NativeMonitorProperties) {
  let rect = Rect::from_xy(x, 0, x + 1200, 800);
  let scale = if dpi == 144 { 1.5 } else { 1.0 };
  let mut properties = NativeMonitorProperties::mock()
    .device_name(format!("Display {x}"))
    .bounds(rect.clone())
    .working_area(rect)
    .dpi(dpi)
    .scale_factor(scale)
    .call();
  properties.handle = handle;
  properties.device_path = Some(format!("monitor-{x}"));
  (Display::mock(), properties)
}

#[test]
fn monitor_selection_releases_excluded_windows_and_recovers_from_no_match()
{
  let (mut state, mut config, _, _, window, _) = fixture();
  let (wide_display, wide) = display(1, 0, 96);
  let (other_display, mut other) = display(2, 1200, 144);
  other.hardware_id = Some("DELA28A".into());
  state.monitors()[0].set_native_properties(wide.clone());

  config.value.general.managed_monitors = vec![" dela28a ".into()];
  let mut wm = manager(state);
  let mut source = observer(&window.native());
  source.displays = Ok(vec![
    (wide_display.clone(), wide.clone()),
    (other_display.clone(), other.clone()),
  ]);
  send(
    &mut wm,
    &mut config,
    &mut source,
    PlatformEvent::DisplaySettingsChanged,
  );
  assert_eq!(wm.state.monitors().len(), 1);
  assert_eq!(wm.state.monitors()[0].native_properties().handle, 2);
  assert!(wm.state.windows().is_empty());

  source.displays = Ok(vec![(wide_display.clone(), wide.clone())]);
  send(
    &mut wm,
    &mut config,
    &mut source,
    PlatformEvent::DisplaySettingsChanged,
  );
  assert!(wm.state.monitors().is_empty());
  assert!(wm.state.focused_container().is_none());

  config.value.general.managed_monitors.clear();
  source.displays = Ok(vec![(wide_display, wide), (other_display, other)]);
  send(
    &mut wm,
    &mut config,
    &mut source,
    PlatformEvent::DisplaySettingsChanged,
  );
  assert_eq!(wm.state.monitors().len(), 2);
}

#[test]
fn monitor_unplug_on_games_moves_workspaces_and_defers_native_sync() {
  let (mut state, mut config, one, _, a, _) = fixture();
  let (main_display, main) = display(1, 0, 96);
  let (external_display, external) = display(2, 1200, 144);
  let external_key = external.stable_key();
  state.monitors()[0].set_native_properties(main.clone());
  let external_monitor = crate::commands::monitor::add_monitor(
    external_display,
    external.clone(),
    &mut state,
  )
  .unwrap();
  move_container_within_tree(
    &one.clone().into(),
    &external_monitor.clone().into(),
    0,
    &state,
  )
  .unwrap();
  config.value.general.game_desktop.enabled = true;
  state.game_desktop.home = Some(1);
  state.game_desktop.games = Some(2);
  state.game_desktop.observe_desktop(2);
  let mut wm = manager(state);
  let mut source = observer(&a.native());
  source.displays = Ok(vec![(main_display.clone(), main.clone())]);

  send(
    &mut wm,
    &mut config,
    &mut source,
    PlatformEvent::DisplaySettingsChanged,
  );
  assert_eq!(wm.state.monitors().len(), 1);
  assert_eq!(one.monitor().unwrap().native_properties().handle, 1);
  assert_eq!(
    wm.state.layout_memory.monitor_homes.get("1"),
    Some(&external_key)
  );
  assert_eq!(
    wm.state.window_from_native(&a.native()).unwrap().id(),
    a.id()
  );
  assert!(a.has_pending_dpi_adjustment());
  assert!(wm.state.has_pending_platform_sync());
  assert_eq!(wm.state.test_platform_sync.attempts, 0);

  wm.state.game_desktop.observe_desktop(1);
  crate::game_desktop::reconcile_work(
    &mut wm.state,
    &mut config,
    |_| anyhow::bail!("window enumeration interrupted"),
    |_| None,
  )
  .unwrap_err();
  assert_eq!(wm.state.test_platform_sync.attempts, 0);
  crate::game_desktop::reconcile_work(
    &mut wm.state,
    &mut config,
    |_| Ok(Vec::new()),
    |_| Some(1),
  )
  .unwrap();
  assert_eq!(wm.state.test_platform_sync.attempts, 1);
  assert!(!wm.state.has_pending_platform_sync());

  // The returning monitor gets a new handle from Windows.
  source.displays = Ok(vec![(main_display, main), display(3, 1200, 144)]);
  send(
    &mut wm,
    &mut config,
    &mut source,
    PlatformEvent::DisplaySettingsChanged,
  );
  assert_eq!(one.monitor().unwrap().native_properties().handle, 3);
  assert!(!wm.state.layout_memory.monitor_homes.contains_key("1"));
}

#[test]
fn returning_to_work_drops_only_windows_confirmed_on_another_desktop() {
  let (mut state, mut config, _, _, a, b) = fixture();
  let a_native = a.native().clone();
  let b_native = b.native().clone();
  config.value.general.game_desktop.enabled = true;
  state.game_desktop.home = Some(1);
  state.game_desktop.games = Some(2);
  state.game_desktop.observe_desktop(2);
  crate::game_desktop::reconcile_work(
    &mut state,
    &mut config,
    |_| panic!("still on Games"),
    |_| panic!("still on Games"),
  )
  .unwrap();
  state.game_desktop.observe_desktop(1);
  crate::game_desktop::reconcile_work(
    &mut state,
    &mut config,
    |_| Ok(Vec::new()),
    |window| (window == &b_native).then_some(3),
  )
  .unwrap();
  assert_eq!(state.window_from_native(&a_native).unwrap().id(), a.id());
  assert!(state.window_from_native(&b_native).is_none());
  layout::validate(&state.root_container.clone().into()).unwrap();
}

#[test]
fn delayed_cloak_completes_workspace_hide_without_suspending_the_app() {
  let (state, mut config, _, _, a, _) = fixture();
  let mut wm = manager(state);
  let native = a.native().clone();
  let mut source = observer(&native);
  config.value.general.hide_method = HideMethod::Cloak;
  a.set_display_state(DisplayState::Hiding);
  send(&mut wm, &mut config, &mut source, hidden(&native, true));
  assert_eq!(a.display_state(), DisplayState::Hiding);
  source.visible = Ok(false);
  send(&mut wm, &mut config, &mut source, hidden(&native, true));
  assert_eq!(a.display_state(), DisplayState::Hidden);
  assert!(!a.app_hidden());
  assert_eq!(a.state(), WindowState::Tiling);
}

#[test]
fn dpi_change_keeps_monitor_identity_and_visible_custom_placement() {
  let (mut state, mut config, _, _, a, _) = fixture();
  let original = state.monitors()[0].clone();
  original.set_native_properties(display(1, 0, 96).1);
  let floating = update_window_state(
    a.clone().into(),
    WindowState::Floating(FloatingStateConfig::default()),
    &mut state,
    &config,
  )
  .unwrap();
  let placement = Rect::from_xy(60, 70, 260, 210);
  floating.set_floating_placement(placement.clone());
  floating.set_has_custom_floating_placement(true);
  floating.set_has_pending_dpi_adjustment(false);
  let mut wm = manager(state);
  let mut source = observer(&a.native());
  for bad in [Err("transient enumeration failure".into()), Ok(Vec::new())]
  {
    source.displays = bad;
    send(
      &mut wm,
      &mut config,
      &mut source,
      PlatformEvent::DisplaySettingsChanged,
    );
    assert_eq!(original.native_properties().dpi, 96);
    assert!(!floating.has_pending_dpi_adjustment());
  }
  source.displays = Ok(vec![display(7, 0, 144)]);
  send(
    &mut wm,
    &mut config,
    &mut source,
    PlatformEvent::DisplaySettingsChanged,
  );
  let updated = &wm.state.monitors()[0];
  assert_eq!(updated.id(), original.id());
  assert_eq!(updated.native_properties().dpi, 144);
  assert!(floating.has_pending_dpi_adjustment());
  assert_eq!(floating.floating_placement(), placement);
  assert!(updated.to_rect().unwrap().intersection_area(&placement) > 0);
}
