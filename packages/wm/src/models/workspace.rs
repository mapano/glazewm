use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ContainerDto, GapsConfig, TilingDirection, TilingMethod,
  WorkspaceConfig, WorkspaceDto,
};
use wm_platform::{Rect, RectDelta};

use crate::{
  impl_common_getters, impl_container_debug,
  impl_tiling_direction_getters,
  models::{
    Container, DirectionContainer, TilingContainer, WindowContainer,
  },
  traits::{CommonGetters, PositionGetters, TilingDirectionGetters},
};

#[derive(Clone)]
pub struct Workspace(Rc<RefCell<WorkspaceInner>>);

#[derive(Debug, Clone)]
struct WorkspaceInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  config: WorkspaceConfig,
  gaps_config: GapsConfig,
  tiling_direction: TilingDirection,
  tiling_method: TilingMethod,
  next_split_directions: std::collections::HashMap<Uuid, TilingDirection>,
  locked_rects: Option<std::collections::HashMap<Uuid, Rect>>,
  locked_bounds: Option<Rect>,
  locked_layout: Option<crate::layout_memory::WorkspaceLayout>,
}

impl Workspace {
  /// Captures independent field values for restoring a failed transaction.
  pub(crate) fn checkpoint(&self) -> Box<dyn Fn()> {
    let target = self.clone();
    let saved = self.0.borrow().clone();
    Box::new(move || {
      *target.0.borrow_mut() = saved.clone();
    })
  }

  pub fn new(
    config: WorkspaceConfig,
    gaps_config: GapsConfig,
    tiling_direction: TilingDirection,
  ) -> Self {
    let workspace = WorkspaceInner {
      id: Uuid::new_v4(),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      config,
      gaps_config,
      tiling_direction,
      tiling_method: TilingMethod::SplitTree,
      next_split_directions: std::collections::HashMap::new(),
      locked_rects: None,
      locked_bounds: None,
      locked_layout: None,
    };

    Self(Rc::new(RefCell::new(workspace)))
  }

  /// Underlying config for the workspace.
  pub fn is_layout_locked(&self) -> bool {
    self.0.borrow().locked_rects.is_some()
  }

  /// Returns fixed geometry while this workspace is locked.
  pub fn locked_rect(&self, id: Uuid) -> Option<Rect> {
    let inner = self.0.borrow();
    let rect = inner.locked_rects.as_ref()?.get(&id)?.clone();
    let source = inner.locked_bounds.as_ref()?;
    let target = self.monitor()?.native_properties().working_area;
    if *source == target || source.width() <= 0 || source.height() <= 0 {
      return Some(rect);
    }
    let x = |value: i32| {
      target.x()
        + ((f64::from(value - source.x()) * f64::from(target.width())
          / f64::from(source.width()))
        .round() as i32)
    };
    let y = |value: i32| {
      target.y()
        + ((f64::from(value - source.y()) * f64::from(target.height())
          / f64::from(source.height()))
        .round() as i32)
    };
    Some(Rect::from_xy(
      x(rect.x()),
      y(rect.y()),
      x(rect.right) - x(rect.x()),
      y(rect.bottom) - y(rect.y()),
    ))
  }

  /// Freezes current tiling geometry or releases it in one operation.
  pub fn set_layout_locked(&self, locked: bool) -> anyhow::Result<()> {
    if locked == self.is_layout_locked() {
      return Ok(());
    }
    let template =
      locked.then(|| crate::layout_memory::WorkspaceLayout::capture(self));
    let rects = if locked {
      Some(
        self
          .descendants()
          .filter(|c| c.is_split() || c.is_tiling_window())
          .map(|c| Ok((c.id(), c.to_rect()?)))
          .collect::<anyhow::Result<std::collections::HashMap<_, _>>>()?,
      )
    } else {
      None
    };
    self.0.borrow_mut().locked_rects = rects;
    self.0.borrow_mut().locked_bounds = if locked {
      self.monitor().map(|m| m.native_properties().working_area)
    } else {
      None
    };
    self.0.borrow_mut().locked_layout = template;
    if !locked {
      let reservations = self
        .descendants()
        .filter(|c| c.is_split() && !c.has_children())
        .collect::<Vec<_>>();
      for reservation in reservations {
        crate::commands::container::detach_container(reservation)?;
      }
    }
    Ok(())
  }

