use anyhow::Context;
use wm_common::{WindowState, WmEvent};

use crate::{
  commands::container::{
    detach_container, flatten_child_split_containers,
    set_focused_descendant,
  },
  models::WindowContainer,
  pending_sync::ReleasedWindow,
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn release_window(
  window: WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let restore_frame = if config.hide_method_for(&window)
    == wm_common::HideMethod::PlaceInCorner
    && matches!(
      window.display_state(),
      wm_common::DisplayState::Hiding | wm_common::DisplayState::Hidden
    )
    && !window.app_hidden()
  {
    Some(window.to_rect()?)
  } else {
    None
  };
  unmanage_window(window.clone(), state)?;
  // Keep the OS foreground on the released window when the user has
  // dragged it away. The model still publishes its own focus change.
  state.pending_sync.acknowledge_focus();
  state.is_focus_synced = false;
  state.pending_sync.released_windows.push(ReleasedWindow {
    window,
    restore_frame,
  });
  Ok(())
}

#[allow(clippy::needless_pass_by_value)]
pub fn unmanage_window(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let workspace = window.workspace().context("No workspace.")?;
  workspace.set_next_split_direction(window.id(), None);
  // Collect every ancestor before detaching mutates the parent chain.
  // BSP layouts can be arbitrarily deep.
  let ancestors = window.ancestors().collect::<Vec<_>>();

  // Get container to switch focus to after the window has been removed.
  let focus_target = state.focus_target_after_removal(&window.clone());

  detach_container(window.clone().into())?;
  state
    .layout_memory
    .sync_tasks
    .failures
    .retain(|(id, _), _| *id != window.id());
  state.pending_sync.acknowledge_minimize(window.id());

  flatten_redundant_ancestors(&ancestors)?;

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });

  // Reassign focus to suitable target.
  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change();
    state.unmanaged_or_minimized_timestamp =
      Some(std::time::Instant::now());
  }

  // Sibling containers need to be redrawn if the window was tiling.
  if window.state() == WindowState::Tiling {
    // Flattening can change geometry at every level of a deep BSP tree,
    // so redraw the complete workspace rather than only the nearest
    // surviving ancestor.
    state.pending_sync.queue_container_to_redraw(workspace);
  }

  Ok(())
}

/// Flattens redundant split containers from the deepest ancestor upwards.
///
/// Processing nearest-to-farthest lets each simplification propagate into
/// its parent before that parent is inspected.
fn flatten_redundant_ancestors(
  ancestors: &[crate::models::Container],
) -> anyhow::Result<()> {
  for ancestor in ancestors {
    flatten_child_split_containers(ancestor)?;
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use wm_common::TilingDirection;

  use super::flatten_redundant_ancestors;
  use crate::{
    commands::container::detach_container,
    models::{SplitContainer, TilingWindow, Workspace},
    traits::{CommonGetters, TilingSizeGetters},
  };

  #[test]
  fn closing_window_flattens_deep_bsp_tree_to_workspace() {
    let removed = TilingWindow::mock().tiling_size(0.5).call();
    let retained = TilingWindow::mock().tiling_size(0.5).call();
    let leaf_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![
        removed.clone().into(),
        retained.clone().into(),
      ])
      .call();
    let middle_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![leaf_split.into()])
      .call();
    let upper_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![middle_split.into()])
      .call();
    let top_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![upper_split.into()])
      .call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![top_split.into()])
      .call();
    let ancestors = removed.ancestors().collect::<Vec<_>>();

    detach_container(removed.into()).unwrap();
    flatten_redundant_ancestors(&ancestors).unwrap();

    let children = workspace.children();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id(), retained.id());
    assert!((retained.tiling_size() - 1.0).abs() < f32::EPSILON);
  }
}
