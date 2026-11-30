//! Structural edits for the container tree.

use std::collections::{HashSet, VecDeque};

use anyhow::{ensure, Context};
use uuid::Uuid;
use wm_common::{TilingMethod, VecDequeExt};

use crate::{
  models::{Container, SplitContainer, TilingContainer},
  traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
};

mod moving;
mod sizing;
#[cfg(test)]
mod tests;

pub use moving::move_container_within_tree;
pub use sizing::resize_tiling_container;
use sizing::{allocate_tiling_space, redistribute_tiling_space};

/// The two positions occupied by a child in its parent.
struct ChildSlot {
  parent: Container,
  index: usize,
  focus_index: usize,
}

impl ChildSlot {
  /// Checks both lists before an edit and returns the child's positions.
  fn of(child: &Container) -> anyhow::Result<Self> {
    let parent = child.parent().context("No parent.")?;
    let index = parent
      .borrow_children()
      .iter()
      .position(|node| node == child)
      .context("Child is missing from its parent.")?;
    let focus_index = parent
      .borrow_child_focus_order()
      .iter()
      .position(|&id| id == child.id())
      .context("Child is missing from its parent's focus order.")?;
    Ok(Self {
      parent,
      index,
      focus_index,
    })
  }

  /// Removes the checked slot and clears the child's parent link.
  fn unlink(self, child: &Container) {
    self.parent.borrow_children_mut().remove(self.index);
    self
      .parent
      .borrow_child_focus_order_mut()
      .remove(self.focus_index);
    *child.borrow_parent_mut() = None;
  }
}

/// Whether a node of this kind can be a direct child of the parent.
pub fn can_parent(parent: &Container, child: &Container) -> bool {
  match parent {
    Container::Root(_) => child.is_monitor(),
    Container::Monitor(_) => child.is_workspace(),
    Container::Workspace(_) => {
      child.is_split()
        || child.is_tiling_window()
        || child.is_non_tiling_window()
    }
    Container::Split(_) => child.is_split() || child.is_tiling_window(),
    _ => false,
  }
}

/// Checks a destination before making changes to either parent.
fn check_destination(
  child: &Container,
  parent: &Container,
  replacing: Option<Uuid>,
) -> anyhow::Result<()> {
  ensure!(
    can_parent(parent, child),
    "Invalid parent kind for {}",
    child.id()
  );
  ensure!(
    !parent.self_and_ancestors().any(|node| node == *child),
    "Cannot put a container into itself or its descendant."
  );
  ensure!(
    replacing == Some(child.id())
      || parent.child_by_id(&child.id()).is_none(),
    "Destination already has a child with this ID."
  );
  Ok(())
}

/// Links a child to a checked destination. Neither index needs to be in
/// bounds.
fn insert_child(
  child: &Container,
  parent: &Container,
  index: usize,
  focus_index: usize,
) {
  let index = index.min(parent.child_count());
  let focus_index =
    focus_index.min(parent.borrow_child_focus_order().len());
  parent.borrow_children_mut().insert(index, child.clone());
  parent
    .borrow_child_focus_order_mut()
    .insert(focus_index, child.id());
  *child.borrow_parent_mut() = Some(parent.clone());
}

/// Attaches a detached child and allocates its share of the tiling space.
pub fn attach_container(
  child: &Container,
  target_parent: &Container,
  target_index: Option<usize>,
) -> anyhow::Result<()> {
  ensure!(child.is_detached(), "Container is already attached.");
  check_destination(child, target_parent, None)?;
  let focus_index = target_parent.borrow_child_focus_order().len();
  insert_child(
    child,
    target_parent,
    target_index.unwrap_or(target_parent.child_count()),
    focus_index,
  );
  allocate_tiling_space(child, target_parent);
  Ok(())
}

/// Attaches a saved child at the end, retaining its saved tiling share.
/// The caller normalizes the group after rebuilding it.
pub fn attach_container_with_saved_size(
  child: &Container,
  parent: &Container,
) -> anyhow::Result<()> {
  ensure!(child.is_detached(), "Container is already attached.");
  check_destination(child, parent, None)?;
  let end = parent.child_count();
  insert_child(child, parent, end, end);
  Ok(())
}