  /// Original slots remain available after a locked window closes.
  pub fn locked_layout(
    &self,
  ) -> Option<crate::layout_memory::WorkspaceLayout> {
    self.0.borrow().locked_layout.clone().map(|mut layout| {
      layout.locked = true;
      layout
    })
  }

  /// Keeps original window identities for reserved slots across
  /// restoration.
  pub fn set_locked_layout_template(
    &self,
    layout: crate::layout_memory::WorkspaceLayout,
  ) {
    self.0.borrow_mut().locked_layout = Some(layout);
  }

  /// Underlying config for the workspace.
  pub fn tiling_method(&self) -> TilingMethod {
    self.0.borrow().tiling_method.clone()
  }

  /// Updates the insertion and simplification policy.
  pub fn set_tiling_method(&self, method: TilingMethod) {
    self.0.borrow_mut().tiling_method = method;
  }

  /// Returns the unconsumed direction override for an insertion anchor.
  pub fn next_split_direction(
    &self,
    anchor: Uuid,
  ) -> Option<TilingDirection> {
    self.0.borrow().next_split_directions.get(&anchor).cloned()
  }

  /// Sets or consumes a one-shot override after a successful insertion.
  pub fn set_next_split_direction(
    &self,
    anchor: Uuid,
    direction: Option<TilingDirection>,
  ) {
    let mut inner = self.0.borrow_mut();
    if let Some(direction) = direction {
      inner.next_split_directions.insert(anchor, direction);
    } else {
      inner.next_split_directions.remove(&anchor);
    }
  }

  /// Underlying config for the workspace.
  pub fn config(&self) -> WorkspaceConfig {
    self.0.borrow().config.clone()
  }

  /// Update the underlying config for the workspace.
  pub fn set_config(&self, config: WorkspaceConfig) {
    self.0.borrow_mut().config = config;
  }

  /// Whether the workspace is currently displayed by the parent monitor.
  pub fn is_displayed(&self) -> bool {
    self
      .monitor()
      .and_then(|monitor| monitor.displayed_workspace())
      .is_some_and(|workspace| workspace.id() == self.id())
  }

  pub fn set_gaps_config(&self, gaps_config: GapsConfig) {
    self.0.borrow_mut().gaps_config = gaps_config;
  }

  /// Effective outer gaps for this workspace.
  ///
  /// Uses `single_window_outer_gap` when the workspace has a single tiling
  /// window, otherwise falls back to `outer_gap`.
  pub fn outer_gaps(&self) -> RectDelta {
    let is_single_window = self
      .descendants()
      .filter(Container::is_tiling_window)
      .take(2)
      .count()
      == 1;

    let gaps_config = &self.0.borrow().gaps_config;
    let gaps = if is_single_window {
      gaps_config
        .single_window_outer_gap
        .as_ref()
        .unwrap_or(&gaps_config.outer_gap)
    } else {
      &gaps_config.outer_gap
    };

    // TODO: Should this be scaled by the monitor's DPI?
    gaps.clone()
  }

  /// Gets the bounds of a workspace with the given outer gap config.
  fn workspace_rect_with_gap_config(
    &self,
    outer_gaps: &RectDelta,
  ) -> anyhow::Result<Rect> {
    let monitor =
      self.monitor().context("Workspace has no parent monitor.")?;

    let gaps_config = &self.0.borrow().gaps_config;
    let scale_factor = if gaps_config.scale_with_dpi {
      monitor.native_properties().scale_factor
    } else {
      1.
    };

    // Get the delta between the monitor's bounds and its working area.
    let monitor_bounds = monitor.native_properties().bounds;
    let working_area_delta = monitor
      .native_properties()
      .working_area
      .delta(&monitor_bounds);

    Ok(
      monitor_bounds
        // Scale the gaps if `scale_with_dpi` is enabled. Outer gap config
        // values can be a percentage (relative to the monitor bounds), so
        // the outer gap delta needs to be applied prior to the working
        // area delta.
        .apply_delta(&outer_gaps.inverse(), Some(scale_factor))
        .apply_delta(&working_area_delta, None),
    )
  }

