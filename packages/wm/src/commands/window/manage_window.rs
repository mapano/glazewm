use anyhow::Context;
use tracing::info;
use wm_common::{
  try_warn, FullscreenStateConfig, TilingDirection, TilingMethod,
  WindowRuleEvent, WindowState, WmEvent,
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
  let Some(native_properties) =
    check_is_manageable(&native_window).unwrap_or(None)
  else {
    return Ok(());
  };

  // Create the window instance. This may fail if the window handle has
  // already been destroyed.
  let window = try_warn!(create_window(
    native_window,
    native_properties,
    target_parent,
    state,
    config
  ));

  let target_workspace = window.workspace().context("No workspace.")?;
  let displayed_workspace = window
    .monitor()
    .and_then(|monitor| monitor.displayed_workspace());

  // Set the newly added window as focus descendant. This means the window
  // rules will be run as if the window is focused.
  set_focused_descendant(&window.clone().into(), None);

  if let Some(displayed_workspace) = displayed_workspace {
    if displayed_workspace.id() != target_workspace.id() {
      state
        .pending_sync
        .queue_workspace_transition(
          displayed_workspace.clone(),
          target_workspace.clone(),
        )
        .queue_container_to_redraw(displayed_workspace)
        .queue_container_to_redraw(target_workspace.clone());
    }
  }

  // Window might be detached if `ignore` command has been invoked.
  let updated_window = run_window_rules(
    window.clone(),
    &WindowRuleEvent::Manage,
    state,
    config,
  )?;

  if let Some(window) = updated_window {
    info!("New window managed: {window}");

    state.emit_event(WmEvent::WindowManaged {
      managed_window: window.to_dto()?,
    });

    // OS focus should be set to the newly added window in case it's not
    // already focused.
    state.pending_sync.queue_focus_change();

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

fn create_window(
  native_window: NativeWindow,
  native_properties: NativeWindowProperties,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let nearest_monitor = state
    .nearest_monitor(&native_window)
    .context("No nearest monitor.")?;

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No nearest workspace.")?;

  let gaps_config = config.value.gaps.clone();
  let borderless_fullscreen_workspace =
    borderless_fullscreen_workspace_name(
      &native_properties,
      &nearest_workspace,
      config,
    )?;
  let mut window_state =
    window_state_to_create(&native_properties, &nearest_monitor, config)?;
  if borderless_fullscreen_workspace.is_some() {
    window_state = force_unmaximized_fullscreen(window_state, config);
  }
  let initial_workspace =
    if let Some(workspace_name) = borderless_fullscreen_workspace {
      Some(workspace_from_name(&workspace_name, state, config)?)
    } else if target_parent.is_none() {
      initial_workspace_from_rules(&native_properties, state, config)?
    } else {
      None
    };

  // Attach the new window as the first child of the target parent (if
  // provided), otherwise, insert it using the configured tiling method.
  let insertion_target = if let (Some(parent), None) =
    (target_parent, initial_workspace.clone())
  {
    WindowInsertionTarget::AtIndex {
      target_parent: parent,
      target_index: 0,
    }
  } else {
    insertion_target(&window_state, state, config, initial_workspace)?
  };

  let target_workspace = insertion_target.target_workspace()?;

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

  Ok(Some(workspace_from_name(&workspace_name, state, config)?))
}

fn workspace_from_name(
  workspace_name: &str,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<Workspace> {
  if state.workspace_by_name(workspace_name).is_none() {
    activate_workspace(Some(workspace_name), None, state, config)?;
  }

  state.workspace_by_name(workspace_name).with_context(|| {
    format!("Workspace '{workspace_name}' was not activated.")
  })
}

fn borderless_fullscreen_workspace_name(
  native_properties: &NativeWindowProperties,
  nearest_workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<Option<String>> {
  let Some(workspace_name) =
    &config.value.window_behavior.borderless_fullscreen_workspace
  else {
    return Ok(None);
  };

  // Native maximized windows are already handled as regular fullscreen.
  if native_properties.is_maximized {
    return Ok(None);
  }

  // Match the same geometry heuristic used when initially classifying
  // windows as fullscreen.
  let is_borderless_fullscreen = native_properties
    .frame
    .inset(1)
    .contains_rect(&nearest_workspace.max_workspace_rect()?);

  Ok(is_borderless_fullscreen.then(|| workspace_name.clone()))
}

fn force_unmaximized_fullscreen(
  window_state: WindowState,
  config: &UserConfig,
) -> WindowState {
  let fullscreen_state = match window_state {
    WindowState::Fullscreen(fullscreen_state) => fullscreen_state,
    _ => config
      .value
      .window_behavior
      .state_defaults
      .fullscreen
      .clone(),
  };

  WindowState::Fullscreen(FullscreenStateConfig {
    maximized: false,
    ..fullscreen_state
  })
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

fn attach_bsp_container(
  window: &Container,
  sibling: &TilingContainer,
  gaps_config: &wm_common::GapsConfig,
) -> anyhow::Result<()> {
  let target_parent = sibling.parent().context("No parent.")?;
  let split_container = SplitContainer::new(
    bsp_split_direction(sibling)?,
    gaps_config.clone(),
  );

  wrap_in_split_container(
    &split_container,
    &target_parent,
    &[sibling.clone()],
  )?;

  attach_container(window, &split_container.into(), None)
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
    FullscreenStateConfig, GapsConfig, TilingDirection, WindowState,
  };
  use wm_platform::Rect;

  use super::{
    attach_bsp_container, borderless_fullscreen_workspace_name,
    force_unmaximized_fullscreen,
  };
  use crate::{
    models::{
      Container, Monitor, NativeWindowProperties, TilingContainer,
      TilingWindow, Workspace,
    },
    traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
    user_config::UserConfig,
  };

  fn config_with_borderless_fullscreen_workspace() -> UserConfig {
    let path = std::env::temp_dir().join(format!(
      "glazewm-borderless-fullscreen-test-{}-{}.yaml",
      std::process::id(),
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
    ));

    std::fs::write(
      &path,
      r#"
window_behavior:
  borderless_fullscreen_workspace: 'games'
workspaces:
  - name: '1'
  - name: 'games'
"#,
    )
    .unwrap();

    let config = UserConfig::new(Some(path.clone())).unwrap();
    std::fs::remove_file(path).unwrap();
    config
  }

  fn workspace_with_rect(rect: Rect) -> Workspace {
    let workspace = Workspace::mock().call();
    let _monitor = Monitor::mock()
      .bounds(rect.clone())
      .working_area(rect)
      .workspaces(vec![workspace.clone()])
      .call();

    workspace
  }

  #[test]
  fn detects_borderless_fullscreen_workspace_for_oversized_window() {
    let config = config_with_borderless_fullscreen_workspace();
    let workspace = workspace_with_rect(Rect::from_xy(0, 0, 1200, 800));
    let native_properties = NativeWindowProperties::mock()
      .frame(Rect::from_xy(-2, -2, 1204, 804))
      .call();

    let target_workspace = borderless_fullscreen_workspace_name(
      &native_properties,
      &workspace,
      &config,
    )
    .unwrap();

    assert_eq!(target_workspace, Some("games".to_string()));
  }

  #[test]
  fn ignores_native_maximized_window_for_borderless_workspace() {
    let config = config_with_borderless_fullscreen_workspace();
    let workspace = workspace_with_rect(Rect::from_xy(0, 0, 1200, 800));
    let native_properties = NativeWindowProperties::mock()
      .frame(Rect::from_xy(-2, -2, 1204, 804))
      .is_maximized(true)
      .call();

    let target_workspace = borderless_fullscreen_workspace_name(
      &native_properties,
      &workspace,
      &config,
    )
    .unwrap();

    assert_eq!(target_workspace, None);
  }

  #[test]
  fn borderless_workspace_forces_unmaximized_fullscreen() {
    let config = config_with_borderless_fullscreen_workspace();
    let window_state = force_unmaximized_fullscreen(
      WindowState::Fullscreen(
        config
          .value
          .window_behavior
          .state_defaults
          .fullscreen
          .clone(),
      ),
      &config,
    );

    assert_eq!(
      window_state,
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: false,
        shown_on_top: false,
      })
    );
  }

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
}