/// Checks which empty split ancestors will disappear when removing a
/// child. A move can keep its destination if it is one of those ancestors.
fn removal_path(
  child: &Container,
  keep: Option<&Container>,
) -> anyhow::Result<Vec<(Container, ChildSlot)>> {
  let mut path = Vec::new();
  let mut node = child.clone();
  loop {
    let slot = ChildSlot::of(&node)?;
    let parent = slot.parent.clone();
    path.push((node, slot));
    if !parent.is_split()
      || parent.child_count() != 1
      || parent.is_detached()
      || keep == Some(&parent)
    {
      return Ok(path);
    }
    node = parent;
  }
}

/// Removes checked slots and gives the outermost removed share to the
/// surviving sibling group.
fn remove_path(path: Vec<(Container, ChildSlot)>) {
  if let Some((outermost, _)) = path.last() {
    if let Ok(tiling) = outermost.as_tiling_container() {
      let siblings = tiling.tiling_siblings().collect::<Vec<_>>();
      redistribute_tiling_space(&siblings, tiling.tiling_size());
    }
  }
  for (node, slot) in path {
    slot.unlink(&node);
  }
}

/// Detaches a child and removes any split ancestors left empty by it.
#[allow(clippy::needless_pass_by_value)]
pub fn detach_container(child: Container) -> anyhow::Result<()> {
  remove_path(removal_path(&child, None)?);
  Ok(())
}

/// Replaces a child in place, keeping its focus position and, if both
/// children are tiling, its exact share of the available space.
pub fn replace_container(
  replacement: &Container,
  parent: &Container,
  index: usize,
) -> anyhow::Result<()> {
  ensure!(
    replacement.is_detached(),
    "Replacement is already attached."
  );
  let original = parent
    .borrow_children()
    .get(index)
    .cloned()
    .with_context(|| format!("No container at index {index}."))?;
  let slot = ChildSlot::of(&original)?;
  ensure!(slot.parent == *parent, "Child has a different parent.");
  check_destination(replacement, parent, Some(original.id()))?;

  parent.borrow_children_mut()[slot.index] = replacement.clone();
  parent.borrow_child_focus_order_mut()[slot.focus_index] =
    replacement.id();
  *original.borrow_parent_mut() = None;
  *replacement.borrow_parent_mut() = Some(parent.clone());

  match (
    original.as_tiling_container(),
    replacement.as_tiling_container(),
  ) {
    (Ok(original), Ok(new)) => new.set_tiling_size(original.tiling_size()),
    (Ok(original), Err(_)) => {
      let siblings = parent.tiling_children().collect::<Vec<_>>();
      redistribute_tiling_space(&siblings, original.tiling_size());
    }
    (Err(_), Ok(_)) => allocate_tiling_space(replacement, parent),
    (Err(_), Err(_)) => {}
  }
  Ok(())
}

/// Promotes a split's children into its slot, preserving their relative
/// position, focus order, and share of the split's geometry.
#[allow(clippy::needless_pass_by_value)]
pub fn flatten_split_container(
  split: SplitContainer,
) -> anyhow::Result<()> {
  let node = split.as_container();
  if !split.has_children() {
    return detach_container(node);
  }
  let slot = ChildSlot::of(&node)?;
  let children = split.children();
  let focus_order = split.borrow_child_focus_order().clone();
  slot.parent.borrow_children_mut().remove(slot.index);
  slot
    .parent
    .borrow_child_focus_order_mut()
    .remove(slot.focus_index);
  *split.borrow_parent_mut() = None;
  split.borrow_children_mut().clear();
  split.borrow_child_focus_order_mut().clear();
  let size = split.tiling_size();
  // Insert in reverse so each element can use the original slot index.
  for child in children.into_iter().rev() {
    if let Ok(tiling) = child.as_tiling_container() {
      tiling.set_tiling_size(size * tiling.tiling_size());
    }
    *child.borrow_parent_mut() = Some(slot.parent.clone());
    slot.parent.borrow_children_mut().insert(slot.index, child);
  }
  for id in focus_order.into_iter().rev() {
    slot
      .parent
      .borrow_child_focus_order_mut()
      .insert(slot.focus_index, id);
  }
  Ok(())
}

