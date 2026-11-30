use uuid::Uuid;
use wm_common::{GapsConfig, TilingDirection, TilingMethod, WindowState};

use super::{moving::move_child, *};
use crate::{
  layout,
  models::{Monitor, TilingWindow, Workspace},
  traits::PositionGetters,
};

fn order(parent: &impl CommonGetters) -> Vec<Uuid> {
  parent
    .borrow_children()
    .iter()
    .map(CommonGetters::id)
    .collect()
}

fn focus(parent: &impl CommonGetters) -> Vec<Uuid> {
  parent.borrow_child_focus_order().iter().copied().collect()
}

fn assert_share(child: &impl TilingSizeGetters, expected: f32) {
  assert!((child.tiling_size() - expected).abs() < 0.000_001);
}

#[test]
fn replacement_of_only_child_preserves_attached_split_and_logical_id(
) -> anyhow::Result<()> {
  let original = TilingWindow::mock().call();
  let split = SplitContainer::mock()
    .tiling_containers(vec![original.clone().into()])
    .call();
  let neighbor = TilingWindow::mock().call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![neighbor.clone().into(), split.clone().into()])
    .call();
  let _monitor =
    Monitor::mock().workspaces(vec![workspace.clone()]).call();
  let parent = split.as_container();
  resize_tiling_container(&split.clone().into(), 0.3);
  set_focused_descendant(&original.as_container(), None);
  let rect = original.to_rect()?;
  let replacement = original
    .to_non_tiling(WindowState::Minimized, None)
    .to_tiling(GapsConfig::default());

  replace_container(&replacement.as_container(), &parent, 0)?;

  assert_eq!(order(&workspace), vec![neighbor.id(), split.id()]);
  assert_eq!(focus(&workspace), vec![split.id(), neighbor.id()]);
  assert_eq!(order(&split), vec![replacement.id()]);
  assert_eq!(focus(&split), vec![original.id()]);
  assert!(original.is_detached());
  assert_eq!(
    replacement.parent().as_ref().map(CommonGetters::id),
    Some(parent.id())
  );
  assert_share(&replacement, 1.0);
  assert_share(&split, 0.3);
  assert_share(&neighbor, 0.7);
  assert_eq!(replacement.to_rect()?, rect);
  layout::validate(&workspace.into())
}

#[test]
fn removing_last_leaf_prunes_the_entire_empty_chain() -> anyhow::Result<()>
{
  let leaf = TilingWindow::mock().call();
  let inner = SplitContainer::mock()
    .tiling_containers(vec![leaf.clone().into()])
    .call();
  let outer = SplitContainer::mock()
    .tiling_containers(vec![inner.clone().into()])
    .call();
  let survivor = TilingWindow::mock().call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![outer.clone().into(), survivor.clone().into()])
    .call();

  detach_container(leaf.as_container())?;

  assert!(
    leaf.is_detached() && inner.is_detached() && outer.is_detached()
  );
  assert!(!inner.has_children() && !outer.has_children());
  assert_eq!(order(&workspace), vec![survivor.id()]);
  assert_eq!(focus(&workspace), vec![survivor.id()]);
  assert_share(&survivor, 1.0);
  layout::validate(&workspace.into())
}

#[test]
fn large_flat_group_supports_attach_resize_move_and_detach(
) -> anyhow::Result<()> {
  let workspace = Workspace::mock().call();
  let parent = workspace.as_container();
  let leaves = (0..130)
    .map(|_| TilingWindow::mock().call())
    .collect::<Vec<_>>();
  for leaf in &leaves {
    attach_container(&leaf.as_container(), &parent, None)?;
  }
  layout::validate(&parent)?;
  let first = leaves[0].as_container();
  resize_tiling_container(&leaves[0].clone().into(), 0.95);
  layout::validate(&parent)?;
  assert!(leaves[0].tiling_size() > leaves[1].tiling_size());
  let before = leaves[0].tiling_size().to_bits();
  let before_focus = focus(&workspace);

  move_child(&first, &parent, usize::MAX)?;

  assert_eq!(order(&workspace).last(), Some(&first.id()));
  assert_eq!(focus(&workspace), before_focus);
  assert_eq!(leaves[0].tiling_size().to_bits(), before);
  for leaf in &leaves[..40] {
    detach_container(leaf.as_container())?;
    layout::validate(&parent)?;
  }
  assert_eq!(workspace.child_count(), 90);
  Ok(())
}

