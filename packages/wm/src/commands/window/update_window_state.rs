use anyhow::Context;
use tracing::info;
use wm_common::{TilingMethod, WindowState};

use crate::{
  commands::{
    container::{
      detach_container, move_container_within_tree, replace_container,
      resize_tiling_container, set_focused_descendant,
    },
    window::manage_window::attach_bsp_container,
  },
  models::{Container, InsertionTarget, WindowContainer},
  traits::{CommonGetters, TilingSizeGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Updates the state of a window.
///
/// Adds the window for redraw if there is a state change.
///
/// Returns the window after the state change.
pub fn update_window_state(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  if window.state() == target_state {
    return Ok(window);
  }

  info!("Updating window state: {:?}.", target_state);

  match target_state {
    WindowState::Tiling => set_tiling(&window, state, config),
    _ => set_non_tiling(window, target_state, state, config),
  }
}

/// Updates the state of a window to be `WindowState::Tiling`.
fn set_tiling(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let window = window
    .as_non_tiling_window()
    .context("Invalid window state.")?
    .clone();

  let workspace =
    window.workspace().context("Window has no workspace.")?;
  let name = workspace.config().name;
  if !config.value.general.remember_window_layout {
    state.layout_memory.temporary.clear();
    window.set_insertion_target(None);
  }
  if let Some(mut temporary) =
    state.layout_memory.temporary.get(&name).cloned()
  {
    let current =
      crate::layout_memory::WorkspaceLayout::capture(&workspace)
        .tiling_signature();
    if temporary.absent.contains(&window.id())
      && temporary.expected_signature == current
      && temporary.layout.has_unchanged_membership(state)
    {
      temporary.absent.remove(&window.id());
      state
        .layout_memory
        .temporary
        .insert(name.clone(), temporary.clone());
      let snapshot = crate::layout_memory::LayoutSnapshot {
        version: 1,
        workspaces: vec![temporary.layout.clone()],
        deferred: Vec::new(),
        temporary: Default::default(),
      };
      crate::layout_memory::restore(&snapshot, state, config)?;
      temporary.expected_signature =
        crate::layout_memory::WorkspaceLayout::capture(&workspace)
          .tiling_signature();
      if temporary.absent.is_empty() {
        state.layout_memory.temporary.remove(&name);
      } else {
        state.layout_memory.temporary.insert(name, temporary);
      }
      return state
        .window_from_native(&window.native())
        .context("Restored temporary window missing.");
    }
    state.layout_memory.temporary.remove(&name);
  }
  if workspace.is_layout_locked() {
    if let Some(layout) = workspace.locked_layout() {
      let snapshot = crate::layout_memory::LayoutSnapshot {
        version: 1,
        workspaces: vec![layout],
        deferred: Vec::new(),
        temporary: Default::default(),
      };
      crate::layout_memory::restore(&snapshot, state, config)?;
      workspace.set_layout_locked(true)?;
      return state
        .window_from_native(&window.native())
        .context("Restored locked window missing.");
    }
  }
  if let Some(target) = window.insertion_target() {
    let current =
      crate::layout_memory::WorkspaceLayout::capture(&workspace);
    if target.workspace_name == current.name
      && target.remaining_signature == current.tiling_signature()
    {
      if let Some(layout) = target
        .saved_layout
        .filter(|layout| layout.has_unchanged_membership(state))
      {
        let snapshot = crate::layout_memory::LayoutSnapshot {
          version: 1,
          workspaces: vec![layout],
          deferred: Vec::new(),
          temporary: Default::default(),
        };
        crate::layout_memory::restore(&snapshot, state, config)?;
        return state
          .window_from_native(&window.native())
          .context("Restored window missing.");
      }
    }
  }

  // Check whether insertion target is still valid.
  let insertion_target =
    window.insertion_target().filter(|insertion_target| {
      config.value.window_behavior.tiling_method != TilingMethod::Bsp
        && state
          .container_by_id(insertion_target.target_parent_id)
          .and_then(|parent| parent.workspace())
          .is_some_and(|target_workspace| {
            target_workspace.id() == workspace.id()
          })
    });

  // With BSP, a window that has no valid previous tiling position should
  // split the last focused tiling leaf instead of being inserted into the
  // parent's flat child list.
  let saved_neighbor = window.insertion_target().and_then(|target| {
    target.neighbor_ids.iter().find_map(|id| {
      state
        .container_by_id(*id)
        .filter(|neighbor| {
          neighbor.is_tiling_window()
            && neighbor
              .workspace()
              .is_some_and(|w| w.id() == workspace.id())
        })
        .and_then(|neighbor| neighbor.as_tiling_container().ok())
    })
  });
  let bsp_sibling = saved_neighbor
    .filter(|_| {
      config.value.window_behavior.tiling_method == TilingMethod::Bsp
    })
    .or_else(|| {
      bsp_retiling_sibling(
        &workspace,
        insertion_target.is_some(),
        &config.value.window_behavior.tiling_method,
      )
    });

  // Get the position in the tree to insert the new tiling window. This
  // will be the window's previous tiling position if it has one, or
  // instead beside the last focused tiling window in the workspace.
  let (target_parent, target_index) = insertion_target
    .as_ref()
    .and_then(|insertion_target| {
      Some((
        state.container_by_id(insertion_target.target_parent_id)?,
        insertion_target.target_index,
      ))
    })
    // Fallback to the last focused tiling window within the workspace.
    .or_else(|| {
      let focused_window = workspace
        .descendant_focus_order()
        .find(Container::is_tiling_window)?;

      Some((focused_window.parent()?, focused_window.index() + 1))
    })
    // Default to inserting at the end of the workspace.
    .unwrap_or((workspace.clone().into(), workspace.child_count()));

  let tiling_window = window.to_tiling(config.value.gaps.clone());

  if let Some(bsp_sibling) = &bsp_sibling {
    let was_focused = window.has_focus(None);

    detach_container(window.clone().into())?;
    attach_bsp_container(
      &tiling_window.clone().into(),
      bsp_sibling,
      &config.value.gaps,
    )?;

    if was_focused {
      set_focused_descendant(&tiling_window.clone().into(), None);
    }
  } else {
    // Replace the original window with the created tiling window.
    replace_container(
      &tiling_window.clone().into(),
      &window.parent().context("No parent.")?,
      window.index(),
    )?;

    move_container_within_tree(
      &tiling_window.clone().into(),
      &target_parent,
      target_index,
      state,
    )?;
  }

  #[allow(clippy::cast_precision_loss)]
  if bsp_sibling.is_none() {
    if let Some(insertion_target) = &insertion_target {
      let size_scale = (insertion_target.prev_sibling_count + 1) as f32
        / (tiling_window.tiling_siblings().count() + 1) as f32;

      // Scale the window's previous size based on the current number of
      // siblings. E.g. if the window was 0.5 with 1 sibling, and now has 2
      // siblings, scale to 0.5 * (2/3) to maintain proportional sizing.
      let target_size = insertion_target.prev_tiling_size * size_scale;
      resize_tiling_container(&tiling_window.clone().into(), target_size);
    }
  }

  state
    .pending_sync
    .queue_containers_to_redraw(target_parent.tiling_children())
    .queue_workspace_to_reorder(workspace);

  Ok(tiling_window.into())
}

fn bsp_retiling_sibling(
  workspace: &crate::models::Workspace,
  has_valid_previous_position: bool,
  tiling_method: &TilingMethod,
) -> Option<crate::models::TilingContainer> {
  if has_valid_previous_position || *tiling_method != TilingMethod::Bsp {
    return None;
  }

  workspace
    .descendant_focus_order()
    .find(Container::is_tiling_window)
    .and_then(|container| container.as_tiling_container().ok())
}

/// Updates the state of a window to be either `WindowState::Floating`,
/// `WindowState::Fullscreen`, or `WindowState::Minimized`.
fn set_non_tiling(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  // A window can only be updated to a minimized state if it is
  // natively minimized.
  // TODO: Consider doing the same for maximized and fullscreen states.
  if target_state == WindowState::Minimized
    && !window.native_properties().is_minimized
  {
    info!("No window state update. Minimizing window.");

    state.pending_sync.queue_minimize(window.clone());

    return Ok(window);
  }

  let workspace = window.workspace().context("No workspace.")?;

  match window {
    WindowContainer::NonTilingWindow(window) => {
      let current_state = window.state();

      // Update the window's previous state if the discriminant changes.
      // TODO: Move out handling of active drag. Can then simplify calls to
      // `set_active_drag` in `handle_window_moved_or_resized_end`.
      if !current_state.is_same_state(&target_state)
        && window.active_drag().is_none()
      {
        window.set_prev_state(current_state);
        state.pending_sync.queue_workspace_to_reorder(workspace);
      }

      window.set_state(target_state);
      state.pending_sync.queue_container_to_redraw(window.clone());

      Ok(window.into())
    }
    WindowContainer::TilingWindow(window) => {
      let parent = window.parent().context("No parent")?;
      let saved_layout =
        config.value.general.remember_window_layout.then(|| {
          crate::layout_memory::WorkspaceLayout::capture(&workspace)
        });
      if let Some(saved_layout) = saved_layout
        .as_ref()
        .filter(|_| window.active_drag().is_none())
      {
        let name = workspace.config().name;
        let signature = saved_layout.tiling_signature();
        let keep = state
          .layout_memory
          .temporary
          .get(&name)
          .is_some_and(|t| t.expected_signature == signature);
        if !keep {
          state.layout_memory.temporary.insert(
            name.clone(),
            crate::layout_memory::TemporaryLayout {
              layout: saved_layout.clone(),
              absent: std::collections::HashSet::new(),
              expected_signature: signature,
            },
          );
        }
        if let Some(temporary) =
          state.layout_memory.temporary.get_mut(&name)
        {
          temporary.absent.insert(window.id());
        }
      }

      let non_tiling_window = window.to_non_tiling(
        target_state.clone(),
        saved_layout.map(|saved_layout| InsertionTarget {
          target_parent_id: parent.id(),
          workspace_name: workspace.config().name,
          neighbor_ids: window.tiling_siblings().map(|c| c.id()).collect(),
          saved_layout: Some(saved_layout),
          remaining_signature: String::new(),
          target_index: window.index(),
          prev_tiling_size: window.tiling_size(),
          prev_sibling_count: window.tiling_siblings().count(),
        }),
      );

      // Non-tiling windows should always be direct children of the
      // workspace.
      if parent != workspace.clone().into() {
        move_container_within_tree(
          &window.clone().into(),
          &workspace.clone().into(),
          workspace.child_count(),
          state,
        )?;
      }

      replace_container(
        &non_tiling_window.clone().into(),
        &workspace.clone().into(),
        window.index(),
      )?;
      if let Some(mut target) = non_tiling_window.insertion_target() {
        target.remaining_signature =
          crate::layout_memory::WorkspaceLayout::capture(&workspace)
            .tiling_signature();
        if let Some(temporary) = state
          .layout_memory
          .temporary
          .get_mut(&workspace.config().name)
        {
          temporary.expected_signature =
            target.remaining_signature.clone();
        }
        non_tiling_window.set_insertion_target(Some(target));
      }

      state
        .pending_sync
        .queue_container_to_redraw(non_tiling_window.clone())
        .queue_containers_to_redraw(workspace.tiling_children())
        .queue_workspace_to_reorder(workspace);

      Ok(non_tiling_window.into())
    }
  }
}

#[cfg(test)]
mod tests {
  use wm_common::TilingMethod;

  use super::bsp_retiling_sibling;
  use crate::{
    models::{TilingWindow, Workspace},
    traits::CommonGetters,
  };

  #[test]
  fn bsp_retiling_splits_existing_tiling_leaf() {
    let existing = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![existing.clone().into()])
      .call();

    let sibling =
      bsp_retiling_sibling(&workspace, false, &TilingMethod::Bsp).unwrap();

    assert_eq!(sibling.id(), existing.id());
  }

  #[test]
  fn bsp_retiling_preserves_valid_previous_position() {
    let existing = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![existing.into()])
      .call();

    assert!(
      bsp_retiling_sibling(&workspace, true, &TilingMethod::Bsp).is_none()
    );
  }
}
