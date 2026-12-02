use std::cell::{Cell, RefCell};

use wm_platform::{LengthValue, RectDelta, WindowId};

use super::*;
use crate::{
  event_preparation, layout_integration_tests::fixture, sync_tasks::Phase,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
  Desktop,
  Frame,
  Visibility,
}

#[derive(Debug, PartialEq, Eq)]
enum Write {
  Frame(Rect),
  Resize(Rect),
  Restore(Rect),
  Maximize,
  Bounds(Rect),
  Cloak(bool),
  Show,
  Hide,
  Focus(Option<WindowId>),
}

struct TestDesktop {
  active: Cell<u128>,
  frame: RefCell<Rect>,
  minimized: Cell<bool>,
  visible: Cell<bool>,
  foreground: Cell<Option<WindowId>>,
  fail_read: Cell<Option<Read>>,
  switch_after_read: Cell<Option<Read>>,
  fail_bounds: Cell<bool>,
  fail_focus: Cell<bool>,
  writes: RefCell<Vec<Write>>,
}

impl TestDesktop {
  fn new(frame: Rect) -> Self {
    Self {
      active: Cell::new(1),
      frame: RefCell::new(frame),
      minimized: Cell::new(false),
      visible: Cell::new(true),
      foreground: Cell::new(None),
      fail_read: Cell::new(None),
      switch_after_read: Cell::new(None),
      fail_bounds: Cell::new(false),
      fail_focus: Cell::new(false),
      writes: RefCell::new(Vec::new()),
    }
  }

  fn read<T>(&self, kind: Read, result: T) -> anyhow::Result<T> {
    if self.switch_after_read.get() == Some(kind) {
      self.switch_after_read.set(None);
      self.active.set(2);
    }
    anyhow::ensure!(
      self.fail_read.get() != Some(kind),
      "Injected read failure"
    );
    Ok(result)
  }
}

impl NativeEffects for TestDesktop {
  fn active_desktop(&self) -> anyhow::Result<u128> {
    self.read(Read::Desktop, self.active.get())
  }

  fn minimized(&self, _: &NativeWindow) -> anyhow::Result<bool> {
    Ok(self.minimized.get())
  }

  fn maximized(&self, _: &NativeWindow) -> anyhow::Result<bool> {
    Ok(false)
  }

  fn can_maximize(&self, _: &NativeWindow) -> bool {
    true
  }

  fn outer_rect(&self, _: &NativeWindow) -> anyhow::Result<Rect> {
    self.read(Read::Frame, self.frame.borrow().clone())
  }

  fn visible(&self, _: &NativeWindow) -> anyhow::Result<bool> {
    self.read(Read::Visibility, self.visible.get())
  }

  fn focused(&self, target: &FocusTarget) -> anyhow::Result<bool> {
    Ok(match target {
      FocusTarget::Window { native, .. } => {
        self.foreground.get() == Some(native.id())
      }
      FocusTarget::Desktop => self.foreground.get().is_none(),
    })
  }

  fn write_geometry(
    &self,
    _: &NativeWindow,
    write: GeometryWrite<'_>,
  ) -> anyhow::Result<()> {
    self.writes.borrow_mut().push(match write {
      GeometryWrite::Bounds { rect, .. } => Write::Bounds(rect.clone()),
      GeometryWrite::Frame(rect) => Write::Frame(rect.clone()),
      GeometryWrite::Resize(rect) => Write::Resize(rect.clone()),
      GeometryWrite::Restore(rect) => Write::Restore(rect.clone()),
      GeometryWrite::Maximize => Write::Maximize,
    });
    anyhow::ensure!(!self.fail_bounds.get(), "Injected setter failure");
    Ok(())
  }

  fn write_visibility(
    &self,
    _: &NativeWindow,
    write: VisibilityWrite,
  ) -> anyhow::Result<()> {
    self.writes.borrow_mut().push(match write {
      VisibilityWrite::Cloak(cloak) => Write::Cloak(cloak),
      VisibilityWrite::Show => Write::Show,
      VisibilityWrite::Hide => Write::Hide,
    });
    Ok(())
  }

  fn write_focus(&self, target: &FocusTarget) -> anyhow::Result<()> {
    self.writes.borrow_mut().push(Write::Focus(match target {
      FocusTarget::Window { native, .. } => Some(native.id()),
      FocusTarget::Desktop => None,
    }));
    anyhow::ensure!(!self.fail_focus.get(), "Injected focus failure");
    Ok(())
  }
}

