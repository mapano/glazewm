use anyhow::Context;

use super::flatten_split_container;
use crate::{
  models::Container,
  traits::{CommonGetters, TilingSizeGetters, MIN_TILING_SIZE},
};

/// Removes a container from the tree.
///
/// If the container is a tiling container, the siblings will be resized to
/// fill the freed up space. Will flatten empty parent split containers.
#[allow(clippy::needless_pass_by_value)]
pub fn detach_container(child_to_remove: Container) -> anyhow::Result<()> {
  // Flatten the parent split container if it'll be empty after removing
  // the child.
  if let Some(split_parent) = child_to_remove
    .parent()
    .and_then(|parent| parent.as_split().cloned())
  {
    if split_parent.child_count() == 1 {
      flatten_split_container(split_parent)?;
    }
  }

  let parent = child_to_remove.parent().context("No parent.")?;

  parent
    .borrow_children_mut()
    .retain(|c| c.id() != child_to_remove.id());

  parent
    .borrow_child_focus_order_mut()
    .retain(|id| *id != child_to_remove.id());

  *child_to_remove.borrow_parent_mut() = None;

  // Resize the siblings if it is a tiling container.
  if let Ok(child_to_remove) = child_to_remove.as_tiling_container() {
    let tiling_siblings = parent.tiling_children().collect::<Vec<_>>();

    // TODO: Share logic with `resize_tiling_container`.
    let available_size =
      tiling_siblings.iter().fold(0.0, |sum, container| {
        sum + container.tiling_size() - MIN_TILING_SIZE
      });

    // Adjust size of the siblings based on the freed up space.
    for sibling in &tiling_siblings {
      #[allow(clippy::cast_precision_loss)]
      let resize_factor = if available_size > 0.0 {
        (sibling.tiling_size() - MIN_TILING_SIZE) / available_size
      } else {
        1.0 / tiling_siblings.len() as f32
      };

      let size_delta = resize_factor * child_to_remove.tiling_size();
      sibling.set_tiling_size(sibling.tiling_size() + size_delta);
    }
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::detach_container;
  use crate::{
    models::{Container, TilingWindow, Workspace},
    traits::{CommonGetters, TilingSizeGetters, MIN_TILING_SIZE},
  };

  #[test]
  fn detaching_tiling_container_expands_min_sized_siblings_evenly() {
    let removed = TilingWindow::mock()
      .tiling_size(1.0 - (MIN_TILING_SIZE * 2.0))
      .call();
    let first_remaining =
      TilingWindow::mock().tiling_size(MIN_TILING_SIZE).call();
    let second_remaining =
      TilingWindow::mock().tiling_size(MIN_TILING_SIZE).call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![
        removed.clone().into(),
        first_remaining.clone().into(),
        second_remaining.clone().into(),
      ])
      .call();

    detach_container(Container::from(removed)).unwrap();

    assert_eq!(workspace.tiling_children().count(), 2);
    assert!(first_remaining.tiling_size().is_finite());
    assert!(second_remaining.tiling_size().is_finite());
    assert!((first_remaining.tiling_size() - 0.5).abs() < f32::EPSILON);
    assert!((second_remaining.tiling_size() - 0.5).abs() < f32::EPSILON);
  }
}
