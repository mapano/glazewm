use anyhow::Context;
use tracing::info;
use wm_common::{
  try_warn, TilingDirection, TilingMethod, WindowRuleEvent, WindowState,
  WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{NativeWindow, RectDelta};

use crate::{
  commands::{
    container::{
      attach_container, set_focused_descendant, wrap_in_split_container,
    },
    window::run_window_rules,
    workspace::activate_workspace,
  },
  models::{
    Container, Monitor, NativeWindowProperties, NonTilingWindow,
    SplitContainer, TilingContainer, TilingWindow, WindowContainer,
    Workspace,
  },
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn manage_window(
  native_window: NativeWindow,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  if !config.value.general.managed_monitors.is_empty()
    && state.nearest_monitor(&native_window, config).is_none()
  {
    return Ok(());
  }
  let preserve_foreground =
    !config.value.general.managed_monitors.is_empty()
      && state.dispatcher.focused_window().is_ok_and(|foreground| {
        state.is_on_excluded_monitor(&foreground, config)
      });
  #[cfg(target_os = "windows")]
  if config.value.general.game_desktop.enabled {
    match crate::game_desktop::route_new_window(
      &native_window,
      state,
      config,
    ) {
      Ok(true) => return Ok(()),
      Err(error) => state.game_desktop.report(&error),
      _ => {}
    }
    // A launch on Games must reach Work before the native ownership guard
    // and the suspended-desktop fence. Workspace rules run normally on
    // return.
    crate::game_desktop::route_assigned_work_window(
      &native_window,
      state,
      config,
    )?;
    if state.game_desktop.suspended {
      return Ok(());
    }
    if let Some(home) = state.game_desktop.home {
      // Check before check_is_manageable can uncloak another desktop's
      // window.
      match wm_platform::window_native_desktop(&native_window) {
        Ok(owner) if owner == home => {}
        Ok(owner) => {
          tracing::debug!(hwnd = native_window.id().0, desktop = %uuid::Uuid::from_u128(owner),
            "Window admission deferred: belongs to another native desktop");
          return Ok(());
        }
        Err(error) => {
          tracing::debug!(hwnd = native_window.id().0, error = ?error,
            "Window admission deferred: native desktop ownership unavailable");
          return Ok(());
        }
      }
    }
  }
  let layout_before = crate::layout_memory::LayoutSnapshot::capture(state);
  let previously_focused_container = state.focused_container();
  let owner_workspace = state
    .managed_owner_window(&native_window)
    .and_then(|owner| owner.workspace());

  // Spotify (2026-11-24) and Code (2026-11-25) stayed absent after a
  // missed admission. Do not erase native errors with unwrap_or(None):
  // cleanup now retries visible unmanaged windows through these same
  // ownership/rule gates.
  let native_properties = match check_is_manageable(&native_window) {
    Ok(Some(properties)) => properties,
    Ok(None) => return Ok(()),
    Err(error) => {
      tracing::debug!(hwnd = native_window.id().0, error = ?error,
        "Window admission deferred: native properties unavailable");
      return Ok(());
    }
  };

  // Excluded windows have never received WM effects. Do not cloak/show,
  // resize, focus, or add a taskbar tab just to detach them again.
  if config.ignores_on_manage(&native_properties) {
    tracing::debug!(
      hwnd = native_window.id().0,
      process = native_properties.process_name,
      "Window admission excluded by ignore rule"
    );
    if !state.ignored_windows.contains(&native_window) {
      state.ignored_windows.push(native_window);
    }
    return Ok(());
  }

  // Mark only actual managed candidates, after filtering shell/helper and
  // ignored windows. No cloak or taskbar removal has happened yet.
  #[cfg(all(target_os = "windows", not(test)))]
  if config.value.general.game_desktop.enabled {
    if let Some(home) = state.game_desktop.home {
      wm_platform::remember_window_desktop(&native_window, home)?;
    }
  }

  // Create the window instance. This may fail if the window handle has
  // already been destroyed.
  let window = try_warn!(create_window(
    native_window,
    native_properties,
    target_parent,
    owner_workspace,
    state,
    config
  ));

  // Set the newly added window as focus descendant. This means the window
  // rules will be run as if the window is focused.
  set_focused_descendant(&window.clone().into(), None);

  // Window might be detached if `ignore` command has been invoked.
  let updated_window = run_window_rules(
    window.clone(),
    &WindowRuleEvent::Manage,
    state,
    config,
  )?;

  let should_preserve_workspace_focus =
    updated_window.as_ref().is_some_and(|window| {
      should_preserve_workspace_focus(
        previously_focused_container.as_ref(),
        window,
      )
    });

  if should_preserve_workspace_focus {
    if let Some(previously_focused_container) =
      previously_focused_container
    {
      set_focused_descendant(&previously_focused_container, None);
      state.pending_sync.queue_focus_change();
    }
  }

  if let Some(window) = updated_window {
    if !state.layout_memory.deferred.is_empty()
      && state.managed_owner_window(&window.native()).is_none()
    {
      crate::layout_memory::restore_later_window(
        &window,
        &layout_before,
        state,
        config,
      )?;
    }
    let current = state.window_from_native(&window.native());
    let window = current.unwrap_or(window);
    info!("New window managed: {window}");

    state.emit_event(WmEvent::WindowManaged {
      managed_window: window.to_dto()?,
    });

    // OS focus should be set to the newly added window in case it's not
    // already focused.
    if !should_preserve_workspace_focus {
      state.pending_sync.queue_focus_change();
    }
    if preserve_foreground {
      state.pending_sync.acknowledge_focus();
    }

    // Normally, a `PlatformEvent::WindowFocused` event is what triggers
    // focus effects and workspace reordering to be applied. However, when
    // a window is first launched, this event can come before the
    // window is managed, and so we need to force an update here.
    state.pending_sync.queue_focused_effect_update();
    state.pending_sync.queue_workspace_to_reorder(
      window.workspace().context("No workspace.")?,
    );

    // Sibling containers need to be redrawn if the window is tiling.
    state.pending_sync.queue_container_to_redraw(
      if window.state() == WindowState::Tiling {
        window.parent().context("No parent.")?
      } else {
        window.into()
      },
    );
  }

  Ok(())
}

/// Checks if a window is manageable and retrieves its native properties.
///
/// Returns `Ok(Some(properties))` if the window is manageable and its
/// properties were retrieved successfully.
fn check_is_manageable(
  native_window: &NativeWindow,
) -> anyhow::Result<Option<NativeWindowProperties>> {
  #[cfg(target_os = "windows")]
  if !native_window.is_visible()? {
    let _ = native_window.set_cloaked(false);
  }

  if !native_window.is_visible()? {
    return Ok(None);
  }

  #[cfg(target_os = "macos")]
  {
    use wm_platform::NativeWindowExtMacOs;

    let is_standard_window = native_window.role()? == "AXWindow"
      && native_window.subrole()? == "AXStandardWindow";

    if !is_standard_window {
      return Ok(None);
    }
  }

  // Ensure window has a valid process name, title, etc.
  let native_properties = NativeWindowProperties::try_from(native_window)?;

  #[cfg(target_os = "windows")]
  {
    use wm_platform::{
      NativeWindowWindowsExt, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW,
    };

    // TODO: Temporary fix for managing Flow Launcher until a force manage
    // command is added.
    let is_flow_launcher = native_properties.process_name
      == "Flow.Launcher"
      && native_properties.title == "Flow.Launcher";

    if !is_flow_launcher {
      // Ensure window is top-level (i.e. not a child window). Ignore
      // windows that cannot be focused or if they're unavailable in
      // task switcher (alt+tab menu).
      if native_window.has_window_style(WS_CHILD)
        || native_window
          .has_window_style_ex(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
      {
        return Ok(None);
      }

      // Some applications spawn top-level windows for menus that
      // should be ignored. This includes the autocomplete popup in
      // Notepad++ and title bar menu in Keepass. Although not
      // foolproof, these can typically be identified by having an
      // owner window and no title bar.
      if native_window.has_owner_window()
        && !native_window.has_window_style(WS_CAPTION)
      {
        return Ok(None);
      }
    }
  }

  Ok(Some(native_properties))
}

fn target_parent_with_owner(
  target_parent: Option<Container>,
  owner_workspace: Option<Workspace>,
) -> Option<Container> {
  owner_workspace.map(Into::into).or(target_parent)
}

fn create_window(
  native_window: NativeWindow,
  native_properties: NativeWindowProperties,
  target_parent: Option<Container>,
  owner_workspace: Option<Workspace>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  // A managed owner is the authoritative placement target, including
  // during initial population when a monitor-derived parent is provided.
  let target_parent =
    target_parent_with_owner(target_parent, owner_workspace);

  let nearest_monitor = state
    .nearest_monitor(&native_window, config)
    .context("No nearest monitor.")?;

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No nearest workspace.")?;

  let gaps_config = config.value.gaps.clone();
  let mut window_state =
    window_state_to_create(&native_properties, &nearest_monitor, config)?;
  let initial_workspace = if target_parent.is_none() {
    initial_workspace_from_rules(&native_properties, state, config)?
  } else {
    None
  };

  // Attach the new window as the first child of the target parent (if
  // provided), otherwise, insert it using the configured tiling method.
  let insertion_target = match target_parent {
    Some(parent) => insertion_target_for_parent(
      &window_state,
      parent,
      &config.value.window_behavior.tiling_method,
    )?,
    None => {
      insertion_target(&window_state, state, config, initial_workspace)?
    }
  };

  let target_workspace = insertion_target.target_workspace()?;
  if target_workspace.is_layout_locked()
    && window_state == WindowState::Tiling
  {
    window_state = WindowState::Floating(
      config.value.window_behavior.state_defaults.floating.clone(),
    );
  }
  let insertion_target = if window_state != WindowState::Tiling {
    WindowInsertionTarget::AtIndex {
      target_parent: target_workspace.clone().into(),
      target_index: target_workspace.child_count(),
    }
  } else {
    insertion_target
  };

  let prefers_centered = config
    .value
    .window_behavior
    .state_defaults
    .floating
    .centered;

  // Calculate where window should be placed when floating is enabled. Use
  // the original width/height of the window and optionally position it in
  // the center of the workspace.
  let is_same_workspace = nearest_workspace.id() == target_workspace.id();
  let floating_placement = {
    let placement = if !is_same_workspace || prefers_centered {
      native_properties
        .frame
        .translate_to_center(&target_workspace.to_rect()?)
    } else {
      native_properties.frame.clone()
    };

    // Clamp the window size to be within the workspace's outer gaps. 10px
    // is arbitrary - helps differentiate from tiling windows.
    let max_workspace_rect = target_workspace.max_workspace_rect()?;
    placement.clamp_size(
      max_workspace_rect.width() - 10,
      max_workspace_rect.height() - 10,
    )
  };

  // Window has no border delta unless it's later changed via the
  // `adjust_borders` command.
  let border_delta = RectDelta::zero();

  let window_container: WindowContainer = match window_state {
    WindowState::Tiling => TilingWindow::new(
      None,
      native_window,
      native_properties,
      None,
      border_delta,
      floating_placement,
      false,
      gaps_config,
      Vec::new(),
      None,
    )
    .into(),
    _ => NonTilingWindow::new(
      None,
      native_window,
      native_properties,
      window_state,
      None,
      border_delta,
      None,
      floating_placement,
      !prefers_centered,
      Vec::new(),
      None,
    )
    .into(),
  };

  attach_window_container(
    &window_container.clone().into(),
    insertion_target,
    config,
  )?;

  // The OS might spawn the window on a different monitor to the target
  // parent, so adjustments might need to be made because of DPI.
  if nearest_monitor
    .has_dpi_difference(&window_container.clone().into())?
  {
    window_container.set_has_pending_dpi_adjustment(true);
  }

  Ok(window_container)
}

/// Gets the initial state for a window based on its native state.
///
/// Note that maximized windows are initialized as tiling.
fn window_state_to_create(
  native_properties: &NativeWindowProperties,
  nearest_monitor: &Monitor,
  config: &UserConfig,
) -> anyhow::Result<WindowState> {
  if native_properties.is_minimized {
    return Ok(WindowState::Minimized);
  }

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No workspace.")?;

  // Only initialize as fullscreen if the window *exceeds* the workspace
  // bounds (due to the 1px inset).
  //
  // For example, with 0px outer gaps and a window that covers the entire
  // workspace, it would still not be initialized as fullscreen. The window
  // needs to be within the workspace's outer gaps by at least 1px on each
  // side.
  if !native_properties.is_maximized
    && native_properties
      .frame
      .inset(1)
      .contains_rect(&nearest_workspace.max_workspace_rect()?)
  {
    return Ok(WindowState::Fullscreen(
      config
        .value
        .window_behavior
        .state_defaults
        .fullscreen
        .clone(),
    ));
  }

  // Initialize windows that can't be resized as floating.
  if !native_properties.is_resizable {
    return Ok(WindowState::Floating(
      config.value.window_behavior.state_defaults.floating.clone(),
    ));
  }

  Ok(WindowState::default_from_config(&config.value))
}

/// Gets where to insert a new window in the container tree.
///
/// Rules:
/// - For non-tiling windows: Always append to the workspace.
/// - For tiling windows:
///   1. Try to insert after the focused tiling window if one exists.
///   2. If a non-tiling window is focused, try to insert after the first
///      tiling window found.
///   3. If no tiling windows exist, append to the workspace.
///
/// Returns tuple of (parent container, insertion index).
enum WindowInsertionTarget {
  AtIndex {
    target_parent: Container,
    target_index: usize,
  },
  BspSplit {
    sibling: TilingContainer,
  },
}

impl WindowInsertionTarget {
  fn target_workspace(&self) -> anyhow::Result<Workspace> {
    match self {
      Self::AtIndex { target_parent, .. } => {
        target_parent.workspace().context("No target workspace.")
      }
      Self::BspSplit { sibling } => {
        sibling.workspace().context("No target workspace.")
      }
    }
  }
}

fn insertion_target(
  window_state: &WindowState,
  state: &WmState,
  config: &UserConfig,
  target_workspace: Option<Workspace>,
) -> anyhow::Result<WindowInsertionTarget> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;
  let target_workspace =
    target_workspace.unwrap_or(focused_workspace.clone());

  // For tiling windows, try to find a suitable tiling window to insert
  // next to.
  if *window_state == WindowState::Tiling {
    let sibling = if target_workspace.id() == focused_workspace.id() {
      match &focused_container {
        Container::TilingWindow(_) => {
          focused_container.as_tiling_container().ok()
        }
        _ => focused_workspace
          .descendant_focus_order()
          .find(Container::is_tiling_window)
          .and_then(|container| container.as_tiling_container().ok()),
      }
    } else {
      target_workspace
        .descendant_focus_order()
        .find(Container::is_tiling_window)
        .and_then(|container| container.as_tiling_container().ok())
    };

    if let Some(sibling) = sibling {
      return if config.value.window_behavior.tiling_method
        == TilingMethod::Bsp
      {
        Ok(WindowInsertionTarget::BspSplit { sibling })
      } else {
        Ok(WindowInsertionTarget::AtIndex {
          target_parent: sibling.parent().context("No parent.")?,
          target_index: sibling.index() + 1,
        })
      };
    }
  }

  // Default to appending to workspace.
  Ok(WindowInsertionTarget::AtIndex {
    target_index: target_workspace.child_count(),
    target_parent: target_workspace.into(),
  })
}

fn insertion_target_for_parent(
  window_state: &WindowState,
  target_parent: Container,
  tiling_method: &TilingMethod,
) -> anyhow::Result<WindowInsertionTarget> {
  if *window_state == WindowState::Tiling
    && *tiling_method == TilingMethod::Bsp
    && target_parent.is_workspace()
  {
    let workspace = target_parent
      .as_workspace()
      .cloned()
      .context("Target parent is not a workspace.")?;

    return Ok(bsp_insertion_target(&workspace).unwrap_or(
      WindowInsertionTarget::AtIndex {
        target_index: workspace.child_count(),
        target_parent: workspace.into(),
      },
    ));
  }

  Ok(WindowInsertionTarget::AtIndex {
    target_parent,
    target_index: 0,
  })
}

fn bsp_insertion_target(
  target_workspace: &Workspace,
) -> Option<WindowInsertionTarget> {
  target_workspace
    .descendant_focus_order()
    .find(Container::is_tiling_window)
    .and_then(|container| container.as_tiling_container().ok())
    .map(|sibling| WindowInsertionTarget::BspSplit { sibling })
}

fn initial_workspace_from_rules(
  native_properties: &NativeWindowProperties,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<Option<Workspace>> {
  let Some(workspace_name) =
    config.initial_workspace_name_for_window(native_properties)
  else {
    return Ok(None);
  };

  if state.workspace_by_name(&workspace_name).is_none() {
    activate_workspace(Some(&workspace_name), None, state, config)?;
  }

  Ok(state.workspace_by_name(&workspace_name))
}

fn should_preserve_workspace_focus(
  previously_focused_container: Option<&Container>,
  new_window: &WindowContainer,
) -> bool {
  let previous_workspace =
    previously_focused_container.and_then(CommonGetters::workspace);
  let new_window_workspace = new_window.workspace();

  previous_workspace
    .zip(new_window_workspace)
    .is_some_and(|(previous, new)| previous.id() != new.id())
}

fn attach_window_container(
  window: &Container,
  insertion_target: WindowInsertionTarget,
  config: &UserConfig,
) -> anyhow::Result<()> {
  match insertion_target {
    WindowInsertionTarget::AtIndex {
      target_parent,
      target_index,
    } => attach_container(window, &target_parent, Some(target_index)),
    WindowInsertionTarget::BspSplit { sibling } => {
      attach_bsp_container(window, &sibling, &config.value.gaps)
    }
  }
}

pub(crate) fn attach_bsp_container(
  window: &Container,
  sibling: &TilingContainer,
  gaps_config: &wm_common::GapsConfig,
) -> anyhow::Result<()> {
  let split_container = wrap_bsp_sibling(sibling, gaps_config)?;
  attach_container(window, &split_container.into(), None)?;
  sibling
    .workspace()
    .context("No workspace.")?
    .set_next_split_direction(sibling.id(), None);
  Ok(())
}

pub(crate) fn move_bsp_container(
  window: &Container,
  sibling: &TilingContainer,
  gaps_config: &wm_common::GapsConfig,
  state: &WmState,
) -> anyhow::Result<()> {
  let split_container = wrap_bsp_sibling(sibling, gaps_config)?;
  // Use the normal move path: it transfers focus and removes obsolete
  // source branches, including chains of single-child BSP splits.
  crate::commands::container::move_container_within_tree(
    window,
    &split_container.into(),
    1,
    state,
  )?;
  sibling
    .workspace()
    .context("No workspace.")?
    .set_next_split_direction(sibling.id(), None);
  Ok(())
}

fn wrap_bsp_sibling(
  sibling: &TilingContainer,
  gaps_config: &wm_common::GapsConfig,
) -> anyhow::Result<SplitContainer> {
  let target_parent = sibling.parent().context("No parent.")?;
  let workspace = sibling.workspace().context("No workspace.")?;
  let direction = workspace
    .next_split_direction(sibling.id())
    .unwrap_or(bsp_split_direction(sibling)?);
  let split_container =
    SplitContainer::new(direction, gaps_config.clone());

  wrap_in_split_container(
    &split_container,
    &target_parent,
    std::slice::from_ref(sibling),
  )?;

  Ok(split_container)
}

fn bsp_split_direction(
  sibling: &TilingContainer,
) -> anyhow::Result<TilingDirection> {
  let rect = sibling.to_rect()?;

  Ok(if rect.width() >= rect.height() {
    TilingDirection::Horizontal
  } else {
    TilingDirection::Vertical
  })
}

#[cfg(test)]
mod tests {
  use wm_common::{
    GapsConfig, TilingDirection, TilingMethod, WindowState,
  };
  use wm_platform::Rect;

  use super::{
    attach_bsp_container, insertion_target_for_parent,
    should_preserve_workspace_focus, target_parent_with_owner,
    WindowInsertionTarget,
  };
  use crate::{
    models::{
      Container, Monitor, TilingContainer, TilingWindow, WindowContainer,
      Workspace,
    },
    traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
  };

  #[test]
  fn bsp_insert_splits_wide_leaf_horizontally() {
    let first = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![first.clone().into()])
      .call();
    let _monitor = Monitor::mock()
      .working_area(Rect::from_xy(0, 0, 1200, 600))
      .workspaces(vec![workspace.clone()])
      .call();
    let second = TilingWindow::mock().call();

    let first_tiling: TilingContainer = first.clone().into();
    let second_container: Container = second.clone().into();

    attach_bsp_container(
      &second_container,
      &first_tiling,
      &GapsConfig::default(),
    )
    .unwrap();

    let split = workspace
      .children()
      .front()
      .unwrap()
      .as_split()
      .unwrap()
      .clone();

    assert_eq!(workspace.child_count(), 1);
    assert_eq!(split.child_count(), 2);
    assert_eq!(split.tiling_direction(), TilingDirection::Horizontal);
    assert_eq!(first.parent().unwrap().id(), split.id());
    assert_eq!(second.parent().unwrap().id(), split.id());
    assert!((first.tiling_size() - 0.5).abs() < f32::EPSILON);
    assert!((second.tiling_size() - 0.5).abs() < f32::EPSILON);
  }

  #[test]
  fn bsp_insert_splits_tall_leaf_vertically() {
    let first = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![first.clone().into()])
      .call();
    let _monitor = Monitor::mock()
      .working_area(Rect::from_xy(0, 0, 600, 1200))
      .workspaces(vec![workspace.clone()])
      .call();
    let second = TilingWindow::mock().call();

    let first_tiling: TilingContainer = first.clone().into();
    let second_container: Container = second.into();

    attach_bsp_container(
      &second_container,
      &first_tiling,
      &GapsConfig::default(),
    )
    .unwrap();

    let split = workspace
      .children()
      .front()
      .unwrap()
      .as_split()
      .unwrap()
      .clone();

    assert_eq!(split.tiling_direction(), TilingDirection::Vertical);
  }

  #[test]
  fn bsp_insert_is_used_with_explicit_workspace_parent() {
    let existing = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![existing.clone().into()])
      .call();

    let target = insertion_target_for_parent(
      &WindowState::Tiling,
      workspace.into(),
      &TilingMethod::Bsp,
    )
    .unwrap();

    assert!(matches!(
      target,
      WindowInsertionTarget::BspSplit { sibling }
        if sibling.id() == existing.id()
    ));
  }

  #[test]
  fn new_window_preserves_focus_when_target_workspace_is_not_focused() {
    let previously_focused = TilingWindow::mock().call();
    let _focused_workspace = Workspace::mock()
      .name("focused".to_string())
      .tiling_containers(vec![previously_focused.clone().into()])
      .call();
    let child = TilingWindow::mock().call();
    let _owner_workspace = Workspace::mock()
      .name("owner".to_string())
      .tiling_containers(vec![child.clone().into()])
      .call();
    let previously_focused: Container = previously_focused.into();
    let child: WindowContainer = child.into();

    assert!(should_preserve_workspace_focus(
      Some(&previously_focused),
      &child,
    ));
  }

  #[test]
  fn owner_workspace_overrides_monitor_derived_parent() {
    let monitor_workspace =
      Workspace::mock().name("monitor-derived".to_string()).call();
    let owner_workspace =
      Workspace::mock().name("owner".to_string()).call();

    let target = target_parent_with_owner(
      Some(monitor_workspace.into()),
      Some(owner_workspace.clone()),
    )
    .unwrap();

    assert_eq!(target.id(), owner_workspace.id());
  }

  #[test]
  fn owned_window_can_receive_focus_on_current_workspace() {
    let previously_focused = TilingWindow::mock().call();
    let child = TilingWindow::mock().call();
    let _workspace = Workspace::mock()
      .tiling_containers(vec![
        previously_focused.clone().into(),
        child.clone().into(),
      ])
      .call();
    let previously_focused: Container = previously_focused.into();
    let child: WindowContainer = child.into();

    assert!(!should_preserve_workspace_focus(
      Some(&previously_focused),
      &child,
    ));
  }
}