/// Flattens redundant children while preserving binary BSP branches and
/// slots in locked workspaces.
pub fn flatten_child_split_containers(
  parent: &Container,
) -> anyhow::Result<()> {
  let Ok(direction_parent) = parent.as_direction_container() else {
    return Ok(());
  };
  let workspace = parent.workspace();
  if (parent.is_split() && parent.is_detached())
    || workspace
      .as_ref()
      .is_some_and(crate::models::Workspace::is_layout_locked)
  {
    return Ok(());
  }
  let is_bsp =
    workspace.is_some_and(|w| w.tiling_method() == TilingMethod::Bsp);
  loop {
    let children = parent.tiling_children().collect::<Vec<_>>();
    let single = children.len() == 1;
    let redundant = children
      .iter()
      .filter_map(TilingContainer::as_split)
      .find(|split| {
        single
          || split.child_count() <= 1
          || (!is_bsp
            && split.tiling_direction()
              == direction_parent.tiling_direction())
      });
    let Some(split) = redundant else {
      return Ok(());
    };
    let direction = split.tiling_direction();
    flatten_split_container(split.clone())?;
    if single {
      direction_parent.set_tiling_direction(direction);
    }
    if parent.is_split() && parent.is_detached() {
      return Ok(());
    }
  }
}

/// Wraps distinct direct children in a new split using their existing
/// focus and proportions. Children are placed in the requested order.
pub fn wrap_in_split_container(
  split: &SplitContainer,
  parent: &Container,
  children: &[TilingContainer],
) -> anyhow::Result<()> {
  ensure!(
    split.is_detached() && !split.has_children(),
    "Expected a detached, empty split."
  );
  ensure!(!children.is_empty(), "Cannot wrap an empty selection.");
  check_destination(&split.as_container(), parent, None)?;

  let mut ids = HashSet::with_capacity(children.len());
  let (mut index, mut focus_index) = (usize::MAX, usize::MAX);
  let mut size = 0.0;
  for child in children {
    let slot = ChildSlot::of(&child.as_container())?;
    ensure!(
      slot.parent == *parent && ids.insert(child.id()),
      "Split children must be distinct direct children of the target parent."
    );
    index = index.min(slot.index);
    focus_index = focus_index.min(slot.focus_index);
    size += child.tiling_size();
  }
  ensure!(
    size.is_finite() && size > 0.0,
    "Invalid combined tiling size."
  );

  let focus_order = parent
    .borrow_child_focus_order()
    .iter()
    .copied()
    .filter(|id| ids.contains(id))
    .collect::<VecDeque<_>>();
  parent
    .borrow_children_mut()
    .retain(|child| !ids.contains(&child.id()));
  parent
    .borrow_child_focus_order_mut()
    .retain(|id| !ids.contains(id));
  let split_node = split.as_container();
  insert_child(&split_node, parent, index, focus_index);
  split.set_tiling_size(size);
  for child in children {
    *child.borrow_parent_mut() = Some(split_node.clone());
    split.borrow_children_mut().push_back(child.as_container());
    child.set_tiling_size(child.tiling_size() / size);
  }
  *split.borrow_child_focus_order_mut() = focus_order;
  Ok(())
}

/// Exchanges two tiling leaves, keeping the geometry of each slot.
pub fn swap(first: &Container, second: &Container) -> anyhow::Result<()> {
  ensure!(
    first.is_tiling_window() && second.is_tiling_window(),
    "Swap requires two tiling windows."
  );
  if first == second {
    return Ok(());
  }
  check_unlocked(first, second)?;
  let a = ChildSlot::of(first)?;
  let b = ChildSlot::of(second)?;
  let first_window = first.as_tiling_container()?;
  let second_window = second.as_tiling_container()?;
  let (a_size, b_size) =
    (first_window.tiling_size(), second_window.tiling_size());

  a.parent.borrow_children_mut()[a.index] = second.clone();
  b.parent.borrow_children_mut()[b.index] = first.clone();
  if a.parent != b.parent {
    a.parent.borrow_child_focus_order_mut()[a.focus_index] = second.id();
    b.parent.borrow_child_focus_order_mut()[b.focus_index] = first.id();
    *first.borrow_parent_mut() = Some(b.parent);
    *second.borrow_parent_mut() = Some(a.parent);
  }
  first_window.set_tiling_size(b_size);
  second_window.set_tiling_size(a_size);
  Ok(())
}