#[test]
fn locked_workspace_rejects_swap_and_keeps_reserved_split(
) -> anyhow::Result<()> {
  let a = TilingWindow::mock().call();
  let b = TilingWindow::mock().call();
  let reservation = SplitContainer::mock().call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![
      a.clone().into(),
      reservation.clone().into(),
      b.clone().into(),
    ])
    .call();
  let _monitor =
    Monitor::mock().workspaces(vec![workspace.clone()]).call();
  workspace.set_layout_locked(true)?;
  let parent = workspace.as_container();
  let before = (order(&workspace), focus(&workspace), b.to_rect()?);

  assert!(swap(&a.as_container(), &b.as_container()).is_err());
  detach_container(a.as_container())?;
  flatten_child_split_containers(&parent)?;
  prune_empty_splits(&parent)?;

  assert_eq!(order(&workspace), before.0[1..]);
  assert_eq!(focus(&workspace), before.1[1..]);
  assert_eq!(
    reservation.parent().as_ref().map(CommonGetters::id),
    Some(parent.id())
  );
  assert_eq!(b.to_rect()?, before.2);
  layout::validate(&parent)?;
  workspace.set_layout_locked(false)?;
  assert!(reservation.is_detached());
  assert_share(&b, 1.0);
  layout::validate(&parent)
}

#[test]
fn nested_bsp_move_keeps_binary_branches_and_transfers_focus(
) -> anyhow::Result<()> {
  let a = TilingWindow::mock().call();
  let b = TilingWindow::mock().call();
  let c = TilingWindow::mock().call();
  let d = TilingWindow::mock().call();
  let source = SplitContainer::mock()
    .tiling_containers(vec![a.clone().into(), b.clone().into()])
    .call();
  let target = SplitContainer::mock()
    .tiling_containers(vec![c.clone().into(), d.clone().into()])
    .call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![source.clone().into(), target.clone().into()])
    .call();
  workspace.set_tiling_method(TilingMethod::Bsp);
  let wrapped = SplitContainer::mock().call();
  set_focused_descendant(&a.as_container(), None);
  wrap_in_split_container(
    &wrapped,
    &target.as_container(),
    &[c.clone().into()],
  )?;

  move_child(&a.as_container(), &wrapped.as_container(), 1)?;

  assert_eq!(order(&workspace), vec![b.id(), target.id()]);
  assert_eq!(order(&target), vec![wrapped.id(), d.id()]);
  assert_eq!(order(&wrapped), vec![c.id(), a.id()]);
  assert_eq!(focus(&workspace), vec![target.id(), b.id()]);
  assert_eq!(focus(&wrapped), vec![a.id(), c.id()]);
  assert!(source.is_detached());
  layout::validate(&workspace.into())
}

#[test]
fn move_into_ancestor_survives_removal_of_empty_inner_split(
) -> anyhow::Result<()> {
  let leaf = TilingWindow::mock().call();
  let inner = SplitContainer::mock()
    .tiling_containers(vec![leaf.clone().into()])
    .call();
  let outer = SplitContainer::mock()
    .tiling_direction(TilingDirection::Vertical)
    .tiling_containers(vec![inner.clone().into()])
    .call();
  let neighbor = TilingWindow::mock().call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![outer.clone().into(), neighbor.clone().into()])
    .call();

  move_child(&leaf.as_container(), &outer.as_container(), 0)?;

  assert!(inner.is_detached() && outer.is_detached());
  assert_eq!(order(&workspace), vec![leaf.id(), neighbor.id()]);
  assert_eq!(focus(&workspace), vec![leaf.id(), neighbor.id()]);
  layout::validate(&workspace.into())
}