  /// Gets the maximum bounds of a workspace considering both `outer_gap`
  /// and `single_window_outer_gap` config values.
  pub fn max_workspace_rect(&self) -> anyhow::Result<Rect> {
    let gaps_config = &self.0.borrow().gaps_config;

    // Get the workspace rect using `outer_gap`.
    let multi_window_rect =
      self.workspace_rect_with_gap_config(&gaps_config.outer_gap)?;

    let Some(single_gap) = &gaps_config.single_window_outer_gap else {
      return Ok(multi_window_rect);
    };

    // Get the workspace rect using `single_window_outer_gap`.
    let single_window_rect =
      self.workspace_rect_with_gap_config(single_gap)?;

    Ok(multi_window_rect.union(&single_window_rect))
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.to_rect()?;
    let config = self.config();

    let children = self
      .children()
      .iter()
      .map(CommonGetters::to_dto)
      .try_collect()?;

    Ok(ContainerDto::Workspace(WorkspaceDto {
      is_layout_locked: self.is_layout_locked(),
      id: self.id(),
      name: config.name,
      display_name: config.display_name,
      parent_id: self.parent().map(|parent| parent.id()),
      children,
      child_focus_order: self.0.borrow().child_focus_order.clone().into(),
      has_focus: self.has_focus(None),
      is_displayed: self.is_displayed(),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
      tiling_direction: self.tiling_direction(),
    }))
  }
}

impl_container_debug!(Workspace);
impl_common_getters!(Workspace);
impl_tiling_direction_getters!(Workspace);

impl PositionGetters for Workspace {
  fn to_rect(&self) -> anyhow::Result<Rect> {
    self.workspace_rect_with_gap_config(&self.outer_gaps())
  }
}

impl std::fmt::Display for Workspace {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(
      f,
      "Workspace(name={}, tiling_direction={:?})",
      self.config().name,
      self.tiling_direction(),
    )
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{GapsConfig, TilingDirection};
  use wm_platform::{LengthValue, RectDelta};

  use super::Workspace;
  use crate::models::{SplitContainer, TilingWindow};

  fn gaps_config() -> GapsConfig {
    GapsConfig {
      outer_gap: RectDelta::new(
        LengthValue::from_px(10),
        LengthValue::from_px(10),
        LengthValue::from_px(10),
        LengthValue::from_px(10),
      ),
      single_window_outer_gap: Some(RectDelta::new(
        LengthValue::from_px(30),
        LengthValue::from_px(30),
        LengthValue::from_px(30),
        LengthValue::from_px(30),
      )),
      ..GapsConfig::default()
    }
  }

  #[test]
  fn nested_bsp_windows_use_multi_window_outer_gap() {
    let first = TilingWindow::mock().call();
    let second = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_containers(vec![first.into(), second.into()])
      .call();
    let workspace = Workspace::mock()
      .gaps_config(gaps_config())
      .tiling_containers(vec![split.into()])
      .call();

    assert!(
      (workspace.outer_gaps().left.amount - 10.0).abs() < f32::EPSILON
    );
  }

  #[test]
  fn nested_single_window_uses_single_window_outer_gap() {
    let window = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![window.into()])
      .call();
    let workspace = Workspace::mock()
      .gaps_config(gaps_config())
      .tiling_containers(vec![split.into()])
      .call();

    assert!(
      (workspace.outer_gaps().left.amount - 30.0).abs() < f32::EPSILON
    );
  }

  #[test]
  fn empty_workspace_uses_multi_window_outer_gap() {
    let workspace = Workspace::mock().gaps_config(gaps_config()).call();

    assert!(
      (workspace.outer_gaps().left.amount - 10.0).abs() < f32::EPSILON
    );
  }
}