/// Rejects user-driven tiling geometry changes involving locked
/// workspaces.
fn check_unlocked(
  first: &Container,
  second: &Container,
) -> anyhow::Result<()> {
  ensure!(
    [first, second].into_iter().all(|node| {
      !node
        .workspace()
        .is_some_and(|workspace| workspace.is_layout_locked())
    }),
    "Workspace layout is locked."
  );
  Ok(())
}

/// Applies a new spatial order without changing focus or parent links.
pub fn reorder_children(
  parent: &Container,
  ordered: VecDeque<Container>,
) -> anyhow::Result<()> {
  let current = parent.borrow_children();
  let ids = |children: &VecDeque<Container>| {
    children
      .iter()
      .map(CommonGetters::id)
      .collect::<HashSet<_>>()
  };
  let current_ids = ids(&current);
  ensure!(
    ordered.len() == current.len()
      && current_ids.len() == ordered.len()
      && ids(&ordered) == current_ids
      && ordered
        .iter()
        .all(|child| child.parent().as_ref() == Some(parent)),
    "New order must contain the parent's direct children exactly once."
  );
  drop(current);
  *parent.borrow_children_mut() = ordered;
  Ok(())
}

/// Changes the focus position of an existing direct child.
fn focus_child_at(parent: &Container, id: Uuid, index: usize) {
  parent
    .borrow_child_focus_order_mut()
    .shift_to_index(index, id);
}

/// Changes the focus path up to and including the specified ancestor.
pub fn set_focused_descendant(
  focused_descendant: &Container,
  end_ancestor: Option<&Container>,
) {
  let mut child = focused_descendant.clone();
  while let Some(parent) = child.parent() {
    focus_child_at(&parent, child.id(), 0);
    if end_ancestor == Some(&child) {
      break;
    }
    child = parent;
  }
}

/// Removes all links below a node, leaving its own parent link in place.
/// Layout restoration uses this to reuse live leaves at their saved
/// positions.
pub fn clear_descendants(parent: &Container) {
  let mut visited = HashSet::from([parent.id()]);
  let mut pending = clear_children(parent);
  while let Some(node) = pending.pop_front() {
    *node.borrow_parent_mut() = None;
    if visited.insert(node.id()) {
      pending.extend(clear_children(&node));
    }
  }
}

/// Takes a node's child lists. The caller clears the children's parent
/// links.
fn clear_children(parent: &Container) -> VecDeque<Container> {
  parent.borrow_child_focus_order_mut().clear();
  std::mem::take(&mut *parent.borrow_children_mut())
}

/// Removes unused splits after rebuilding a saved layout.
pub fn prune_empty_splits(parent: &Container) -> anyhow::Result<()> {
  if parent
    .workspace()
    .is_some_and(|workspace| workspace.is_layout_locked())
  {
    return Ok(());
  }
  for child in parent.children() {
    if child.is_split() {
      prune_empty_splits(&child)?;
      if !child.has_children() {
        ChildSlot::of(&child)?.unlink(&child);
      }
    }
  }
  normalize_tiling_sizes(parent);
  Ok(())
}

/// Normalizes the saved shares after unavailable children have been
/// skipped.
pub fn normalize_tiling_sizes(parent: &Container) {
  let tiling = parent.tiling_children().collect::<Vec<_>>();
  let total = tiling
    .iter()
    .map(TilingSizeGetters::tiling_size)
    .sum::<f32>();
  for child in tiling {
    child.set_tiling_size(child.tiling_size() / total);
  }
}
