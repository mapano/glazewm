//! Pure tree validation and value checkpoints. No native window calls.
use std::collections::HashSet;

use anyhow::{ensure, Context};

use crate::{
  models::Container,
  traits::{CommonGetters, TilingSizeGetters},
};

/// A field-by-field snapshot of every original node, including detached
/// nodes retained by the snapshot. Children/focus lists and scalar values
/// are copied; restoring does not read mutated fields from the live tree.
pub struct TreeCheckpoint {
  root: Container,
  restore: Vec<Box<dyn Fn()>>,
}

impl TreeCheckpoint {
  /// Captures a valid tree without following duplicate/cyclic references.
  pub fn capture(root: &Container) -> anyhow::Result<Self> {
    #[cfg(test)]
    crate::event_performance_tests::CAPTURES.with(|c| { let (trees, snapshots) = c.get(); c.set((trees + 1, snapshots)); });
    validate(root)?;
    let mut restore = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(node) = pending.pop() {
      pending.extend(node.children());
      restore.push(match node {
        Container::Root(n) => n.checkpoint(),
        Container::Monitor(n) => n.checkpoint(),
        Container::Workspace(n) => n.checkpoint(),
        Container::Split(n) => n.checkpoint(),
        Container::TilingWindow(n) => n.checkpoint(),
        Container::NonTilingWindow(n) => n.checkpoint(),
      });
    }
    Ok(Self {
      root: root.clone(),
      restore,
    })
  }

  /// Restores copied values on original nodes, reconnecting the original
  /// tree.
  pub fn restore(self) {
    // Break links of newly created nodes too; they must not retain stale
    // parents or reference cycles after rollback or preview simulation.
    let mut visited = HashSet::new();
    let mut pending = vec![self.root];
    while let Some(node) = pending.pop() {
      if !visited.insert(node.id()) {
        continue;
      }
      pending.extend(node.children());
      node.borrow_children_mut().clear();
      node.borrow_child_focus_order_mut().clear();
      *node.borrow_parent_mut() = None;
    }
    for restore in self.restore {
      restore();
    }
  }
}

/// Validates topology before any recursive traversal or native
/// synchronization.
pub fn validate(root: &Container) -> anyhow::Result<()> {
  let mut visited = HashSet::new();
  let mut native_windows = HashSet::new();
  let mut pending = vec![root.clone()];
  while let Some(node) = pending.pop() {
    ensure!(
      visited.insert(node.id()),
      "Duplicate node or cycle: {}",
      node.id()
    );
    let children = node.children();
    let mut ids = HashSet::new();
    for child in &children {
      ensure!(ids.insert(child.id()), "Duplicate child: {}", child.id());
      ensure!(
        child.parent().as_ref() == Some(&node),
        "Child/parent mismatch: {}",
        child.id()
      );
      let valid_kind = match &node {
        Container::Root(_) => child.is_monitor(),
        Container::Monitor(_) => child.is_workspace(),
        Container::Workspace(_) => {
          child.is_split()
            || child.is_tiling_window()
            || child.is_non_tiling_window()
        }
        Container::Split(_) => {
          child.is_split() || child.is_tiling_window()
        }
        _ => false,
      };
      ensure!(valid_kind, "Invalid parent kind for {}", child.id());
    }
    let focus = node.borrow_child_focus_order();
    let focus_ids = focus.iter().copied().collect::<HashSet<_>>();
    ensure!(
      focus.len() == ids.len() && focus_ids == ids,
      "Invalid focus order: {}",
      node.id()
    );
    if let Ok(window) = node.as_window_container() {
      use crate::traits::WindowGetters;
      // Test fixtures deliberately use the sentinel handle 0.
      let handle = window.native().id().0;
      ensure!(
        handle == 0 || native_windows.insert(handle),
        "Duplicate native window."
      );
    }
    let tiling = children
      .iter()
      .filter_map(|c| c.as_tiling_container().ok())
      .collect::<Vec<_>>();
    if !tiling.is_empty() {
      let mut sum = 0.0;
      for child in &tiling {
        let size = child.tiling_size();
        ensure!(
          size.is_finite() && size > 0.0,
          "Invalid tiling size: {}",
          child.id()
        );
        sum += size;
      }
      ensure!(
        (sum - 1.0).abs() < 0.001,
        "Tiling sizes do not sum to one: {sum}; parent={}; children={:?}",
        node.id(),
        tiling.iter().map(|child| (child.id(), child.tiling_size())).collect::<Vec<_>>()
      );
    }
    if !node.is_root() && node.id() != root.id() {
      node.parent().context("Detached descendant.")?;
    }
    pending.extend(children);
  }
  Ok(())
}

/// Exchanges two leaves without changing either slot's geometry.
pub fn swap(first: &Container, second: &Container) -> anyhow::Result<()> {
  ensure!(
    first.is_tiling_window() && second.is_tiling_window(),
    "Swap requires two tiling windows."
  );
  if first.id() == second.id() {
    return Ok(());
  }
  ensure!(
    !first.workspace().is_some_and(|w| w.is_layout_locked())
      && !second.workspace().is_some_and(|w| w.is_layout_locked()),
    "Workspace layout is locked."
  );
  let a = first.parent().context("No first parent.")?;
  let b = second.parent().context("No second parent.")?;
  let (ai, bi) = (first.index(), second.index());
  let (asize, bsize) = (
    first.as_tiling_container()?.tiling_size(),
    second.as_tiling_container()?.tiling_size(),
  );
  a.borrow_children_mut()[ai] = second.clone();
  b.borrow_children_mut()[bi] = first.clone();
  if a.id() != b.id() {
    for id in a.borrow_child_focus_order_mut().iter_mut() {
      if *id == first.id() {
        *id = second.id();
      }
    }
    for id in b.borrow_child_focus_order_mut().iter_mut() {
      if *id == second.id() {
        *id = first.id();
      }
    }
  }
  *first.borrow_parent_mut() = Some(b);
  *second.borrow_parent_mut() = Some(a);
  first.as_tiling_container()?.set_tiling_size(bsize);
  second.as_tiling_container()?.set_tiling_size(asize);
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{TilingWindow, Workspace};

  #[test]
  fn rollback_restores_values_not_shared_mutations() {
    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let root = Container::from(workspace.clone());
    let saved = TreeCheckpoint::capture(&root).unwrap();
    let size = a.tiling_size();
    a.set_tiling_size(f32::NAN);
    workspace.borrow_children_mut().clear();
    saved.restore();
    validate(&root).unwrap();
    assert_eq!(a.tiling_size(), size);
    assert_eq!(workspace.child_count(), 2);
  }

  #[test]
  fn rejects_duplicate_before_recursive_walk() {
    let a = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![a.clone().into()])
      .call();
    workspace.borrow_children_mut().push_back(a.into());
    assert!(validate(&workspace.into()).is_err());
  }
}
