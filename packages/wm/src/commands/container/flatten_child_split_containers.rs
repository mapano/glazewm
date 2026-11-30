use super::flatten_split_container;
use crate::{
  models::Container,
  traits::{CommonGetters, TilingDirectionGetters},
};

/// Removes redundant wrappers without changing their children's geometry.
/// BSP retains binary same-axis branches; split-tree may merge them.
pub fn flatten_child_split_containers(
  parent: &Container,
) -> anyhow::Result<()> {
  let Ok(direction_parent) = parent.as_direction_container() else {
    return Ok(());
  };
  if parent.is_split() && parent.is_detached() {
    return Ok(());
  }
  let is_bsp = parent.workspace().is_some_and(|workspace| {
    workspace.tiling_method() == wm_common::TilingMethod::Bsp
  });
  loop {
    let children = parent.tiling_children().collect::<Vec<_>>();
    let mut changed = false;
    for child in &children {
      let Some(split) = child.as_split() else {
        continue;
      };
      if children.len() == 1 {
        let direction = split.tiling_direction();
        flatten_split_container(split.clone())?;
        direction_parent.set_tiling_direction(direction);
        changed = true;
        break;
      }
      if split.child_count() == 1
        || (!is_bsp
          && split.tiling_direction()
            == direction_parent.tiling_direction())
      {
        flatten_split_container(split.clone())?;
        changed = true;
        break;
      }
    }
    if !changed {
      break;
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use wm_common::{TilingDirection, TilingMethod};

  use super::*;
  use crate::{
    models::{Monitor, SplitContainer, TilingWindow, Workspace},
    traits::PositionGetters,
  };

  #[test]
  fn same_axis_wrapper_preserves_geometry() {
    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let workspace = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![split.into()])
      .call();
    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    let before = (a.to_rect().unwrap(), b.to_rect().unwrap());
    flatten_child_split_containers(&workspace.clone().into()).unwrap();
    assert_eq!(before, (a.to_rect().unwrap(), b.to_rect().unwrap()));
  }

  #[test]
  fn bsp_keeps_same_axis_binary_branches() {
    let split = SplitContainer::mock()
      .tiling_containers(vec![
        TilingWindow::mock().call().into(),
        TilingWindow::mock().call().into(),
      ])
      .call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![
        split.clone().into(),
        TilingWindow::mock().call().into(),
      ])
      .call();
    workspace.set_tiling_method(TilingMethod::Bsp);
    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    flatten_child_split_containers(&workspace.clone().into()).unwrap();
    assert_eq!(workspace.child_count(), 2);
    assert_eq!(split.child_count(), 2);
  }
}
