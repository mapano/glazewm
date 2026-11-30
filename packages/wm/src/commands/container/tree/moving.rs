use anyhow::Context;
use wm_common::{VecDequeExt, WmEvent};

use super::{
  allocate_tiling_space, check_destination,
  flatten_child_split_containers, focus_child_at, insert_child,
  removal_path, remove_path, set_focused_descendant, ChildSlot,
};
use crate::{models::Container, traits::CommonGetters, wm_state::WmState};

/// Moves a child in the tree and publishes a move event if it kept focus.
/// Across parents, its share is allocated at the destination. A
/// same-parent move changes only its spatial position.
pub fn move_container_within_tree(
  child: &Container,
  parent: &Container,
  index: usize,
  state: &WmState,
) -> anyhow::Result<()> {
  move_child(child, parent, index)?;
  if child.has_focus(None) {
    state.emit_event(WmEvent::FocusedContainerMoved {
      focused_container: child.to_dto()?,
    });
  }
  Ok(())
}

/// Checks the destination and both focus paths before relinking a child.
pub(super) fn move_child(
  child: &Container,
  parent: &Container,
  index: usize,
) -> anyhow::Result<()> {
  let source = ChildSlot::of(child)?.parent;
  let same_parent = source == *parent;
  check_destination(child, parent, same_parent.then(|| child.id()))?;
  if same_parent {
    parent
      .borrow_children_mut()
      .shift_to_index(index, child.clone());
    return Ok(());
  }

  let source_path = child.self_and_ancestors().collect::<Vec<_>>();
  let target_path = parent.self_and_ancestors().collect::<Vec<_>>();
  let (common, source_branch, target_branch) = {
    let shared = source_path
      .iter()
      .rev()
      .zip(target_path.iter().rev())
      .take_while(|(source, target)| source == target);
    let (common, _) = shared
      .last()
      .context("No common ancestor between containers.")?;
    let source_branch = source_path
      .iter()
      .find(|branch| branch.parent().as_ref() == Some(common))
      .context("No source branch at the common ancestor.")?;
    let target_branch = target_path
      .iter()
      .find(|branch| branch.parent().as_ref() == Some(common));
    (common, source_branch, target_branch)
  };
  let focus_index = ChildSlot::of(source_branch)?.focus_index;
  let was_focused =
    child == source_branch || child.has_focus(Some(source_branch.clone()));
  let target_focus_index = target_branch
    .map(ChildSlot::of)
    .transpose()?
    .map(|slot| slot.focus_index);
  let path = removal_path(child, Some(parent))?;

  remove_path(path);
  let last_focus = parent.borrow_child_focus_order().len();
  insert_child(child, parent, index, last_focus);
  allocate_tiling_space(child, parent);

  match (target_branch, target_focus_index) {
    (None, _) => focus_child_at(common, child.id(), focus_index),
    (Some(branch), Some(target_focus_index))
      if focus_index < target_focus_index =>
    {
      set_focused_descendant(child, Some(branch));
      if was_focused {
        focus_child_at(common, branch.id(), focus_index);
      }
    }
    _ => {}
  }
  for ancestor in source_path.iter().skip(1) {
    flatten_child_split_containers(ancestor)?;
  }
  Ok(())
}