fn cloak_plan(
  window: &WindowContainer,
  displayed: bool,
  order: WindowZOrder,
) -> WindowPlan {
  WindowPlan::build(
    window,
    displayed,
    HideCorner::BottomLeft,
    HideMethod::Cloak,
    order,
  )
}

fn bounds(window: &WindowContainer) -> Rect {
  window
    .to_rect()
    .unwrap()
    .apply_delta(&window.total_border_delta().unwrap(), None)
}

#[test]
fn delayed_geometry_confirms_the_same_outer_bounds_without_another_setter()
{
  let (_state, _, _, _, a, b) = fixture();
  let window: WindowContainer = a.into();
  window.update_native_properties(|p| {
    p.shadow_borders = RectDelta::new(
      LengthValue::from_px(7),
      LengthValue::from_px(7),
      LengthValue::from_px(7),
      LengthValue::from_px(7),
    );
  });
  window.set_has_pending_dpi_adjustment(true);
  let expected = bounds(&window);
  let desktop = TestDesktop::new(window.to_rect().unwrap());
  let executor = Executor::new(&desktop, DesktopScope::Work(Some(1)));
  let mut tasks = SyncTasks::default();
  let now = Instant::now();
  let key = (window.id(), Operation::Geometry);

  executor.synchronize_window(
    &window,
    &cloak_plan(&window, true, WindowZOrder::Normal),
    &mut tasks,
    now,
  );
  assert_eq!(*desktop.writes.borrow(), [Write::Bounds(expected.clone())]);
  let generation = tasks.failures[&key].generation;
  assert_eq!(tasks.failures[&key].phase, Phase::Waiting);

  let reordered =
    cloak_plan(&window, true, WindowZOrder::AfterWindow(b.native().id()));
  executor.synchronize_window(
    &window,
    &reordered,
    &mut tasks,
    now + Duration::from_millis(50),
  );
  assert_eq!(tasks.failures[&key].generation, generation);
  assert!(window.has_pending_dpi_adjustment());
  *desktop.frame.borrow_mut() = expected;
  executor.synchronize_window(
    &window,
    &reordered,
    &mut tasks,
    now + Duration::from_millis(100),
  );

  assert!(!tasks.failures.contains_key(&key));
  assert!(!window.has_pending_dpi_adjustment());
  assert_eq!(desktop.writes.borrow().len(), 1);
}

#[test]
fn visibility_survives_read_errors_and_finishes_while_geometry_retries() {
  let (_state, _, _, _, window, _) = fixture();
  let window: WindowContainer = window.into();
  window.set_display_state(DisplayState::Hidden);
  let desktop = TestDesktop::new(Rect::from_xy(0, 0, 1, 1));
  desktop.visible.set(false);
  desktop.fail_read.set(Some(Read::Visibility));
  desktop.fail_bounds.set(true);
  let executor = Executor::new(&desktop, DesktopScope::Work(Some(1)));
  let plan = cloak_plan(&window, true, WindowZOrder::Normal);
  let now = Instant::now();
  let mut tasks = SyncTasks::default();

  executor.synchronize_window(&window, &plan, &mut tasks, now);
  executor.synchronize_window(
    &window,
    &plan,
    &mut tasks,
    now + Duration::from_millis(50),
  );
  assert_eq!(window.display_state(), DisplayState::Showing);
  let visibility = (window.id(), Operation::Visibility);
  assert!(tasks.failures[&visibility]
    .error
    .contains("Injected read failure"));
  assert_eq!(tasks.failures[&visibility].attempts, 1);

  desktop.fail_read.set(None);
  desktop.visible.set(true);
  executor.synchronize_window(
    &window,
    &plan,
    &mut tasks,
    now + Duration::from_millis(100),
  );

  let geometry = (window.id(), Operation::Geometry);
  assert!(tasks.failures[&geometry]
    .error
    .contains("Injected setter failure"));
  assert!(!tasks.failures.contains_key(&visibility));
  assert_eq!(window.display_state(), DisplayState::Shown);
  assert_eq!(
    desktop
      .writes
      .borrow()
      .iter()
      .filter(|write| **write == Write::Cloak(false))
      .count(),
    1
  );
}

