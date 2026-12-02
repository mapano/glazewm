//! Plans window effects from the committed model and executes them through
//! an injectable desktop adapter.
use std::{
  cell::RefCell,
  time::{Duration, Instant},
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{DisplayState, HideCorner, HideMethod, WindowState};
use wm_platform::{NativeWindow, Rect, WindowZOrder};

use super::rect_matches;
use crate::{
  models::{Container, WindowContainer},
  sync_tasks::{NativeAttempt, Operation, SyncTasks},
  traits::{CommonGetters, PositionGetters, WindowGetters},
};

mod os;
#[cfg(all(test, target_os = "windows"))]
mod tests;

pub(super) use os::OsEffects;

#[derive(Debug)]
enum Placement {
  Corner,
  Resize,
  Bounds,
}

#[derive(Debug)]
pub(super) struct GeometryPlan {
  rect: Rect,
  placement: Placement,
  order: WindowZOrder,
  wants_maximized: bool,
  can_restore_minimized: bool,
}

impl GeometryPlan {
  /// Uses the same outer bounds for the setter and its acknowledgement.
  pub(super) fn build(
    window: &WindowContainer,
    displayed: bool,
    corner: HideCorner,
    method: &HideMethod,
    order: WindowZOrder,
  ) -> anyhow::Result<Self> {
    let properties = window.native_properties();
    let (rect, placement) =
      if *method == HideMethod::PlaceInCorner && !displayed {
        let area = window
          .monitor()
          .context("No monitor.")?
          .native_properties()
          .working_area;
        let frame = &properties.frame;
        let x = match corner {
          HideCorner::BottomLeft => area.left + 1 - frame.width(),
          HideCorner::BottomRight => area.right - 1,
        };
        (
          Rect::from_xy(x, area.bottom - 1, frame.width(), frame.height()),
          Placement::Corner,
        )
      } else {
        let rect = window
          .to_rect()?
          .apply_delta(&window.total_border_delta()?, None);
        let placement = if window.active_drag().is_some() {
          Placement::Resize
        } else {
          Placement::Bounds
        };
        (rect, placement)
      };
    Ok(Self {
      rect,
      placement,
      order,
      wants_maximized: matches!(window.state(), WindowState::Fullscreen(state) if state.maximized),
      can_restore_minimized: displayed && properties.is_minimized,
    })
  }

  /// While dragging, the user owns position and the WM owns only size.
  pub(super) fn matches_rect(&self, actual: &Rect) -> bool {
    if matches!(self.placement, Placement::Resize) {
      (i64::from(actual.width()) - i64::from(self.rect.width())).abs() <= 1
        && (i64::from(actual.height()) - i64::from(self.rect.height()))
          .abs()
          <= 1
    } else {
      rect_matches(actual, &self.rect)
    }
  }

  /// Z-order and the position during a drag are tracked independently.
  fn key(&self) -> String {
    if matches!(self.placement, Placement::Resize) {
      format!(
        "Resize:{}x{}:{}:{}",
        self.rect.width(),
        self.rect.height(),
        self.wants_maximized,
        self.can_restore_minimized,
      )
    } else {
      format!(
        "{:?}:{:?}:{}:{}",
        self.placement,
        self.rect,
        self.wants_maximized,
        self.can_restore_minimized,
      )
    }
  }
}

pub(super) struct WindowPlan {
  geometry: Option<anyhow::Result<GeometryPlan>>,
  displayed: bool,
  method: HideMethod,
}

impl WindowPlan {
  /// Derives the next targets from model state, with no native reads.
  pub(super) fn build(
    window: &WindowContainer,
    displayed: bool,
    corner: HideCorner,
    method: HideMethod,
    order: WindowZOrder,
  ) -> Self {
    let geometry = (window.state() != WindowState::Minimized).then(|| {
      GeometryPlan::build(window, displayed, corner, &method, order)
    });
    Self {
      geometry,
      displayed,
      method,
    }
  }
}

pub(super) enum FocusTarget {
  Window {
    native: NativeWindow,
    displayed: bool,
  },
  Desktop,
}

impl FocusTarget {
  /// Resolves the model's focused window or its empty workspace.
  pub(super) fn from_container(container: &Container) -> Self {
    if let Ok(window) = container.as_window_container() {
      Self::Window {
        native: window.native().clone(),
        displayed: window.workspace().is_some_and(|w| w.is_displayed()),
      }
    } else {
      Self::Desktop
    }
  }
}

pub(super) enum GeometryWrite<'a> {
  Frame(&'a Rect),
  Resize(&'a Rect),
  #[cfg(target_os = "windows")]
  Restore(&'a Rect),
  #[cfg(target_os = "windows")]
  Maximize,
  #[cfg(target_os = "windows")]
  Bounds {
    rect: &'a Rect,
    order: &'a WindowZOrder,
    frame_changed: bool,
  },
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
pub(super) enum VisibilityWrite {
  Cloak(bool),
  Show,
  Hide,
}

pub(super) trait NativeEffects {
  fn active_desktop(&self) -> anyhow::Result<u128>;
  fn minimized(&self, window: &NativeWindow) -> anyhow::Result<bool>;
  fn maximized(&self, window: &NativeWindow) -> anyhow::Result<bool>;
  fn can_maximize(&self, window: &NativeWindow) -> bool;
  fn outer_rect(&self, window: &NativeWindow) -> anyhow::Result<Rect>;
  fn visible(&self, window: &NativeWindow) -> anyhow::Result<bool>;
  fn focused(&self, target: &FocusTarget) -> anyhow::Result<bool>;
  fn write_geometry(
    &self,
    window: &NativeWindow,
    write: GeometryWrite<'_>,
  ) -> anyhow::Result<()>;
  #[cfg(target_os = "windows")]
  fn write_visibility(
    &self,
    window: &NativeWindow,
    write: VisibilityWrite,
  ) -> anyhow::Result<()>;
  fn write_focus(&self, target: &FocusTarget) -> anyhow::Result<()>;
}

pub(super) enum DesktopScope {
  Unrestricted,
  #[cfg(target_os = "windows")]
  Work(Option<u128>),
}

pub(super) enum DesktopInterruption {
  Changed(u128),
  Unavailable(anyhow::Error),
}

/// Stops a synchronization pass as soon as its desktop changes.
pub(super) struct Executor<'a, B> {
  native: &'a B,
  desktop: DesktopScope,
  interrupted: RefCell<Option<DesktopInterruption>>,
}

impl<'a, B: NativeEffects> Executor<'a, B> {
  pub(super) fn new(native: &'a B, desktop: DesktopScope) -> Self {
    Self {
      native,
      desktop,
      interrupted: RefCell::new(None),
    }
  }

  /// Rechecks desktop ownership immediately before effects or
  /// acknowledgements.
  pub(super) fn allowed(&self) -> bool {
    if self.interrupted.borrow().is_some() {
      return false;
    }
    match self.desktop {
      DesktopScope::Unrestricted => true,
      #[cfg(target_os = "windows")]
      DesktopScope::Work(Some(expected)) => {
        match self.native.active_desktop() {
          Ok(current) if current == expected => true,
          Ok(current) => {
            self
              .interrupted
              .replace(Some(DesktopInterruption::Changed(current)));
            false
          }
          Err(error) => {
            self
              .interrupted
              .replace(Some(DesktopInterruption::Unavailable(error)));
            false
          }
        }
      }
      #[cfg(target_os = "windows")]
      DesktopScope::Work(None) => {
        self
          .interrupted
          .replace(Some(DesktopInterruption::Unavailable(
            anyhow::anyhow!("No work desktop is available"),
          )));
        false
      }
    }
  }

  pub(super) fn stopped(&self) -> bool {
    self.interrupted.borrow().is_some()
  }

  pub(super) fn interruption(self) -> Option<DesktopInterruption> {
    self.interrupted.into_inner()
  }

  /// Defers without issuing the setter if a native read changed desktops.
  fn write(
    &self,
    setter: impl FnOnce() -> anyhow::Result<()>,
  ) -> anyhow::Result<NativeAttempt> {
    if !self.allowed() {
      return Ok(NativeAttempt::Deferred);
    }
    setter()?;
    Ok(NativeAttempt::Applied)
  }

  /// Applies geometry and visibility independently through the same
  /// scheduler.
  pub(super) fn synchronize_window(
    &self,
    window: &WindowContainer,
    plan: &WindowPlan,
    tasks: &mut SyncTasks,
    now: Instant,
  ) {
    if self.stopped() {
      return;
    }
    let native = window.native().clone();
    let id = window.id();
    window.set_display_state(
      match (window.display_state(), plan.displayed) {
        (DisplayState::Hidden | DisplayState::Hiding, true) => {
          DisplayState::Showing
        }
        (DisplayState::Shown | DisplayState::Showing, false) => {
          DisplayState::Hiding
        }
        (state, _) => state,
      },
    );

    match &plan.geometry {
      Some(Ok(target)) => {
        if tasks.drive_guarded(
          id,
          Operation::Geometry,
          target.key(),
          now,
          Duration::from_millis(500),
          || self.geometry_matches(&native, target),
          || self.allowed(),
          || self.set_geometry(&native, target),
        ) {
          window.set_has_pending_dpi_adjustment(false);
          if plan.method == HideMethod::PlaceInCorner {
            acknowledge_visibility(window, plan.displayed);
          }
        }
      }
      Some(Err(error)) => {
        tasks.drive_guarded(
          id,
          Operation::Geometry,
          format!("geometry plan: {error:#}"),
          now,
          Duration::from_millis(500),
          || Ok(false),
          || self.allowed(),
          || Err(anyhow::anyhow!("{error:#}")),
        );
      }
      None => tasks.cancel(id, Operation::Geometry),
    }

    #[cfg(target_os = "windows")]
    if plan.method == HideMethod::PlaceInCorner {
      tasks.cancel(id, Operation::Visibility);
    } else if !self.stopped()
      && tasks.drive_guarded(
        id,
        Operation::Visibility,
        visibility_key(plan.displayed, &plan.method),
        now,
        Duration::from_millis(250),
        || Ok(self.native.visible(&native)? == plan.displayed),
        || self.allowed(),
        || self.set_visibility(&native, plan.displayed, &plan.method),
      )
    {
      acknowledge_visibility(window, plan.displayed);
    }
  }

  /// Focus waits on confirmed visibility and can be superseded by a new
  /// target.
  pub(super) fn synchronize_focus(
    &self,
    id: Uuid,
    target: &FocusTarget,
    tasks: &mut SyncTasks,
    now: Instant,
  ) -> bool {
    tasks.retain_target(Operation::Focus, id);
    if self.stopped() {
      return false;
    }
    tasks.drive_guarded(
      id,
      Operation::Focus,
      id.to_string(),
      now,
      Duration::from_millis(250),
      || self.native.focused(target),
      || self.allowed(),
      || {
        if let FocusTarget::Window { native, displayed } = target {
          if !displayed || !self.native.visible(native)? {
            return Ok(NativeAttempt::Deferred);
          }
        }
        self.write(|| self.native.write_focus(target))
      },
    )
  }

  fn geometry_matches(
    &self,
    native: &NativeWindow,
    plan: &GeometryPlan,
  ) -> anyhow::Result<bool> {
    if self.native.minimized(native)? {
      return Ok(false);
    }
    let expected_maximized =
      plan.wants_maximized && self.native.can_maximize(native);
    if self.native.maximized(native)? != expected_maximized {
      return Ok(false);
    }
    Ok(plan.matches_rect(&self.native.outer_rect(native)?))
  }

  fn set_geometry(
    &self,
    native: &NativeWindow,
    plan: &GeometryPlan,
  ) -> anyhow::Result<NativeAttempt> {
    let minimized = self.native.minimized(native)?;
    if minimized && !plan.can_restore_minimized {
      return Ok(NativeAttempt::Deferred);
    }
    let write = |operation| {
      self.write(|| self.native.write_geometry(native, operation))
    };
    match plan.placement {
      Placement::Corner => write(GeometryWrite::Frame(&plan.rect)),
      Placement::Resize => write(GeometryWrite::Resize(&plan.rect)),
      Placement::Bounds => {
        #[cfg(not(target_os = "windows"))]
        {
          write(GeometryWrite::Frame(&plan.rect))
        }
        #[cfg(target_os = "windows")]
        {
          let maximize =
            plan.wants_maximized && self.native.can_maximize(native);
          let maximized = !minimized && self.native.maximized(native)?;
          if (minimized || (maximized && !maximize))
            && matches!(
              write(GeometryWrite::Restore(&plan.rect))?,
              NativeAttempt::Deferred
            )
          {
            return Ok(NativeAttempt::Deferred);
          }
          if maximize
            && !maximized
            && matches!(
              write(GeometryWrite::Maximize)?,
              NativeAttempt::Deferred
            )
          {
            return Ok(NativeAttempt::Deferred);
          }
          write(GeometryWrite::Bounds {
            rect: &plan.rect,
            order: &plan.order,
            frame_changed: !maximize,
          })
        }
      }
    }
  }

  #[cfg(target_os = "windows")]
  fn set_visibility(
    &self,
    native: &NativeWindow,
    visible: bool,
    method: &HideMethod,
  ) -> anyhow::Result<NativeAttempt> {
    use VisibilityWrite::{Cloak, Hide, Show};
    let operations: &[_] = match (method, visible) {
      (HideMethod::Cloak, _) => &[Cloak(!visible)],
      (HideMethod::Hide, true) => &[Cloak(false), Show],
      (HideMethod::Hide, false) => &[Hide, Cloak(false)],
      (HideMethod::PlaceInCorner, _) => {
        return Ok(NativeAttempt::Deferred)
      }
    };
    for &operation in operations {
      if matches!(
        self.write(|| self.native.write_visibility(native, operation))?,
        NativeAttempt::Deferred
      ) {
        return Ok(NativeAttempt::Deferred);
      }
    }
    Ok(NativeAttempt::Applied)
  }
}

/// Matches the request key also used by asynchronously observed events.
pub(crate) fn visibility_key(
  visible: bool,
  method: &HideMethod,
) -> String {
  format!("{visible}:{method:?}")
}

fn acknowledge_visibility(window: &WindowContainer, visible: bool) {
  window.set_display_state(if visible {
    DisplayState::Shown
  } else {
    DisplayState::Hidden
  });
}