#[test]
fn invalid_destinations_leave_links_focus_and_shares_unchanged(
) -> anyhow::Result<()> {
  let leaf = TilingWindow::mock().call();
  let split = SplitContainer::mock()
    .tiling_containers(vec![leaf.clone().into()])
    .call();
  let neighbor = TilingWindow::mock().call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![split.clone().into(), neighbor.clone().into()])
    .call();
  let detached = Workspace::mock().call().as_container();
  let monitor = Monitor::mock().workspaces(vec![workspace.clone()]).call();
  let root = monitor.as_container();
  let parent = workspace.as_container();
  let split_node = split.as_container();
  let leaf_node = leaf.as_container();
  let initial_sizes = [
    leaf.tiling_size().to_bits(),
    split.tiling_size().to_bits(),
    neighbor.tiling_size().to_bits(),
  ];

  // The monitor is in the same tree, but cannot contain a tiling window.
  for target in [&root, &detached, &leaf_node] {
    assert!(move_child(&leaf_node, target, 0).is_err());
  }
  // This destination can contain a split, but is the container itself.
  assert!(move_child(&split_node, &split_node, 0).is_err());
  let floating = leaf.to_non_tiling(WindowState::Minimized, None);
  assert!(
    replace_container(&floating.as_container(), &split_node, 0).is_err()
  );
  assert!(
    attach_container(&floating.as_container(), &split_node, None).is_err()
  );

  assert!(floating.is_detached());
  assert_eq!(order(&workspace), vec![split.id(), neighbor.id()]);
  assert_eq!(focus(&workspace), vec![split.id(), neighbor.id()]);
  assert_eq!(order(&split), vec![leaf.id()]);
  assert_eq!(focus(&split), vec![leaf.id()]);
  assert_eq!(
    leaf.parent().as_ref().map(CommonGetters::id),
    Some(split_node.id())
  );
  assert_eq!(
    split.parent().as_ref().map(CommonGetters::id),
    Some(parent.id())
  );
  assert_eq!(
    [
      leaf.tiling_size().to_bits(),
      split.tiling_size().to_bits(),
      neighbor.tiling_size().to_bits()
    ],
    initial_sizes
  );
  assert!(!detached.has_children());
  layout::validate(&root)
}

#[test]
fn flattening_same_axis_preserves_geometry_and_focus_order(
) -> anyhow::Result<()> {
  let a = TilingWindow::mock().call();
  let b = TilingWindow::mock().call();
  let neighbor = TilingWindow::mock().call();
  let split = SplitContainer::mock()
    .tiling_containers(vec![a.clone().into(), b.clone().into()])
    .call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![split.clone().into(), neighbor.clone().into()])
    .call();
  let _monitor =
    Monitor::mock().workspaces(vec![workspace.clone()]).call();
  set_focused_descendant(&b.as_container(), None);
  let before = (a.to_rect()?, b.to_rect()?, neighbor.to_rect()?);

  flatten_child_split_containers(&workspace.as_container())?;

  assert_eq!(before, (a.to_rect()?, b.to_rect()?, neighbor.to_rect()?));
  assert_eq!(order(&workspace), vec![a.id(), b.id(), neighbor.id()]);
  assert_eq!(focus(&workspace), vec![b.id(), a.id(), neighbor.id()]);
  assert!(split.is_detached() && !split.has_children());
  layout::validate(&workspace.into())
}

#[test]
fn resize_and_detach_distribute_space_at_the_sibling_minimum(
) -> anyhow::Result<()> {
  use crate::traits::MIN_TILING_SIZE;

  let removed = TilingWindow::mock().call();
  let first = TilingWindow::mock().call();
  let second = TilingWindow::mock().call();
  let workspace = Workspace::mock()
    .tiling_containers(vec![
      removed.clone().into(),
      first.clone().into(),
      second.clone().into(),
    ])
    .call();
  let large_share = 1.0 - 2.0 * MIN_TILING_SIZE;
  removed.set_tiling_size(large_share);
  first.set_tiling_size(MIN_TILING_SIZE);
  second.set_tiling_size(MIN_TILING_SIZE);

  resize_tiling_container(&removed.clone().into(), large_share);
  assert_share(&first, MIN_TILING_SIZE);
  assert_share(&second, MIN_TILING_SIZE);
  detach_container(removed.into())?;
  assert_share(&first, 0.5);
  assert_share(&second, 0.5);
  layout::validate(&workspace.into())
}