#[test]
fn switch_during_geometry_read_defers_confirmation_and_writes_on_either_result(
) {
  for was_already_positioned in [false, true] {
    let (_state, _, _, _, a, _) = fixture();
    let window = a.into();
    let expected = bounds(&window);
    let actual = if was_already_positioned {
      expected.clone()
    } else {
      Rect::from_xy(0, 0, 1, 1)
    };
    let desktop = TestDesktop::new(actual);
    desktop.switch_after_read.set(Some(Read::Frame));
    let executor = Executor::new(&desktop, DesktopScope::Work(Some(1)));
    let mut tasks = SyncTasks::default();
    let now = Instant::now();
    let plan = cloak_plan(&window, true, WindowZOrder::Normal);
    let key = (window.id(), Operation::Geometry);
    executor.synchronize_window(&window, &plan, &mut tasks, now);

    assert!(matches!(
      executor.interruption(),
      Some(DesktopInterruption::Changed(2))
    ));
    assert!(desktop.writes.borrow().is_empty());
    assert_eq!(tasks.failures[&key].attempts, 0);

    desktop.active.set(1);
    let return_to_work =
      Executor::new(&desktop, DesktopScope::Work(Some(1)));
    return_to_work.synchronize_window(
      &window,
      &plan,
      &mut tasks,
      now + Duration::from_millis(50),
    );
    if was_already_positioned {
      assert!(desktop.writes.borrow().is_empty());
      assert!(!tasks.failures.contains_key(&key));
    } else {
      assert_eq!(*desktop.writes.borrow(), [Write::Bounds(expected)]);
      assert_eq!(tasks.failures[&key].attempts, 1);
    }
  }
}

#[test]
fn desktop_read_failure_leaves_the_request_pending_without_a_write() {
  let (_state, _, _, _, a, _) = fixture();
  let window: WindowContainer = a.into();
  let desktop = TestDesktop::new(Rect::from_xy(0, 0, 1, 1));
  desktop.fail_read.set(Some(Read::Desktop));
  let executor = Executor::new(&desktop, DesktopScope::Work(Some(1)));
  let plan = cloak_plan(&window, true, WindowZOrder::Normal);
  let mut tasks = SyncTasks::default();
  let now = Instant::now();

  executor.synchronize_window(&window, &plan, &mut tasks, now);

  let key = (window.id(), Operation::Geometry);
  assert!(matches!(
    executor.interruption(),
    Some(DesktopInterruption::Unavailable(_))
  ));
  assert_eq!(tasks.failures[&key].attempts, 0);
  assert!(desktop.writes.borrow().is_empty());

  desktop.fail_read.set(None);
  let recovered = Executor::new(&desktop, DesktopScope::Work(Some(1)));
  recovered.synchronize_window(
    &window,
    &plan,
    &mut tasks,
    now + Duration::from_millis(50),
  );
  assert_eq!(tasks.failures[&key].attempts, 1);
  assert_eq!(*desktop.writes.borrow(), [Write::Bounds(bounds(&window))]);
}

#[test]
fn focus_rechecks_desktop_after_its_visibility_read() {
  let (_state, _, _, _, a, _) = fixture();
  let target = FocusTarget::from_container(&a.as_container());
  let desktop = TestDesktop::new(bounds(&a.clone().into()));
  desktop.switch_after_read.set(Some(Read::Visibility));
  let executor = Executor::new(&desktop, DesktopScope::Work(Some(1)));
  let mut tasks = SyncTasks::default();
  let now = Instant::now();
  let id = a.id();
  let key = (id, Operation::Focus);
  assert!(!executor.synchronize_focus(id, &target, &mut tasks, now));
  assert!(desktop.writes.borrow().is_empty());
  assert_eq!(tasks.failures[&key].attempts, 0);

  desktop.active.set(1);
  let return_to_work =
    Executor::new(&desktop, DesktopScope::Work(Some(1)));
  assert!(!return_to_work.synchronize_focus(
    id,
    &target,
    &mut tasks,
    now + Duration::from_millis(50)
  ));
  assert!(!return_to_work.synchronize_focus(
    id,
    &target,
    &mut tasks,
    now + Duration::from_millis(100)
  ));
  desktop.foreground.set(Some(a.native().id()));
  assert!(return_to_work.synchronize_focus(
    id,
    &target,
    &mut tasks,
    now + Duration::from_millis(150)
  ));
  assert_eq!(
    *desktop.writes.borrow(),
    [Write::Focus(Some(a.native().id()))]
  );
}

