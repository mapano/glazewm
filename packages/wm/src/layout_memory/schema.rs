//! The on-disk layout format and snapshots of the live model.
use std::collections::{HashMap, HashSet};

use anyhow::ensure;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wm_common::{TilingDirection, WindowState};
use wm_platform::Rect;

use crate::{
  models::{Container, WindowContainer, Workspace},
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  wm_state::WmState,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WindowIdentity {
  #[serde(default)]
  pub process_identity: Option<String>,
  pub id: Uuid,
  pub handle: i64,
  pub process: String,
  pub class: String,
  pub title: String,
}

impl WindowIdentity {
  /// Reads cached metadata only, never a desktop API.
  pub fn capture(window: &WindowContainer) -> Self {
    let properties = window.native_properties();
    Self {
      id: window.id(),
      handle: window.native().id().0 as i64,
      process_identity: properties.process_identity.clone(),
      process: properties.process_name.clone(),
      title: properties.title.clone(),
      #[cfg(target_os = "windows")]
      class: properties.class_name.clone(),
      #[cfg(not(target_os = "windows"))]
      class: String::new(),
    }
  }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LayoutNode {
  pub size: f32,
  pub direction: Option<TilingDirection>,
  pub children: Vec<LayoutNode>,
  pub window: Option<WindowIdentity>,
  pub state: Option<WindowState>,
  pub floating: Option<Rect>,
}

impl LayoutNode {
  fn capture(container: &Container) -> Self {
    let window = container.as_window_container().ok();
    Self {
      size: container
        .as_tiling_container()
        .map_or(1.0, |c| c.tiling_size()),
      direction: container
        .as_split()
        .map(TilingDirectionGetters::tiling_direction),
      children: container.children().iter().map(Self::capture).collect(),
      window: window.as_ref().map(WindowIdentity::capture),
      state: window.as_ref().map(WindowGetters::state),
      floating: window.as_ref().map(WindowGetters::floating_placement),
    }
  }

  pub(super) fn identities<'a>(
    &'a self,
    identities: &mut Vec<&'a WindowIdentity>,
  ) {
    if let Some(window) = &self.window {
      identities.push(window);
    }
    for child in &self.children {
      child.identities(identities);
    }
  }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceLayout {
  pub name: String,
  pub monitor: String,
  pub direction: TilingDirection,
  pub locked: bool,
  pub children: Vec<LayoutNode>,
}

impl WorkspaceLayout {
  /// Collects the saved identity of each window in tree order.
  pub(super) fn identities(&self) -> Vec<&WindowIdentity> {
    let mut identities = Vec::new();
    for node in &self.children {
      node.identities(&mut identities);
    }
    identities
  }

  /// A manual cross-workspace move invalidates wholesale restoration even
  /// when the moved window was floating and did not affect tile geometry.
  pub fn has_unchanged_membership(&self, state: &WmState) -> bool {
    self.identities().iter().all(|identity| {
      state.container_by_id(identity.id).is_none_or(|container| {
        container
          .workspace()
          .is_some_and(|w| w.config().name == self.name)
      })
    })
  }
  /// Captures values independently of the live reference-counted tree.
  pub fn capture(workspace: &Workspace) -> Self {
    if let Some(mut template) = workspace.locked_layout() {
      template.locked = true;
      template.monitor = workspace
        .monitor()
        .map_or_else(String::new, |m| m.native_properties().stable_key());
      let ids = template
        .identities()
        .into_iter()
        .map(|w| w.id)
        .collect::<HashSet<_>>();
      template.children.extend(
        workspace
          .children()
          .iter()
          .filter(|c| c.is_non_tiling_window() && !ids.contains(&c.id()))
          .map(LayoutNode::capture),
      );
      return template;
    }
    Self {
      name: workspace.config().name,
      monitor: workspace
        .monitor()
        .map_or_else(String::new, |m| m.native_properties().stable_key()),
      direction: workspace.tiling_direction(),
      locked: workspace.is_layout_locked(),
      children: workspace
        .children()
        .iter()
        .map(LayoutNode::capture)
        .collect(),
    }
  }

  /// Fingerprint used to detect user edits before a temporary window
  /// returns.
  pub fn tiling_signature(&self) -> String {
    fn shape(node: &LayoutNode) -> serde_json::Value {
      serde_json::json!({"size":node.size, "direction":node.direction,
        "id":node.window.as_ref().map(|w| w.id),
        "children":node.children.iter().map(shape).collect::<Vec<_>>()})
    }
    serde_json::json!({"direction":self.direction,
      "children":self.children.iter().filter(|n| n.direction.is_some() || n.state == Some(WindowState::Tiling))
        .map(shape).collect::<Vec<_>>()}).to_string()
  }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LayoutSnapshot {
  pub version: u32,
  pub workspaces: Vec<WorkspaceLayout>,
  #[serde(default)]
  pub deferred: Vec<DeferredLayout>,
  #[serde(default)]
  pub temporary: HashMap<String, TemporaryLayout>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DeferredLayout {
  pub workspace: WorkspaceLayout,
  pub pending_ids: Vec<Uuid>,
  pub expected_signature: String,
}

impl LayoutSnapshot {
  /// Ignores volatile titles/handles when grouping user-visible layout
  /// edits.
  pub fn geometry_signature(&self) -> String {
    fn node(n: &LayoutNode) -> serde_json::Value {
      serde_json::json!({"id":n.window.as_ref().map(|w|w.id),"size":n.size,
        "direction":n.direction,"state":n.state,"floating":n.floating,
        "children":n.children.iter().map(node).collect::<Vec<_>>()})
    }
    serde_json::to_string(&self.workspaces.iter().map(|w| serde_json::json!({
      "name":w.name,"monitor":w.monitor,"direction":w.direction,"locked":w.locked,
      "children":w.children.iter().map(node).collect::<Vec<_>>()
    })).collect::<Vec<_>>()).unwrap_or_default()
  }
  pub fn capture(state: &WmState) -> Self {
    #[cfg(test)]
    crate::event_performance_tests::CAPTURES.with(|c| {
      let (trees, snapshots) = c.get();
      c.set((trees, snapshots + 1));
    });
    let mut workspaces = state
      .workspaces()
      .iter()
      .map(WorkspaceLayout::capture)
      .collect::<Vec<_>>();
    for (name, layout) in &state.layout_memory.inactive {
      if !workspaces.iter().any(|w| &w.name == name) {
        workspaces.push(layout.clone());
      }
    }
    for workspace in &mut workspaces {
      if let Some(home) =
        state.layout_memory.monitor_homes.get(&workspace.name)
      {
        workspace.monitor.clone_from(home);
      }
    }
    Self {
      version: 1,
      workspaces,
      deferred: state.layout_memory.deferred.clone(),
      temporary: state
        .layout_memory
        .temporary
        .iter()
        .filter(|(name, temporary)| {
          temporary.layout.has_unchanged_membership(state)
            && state.workspace_by_name(name).is_some_and(|w| {
              WorkspaceLayout::capture(&w).tiling_signature()
                == temporary.expected_signature
            })
        })
        .map(|(name, temporary)| (name.clone(), temporary.clone()))
        .collect(),
    }
  }

  /// Reject malformed/unbounded input before constructing a live tree.
  pub fn validate(&self) -> anyhow::Result<()> {
    ensure!(
      self.version == 1,
      "Unsupported layout version {}",
      self.version
    );
    ensure!(self.workspaces.len() <= 1000, "Too many saved workspaces.");
    let mut names = HashSet::new();
    let mut windows = HashSet::new();
    let mut count = 0;
    for workspace in &self.workspaces {
      ensure!(names.insert(&workspace.name), "Duplicate saved workspace.");
      let mut pending = workspace
        .children
        .iter()
        .map(|n| (n, 0))
        .collect::<Vec<_>>();
      while let Some((node, depth)) = pending.pop() {
        count += 1;
        ensure!(
          depth < 128 && count <= 10000,
          "Saved layout exceeds limits."
        );
        ensure!(
          node.size.is_finite() && node.size > 0.0,
          "Invalid saved size."
        );
        if let Some(window) = &node.window {
          ensure!(windows.insert(window.id), "Duplicate saved window.");
          ensure!(
            node.children.is_empty() && node.state.is_some(),
            "Invalid window node."
          );
        } else {
          ensure!(node.direction.is_some(), "Invalid split node.");
        }
        pending.extend(node.children.iter().map(|n| (n, depth + 1)));
      }
    }
    ensure!(
      self.deferred.len() <= 1000 && self.temporary.len() <= 1000,
      "Too many retained layouts."
    );
    for workspace in self
      .deferred
      .iter()
      .map(|d| &d.workspace)
      .chain(self.temporary.values().map(|t| &t.layout))
    {
      // Retained layouts may reuse the identities in the active snapshot,
      // but must independently satisfy the same structural limits.
      Self {
        version: self.version,
        workspaces: vec![workspace.clone()],
        deferred: Vec::new(),
        temporary: HashMap::new(),
      }
      .validate()?;
    }
    Ok(())
  }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TemporaryLayout {
  pub layout: WorkspaceLayout,
  pub absent: HashSet<Uuid>,
  pub expected_signature: String,
}