#[test]
fn failure_to_focus_a_window_cannot_retry_after_focus_changes() {
  let (_state, _, _, _, a, b) = fixture();
  let desktop = TestDesktop::new(Rect::from_xy(0, 0, 1, 1));
  desktop.fail_focus.set(true);
  let executor = Executor::new(&desktop, DesktopScope::Unrestricted);
  let mut tasks = SyncTasks::default();
  let now = Instant::now();
  let target_a = FocusTarget::from_container(&a.as_container());
  let target_b = FocusTarget::from_container(&b.as_container());

  assert!(!executor.synchronize_focus(a.id(), &target_a, &mut tasks, now));
  let failed = &tasks.failures[&(a.id(), Operation::Focus)];
  assert_eq!(failed.attempts, 1);
  assert!(failed.error.contains("Injected focus failure"));
  let old = failed.generation;

  desktop.fail_focus.set(false);
  assert!(!executor.synchronize_focus(
    b.id(),
    &target_b,
    &mut tasks,
    now + Duration::from_millis(1)
  ));
  assert!(!tasks.confirm(a.id(), Operation::Focus, old));
  assert!(!tasks.failures.contains_key(&(a.id(), Operation::Focus)));
  assert_eq!(
    *desktop.writes.borrow(),
    [
      Write::Focus(Some(a.native().id())),
      Write::Focus(Some(b.native().id()))
    ]
  );
}

#[test]
fn an_unprocessed_minimize_is_kept_until_a_visible_restore_is_intended() {
  let (_state, _, _, _, a, _) = fixture();
  let window: WindowContainer = a.into();
  let expected = bounds(&window);
  let desktop = TestDesktop::new(expected.clone());
  let executor = Executor::new(&desktop, DesktopScope::Unrestricted);
  desktop.minimized.set(true);
  let now = Instant::now();
  let mut tasks = SyncTasks::default();
  executor.synchronize_window(
    &window,
    &cloak_plan(&window, true, WindowZOrder::Normal),
    &mut tasks,
    now,
  );
  assert!(desktop.writes.borrow().is_empty());
  assert_eq!(
    tasks.failures[&(window.id(), Operation::Geometry)].attempts,
    0
  );

  window
    .update_native_properties(|properties| properties.is_minimized = true);
  executor.synchronize_window(
    &window,
    &cloak_plan(&window, false, WindowZOrder::Normal),
    &mut tasks,
    now + Duration::from_millis(50),
  );
  assert!(!desktop
    .writes
    .borrow()
    .iter()
    .any(|write| matches!(write, Write::Restore(_) | Write::Bounds(_))));
  desktop.writes.borrow_mut().clear();
  executor.synchronize_window(
    &window,
    &cloak_plan(&window, true, WindowZOrder::Normal),
    &mut tasks,
    now + Duration::from_millis(100),
  );
  assert_eq!(
    *desktop.writes.borrow(),
    [Write::Restore(expected.clone()), Write::Bounds(expected)]
  );
}

#[test]
fn stale_visibility_event_does_not_confirm_a_reversed_request() {
  let (mut state, _, _, _, a, _) = fixture();
  let window: WindowContainer = a.into();
  let desktop = TestDesktop::new(bounds(&window));
  let executor = Executor::new(&desktop, DesktopScope::Unrestricted);
  let now = Instant::now();
  let tasks = &mut state.layout_memory.sync_tasks;
  desktop.visible.set(false);
  executor.synchronize_window(
    &window,
    &cloak_plan(&window, true, WindowZOrder::Normal),
    tasks,
    now,
  );
  let old =
    tasks.failures[&(window.id(), Operation::Visibility)].generation;

  // The earlier show finishes as the model requests a hide.
  desktop.visible.set(true);
  executor.synchronize_window(
    &window,
    &cloak_plan(&window, false, WindowZOrder::Normal),
    tasks,
    now + Duration::from_millis(16),
  );
  event_preparation::apply(
    event_preparation::Decision::Visibility {
      window: window.clone(),
      visible: true,
      generation: old,
    },
    &mut state,
  );
  assert_eq!(window.display_state(), DisplayState::Hiding);
  assert_ne!(
    state.layout_memory.sync_tasks.failures
      [&(window.id(), Operation::Visibility)]
      .generation,
    old
  );

  desktop.visible.set(false);
  executor.synchronize_window(
    &window,
    &cloak_plan(&window, false, WindowZOrder::Normal),
    &mut state.layout_memory.sync_tasks,
    now + Duration::from_millis(50),
  );
  assert_eq!(window.display_state(), DisplayState::Hidden);
  assert_eq!(
    *desktop.writes.borrow(),
    [Write::Cloak(false), Write::Cloak(true)]
  );
}
