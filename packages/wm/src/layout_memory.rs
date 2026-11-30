//! Serializable layout values, conservative restoration and bounded
//! history.
use std::{
  collections::{HashMap, HashSet, VecDeque},
  path::{Path, PathBuf},
  time::Instant,
};

use anyhow::{ensure, Context};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wm_common::{TilingDirection, WindowState};
use wm_platform::Rect;

use crate::{
  models::{Container, SplitContainer, WindowContainer, Workspace},
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  user_config::UserConfig,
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

  fn identities(&self, identities: &mut Vec<WindowIdentity>) {
    if let Some(window) = &self.window {
      identities.push(window.clone());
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
  /// A manual cross-workspace move invalidates wholesale restoration even
  /// when the moved window was floating and did not affect tile geometry.
  pub fn has_unchanged_membership(&self, state: &WmState) -> bool {
    let mut identities = Vec::new();
    for node in &self.children {
      node.identities(&mut identities);
    }
    identities.iter().all(|identity| {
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
      let mut original = Vec::new();
      for node in &template.children {
        node.identities(&mut original);
      }
      let ids = original.iter().map(|w| w.id).collect::<HashSet<_>>();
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
      monitor: workspace.monitor().map_or(String::new(), |m| {
        let p = m.native_properties();
        #[cfg(target_os = "windows")]
        {
          p.device_path.unwrap_or(p.device_name)
        }
        #[cfg(not(target_os = "windows"))]
        {
          p.device_uuid
        }
      }),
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

#[derive(Clone, Debug, Serialize)]
pub struct Diagnostic {
  pub transaction_id: Uuid,
  pub reason: String,
  pub result: String,
  pub window_ids: Vec<Uuid>,
  pub workspace_names: Vec<String>,
  pub sync_errors: Vec<String>,
}

#[derive(Clone, Default)]
pub struct LayoutMemory {
  pub sync_tasks: crate::shared::Shared<crate::sync_tasks::SyncTasks>,
  pub inactive: HashMap<String, WorkspaceLayout>,
  pub paused_liveness: HashMap<i64, bool>,
  pub temporary: HashMap<String, TemporaryLayout>,
  pub deferred: Vec<DeferredLayout>,
  pub monitor_homes: HashMap<String, String>,
  pub sync_failures: HashMap<Uuid, SyncFailure>,
  pub global_sync_failure: Option<SyncFailure>,
  pub undo:
    crate::shared::Shared<VecDeque<crate::shared::Shared<LayoutSnapshot>>>,
  pub redo:
    crate::shared::Shared<VecDeque<crate::shared::Shared<LayoutSnapshot>>>,
  pub history:
    crate::shared::Shared<VecDeque<crate::shared::Shared<Diagnostic>>>,
  pub saved: Option<crate::shared::Shared<LayoutSnapshot>>,
  pub unresolved: Vec<String>,
  pub error: Option<String>,
  pub dirty_since: Option<Instant>,
  pub protect_file: bool,
  pub replaying: bool,
  pub drag_before: Option<crate::shared::Shared<LayoutSnapshot>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TemporaryLayout {
  pub layout: WorkspaceLayout,
  pub absent: HashSet<Uuid>,
  pub expected_signature: String,
}

#[derive(Clone)]
pub struct SyncFailure {
  pub attempts: u32,
  pub next_attempt: Instant,
  pub error: String,
}

impl LayoutMemory {
  pub fn record(
    &mut self,
    before: impl Into<crate::shared::Shared<LayoutSnapshot>>,
    after: &LayoutSnapshot,
    reason: String,
  ) {
    let before = before.into();
    let geometry_changed =
      before.geometry_signature() != after.geometry_signature();
    self.record_prechecked(before, after, reason, geometry_changed);
  }

  /// Reuses the transaction's geometry comparison instead of serializing
  /// twice.
  pub fn record_prechecked(
    &mut self,
    before: crate::shared::Shared<LayoutSnapshot>,
    after: &LayoutSnapshot,
    reason: String,
    geometry_changed: bool,
  ) {
    if !geometry_changed {
      if &*before != after {
        self.dirty_since.get_or_insert(Instant::now());
      }
      self.replaying = false;
      return;
    }
    if !self.replaying {
      self.undo.push_back(before.clone());
      while self.undo.len() > 50 {
        self.undo.pop_front();
      }
      self.redo.clear();
    }
    self.replaying = false;
    self.dirty_since = Some(Instant::now());
    self.diagnose(reason, "committed".into());
    if let Some(diagnostic) = self.history.back_mut() {
      for workspace in before.workspaces.iter().chain(&after.workspaces) {
        let old =
          before.workspaces.iter().find(|w| w.name == workspace.name);
        let new =
          after.workspaces.iter().find(|w| w.name == workspace.name);
        if old == new
          || diagnostic.workspace_names.contains(&workspace.name)
        {
          continue;
        }
        diagnostic.workspace_names.push(workspace.name.clone());
        let mut identities = Vec::new();
        for layout in old.into_iter().chain(new) {
          for node in &layout.children {
            node.identities(&mut identities);
          }
        }
        for identity in identities {
          if !diagnostic.window_ids.contains(&identity.id) {
            diagnostic.window_ids.push(identity.id);
          }
        }
      }
    }
  }

  pub fn diagnose(&mut self, reason: String, result: String) {
    self.history.push_back(
      Diagnostic {
        transaction_id: Uuid::new_v4(),
        reason,
        result,
        window_ids: Vec::new(),
        workspace_names: Vec::new(),
        sync_errors: Vec::new(),
      }
      .into(),
    );
    while self.history.len() > 200 {
      self.history.pop_front();
    }
  }

  pub fn path(config: &UserConfig) -> PathBuf {
    config.path.with_extension("layout.json")
  }

  pub fn load(&mut self, config: &UserConfig) {
    if !config.value.general.remember_window_layout {
      return;
    }
    let path = Self::path(config);
    if !path.exists() {
      return;
    }
    match std::fs::read(&path)
      .map_err(anyhow::Error::from)
      .and_then(|bytes| {
        ensure!(bytes.len() <= 8 * 1024 * 1024, "Layout file too large.");
        Ok(serde_json::from_slice::<LayoutSnapshot>(&bytes)?)
      })
      .and_then(|snapshot| {
        snapshot.validate()?;
        Ok(snapshot)
      }) {
      Ok(snapshot) => {
        self.deferred = snapshot.deferred.clone();
        self.saved = Some(snapshot.into());
      }
      Err(error) => {
        self.error = Some(error.to_string());
        self.protect_file = true;
      }
    }
  }
}

/// Atomically replaces a local file; a failed write leaves the last good
/// file.
pub fn write_snapshot(
  path: &Path,
  snapshot: &LayoutSnapshot,
) -> anyhow::Result<()> {
  use std::io::Write;
  snapshot.validate()?;
  let temporary = path.with_extension("json.tmp");
  let backup = path.with_extension("json.bak");
  let mut file = std::fs::File::create(&temporary)?;
  file.write_all(&serde_json::to_vec_pretty(snapshot)?)?;
  file.sync_all()?;
  drop(file);
  if path.exists() {
    std::fs::copy(path, &backup)?;
  }
  #[cfg(target_os = "windows")]
  wm_platform::replace_file(&temporary, path)?;
  #[cfg(not(target_os = "windows"))]
  std::fs::rename(&temporary, path)?;
  Ok(())
}

/// Restores only unambiguous live windows. Missing windows never launch
/// apps.
pub fn restore(
  snapshot: &LayoutSnapshot,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  snapshot.validate()?;
  let live = state.windows();
  let identities =
    live.iter().map(WindowIdentity::capture).collect::<Vec<_>>();
  let mut saved = Vec::new();
  for workspace in &snapshot.workspaces {
    for node in &workspace.children {
      node.identities(&mut saved);
    }
  }
  let mut matches = HashMap::new();
  let mut identity_map = HashMap::new();
  let mut used = HashSet::new();
  let exact_owner = identities
    .iter()
    .filter_map(|live| {
      let owners = saved
        .iter()
        .filter(|record| {
          record.id == live.id
            || (record.process_identity.is_some()
              && record.process_identity == live.process_identity
              && record.handle == live.handle
              && record.process == live.process
              && record.class == live.class)
        })
        .collect::<Vec<_>>();
      (owners.len() == 1).then(|| (live.id, owners[0].id))
    })
    .collect::<HashMap<_, _>>();
  for record in &saved {
    let exact = identities
      .iter()
      .filter(|w| {
        w.id == record.id
          || (record.process_identity.is_some()
            && w.process_identity == record.process_identity
            && w.handle == record.handle
            && w.process == record.process
            && w.class == record.class)
      })
      .collect::<Vec<_>>();
    let candidates = if !exact.is_empty() {
      exact
    } else {
      let peers = identities
        .iter()
        .filter(|w| {
          w.process == record.process
            && w.class == record.class
            && exact_owner
              .get(&w.id)
              .is_none_or(|owner| *owner == record.id)
        })
        .collect::<Vec<_>>();
      let saved_peers = saved
        .iter()
        .filter(|w| w.process == record.process && w.class == record.class)
        .count();
      if peers.len() == 1 && saved_peers == 1 {
        peers
      } else {
        let same_title = saved
          .iter()
          .filter(|w| {
            w.process == record.process
              && w.class == record.class
              && w.title == record.title
          })
          .count();
        if same_title == 1 {
          peers
            .into_iter()
            .filter(|w| w.title == record.title)
            .collect()
        } else {
          Vec::new()
        }
      }
    };
    if candidates.len() == 1 && used.insert(candidates[0].id) {
      let window = live
        .iter()
        .find(|w| w.id() == candidates[0].id)
        .context("Missing live match.")?;
      identity_map.insert(record.id, WindowIdentity::capture(window));
      let temporarily_absent = state
        .layout_memory
        .temporary
        .values()
        .any(|t| t.absent.contains(&window.id()));
      if window.native_properties().is_minimized || temporarily_absent {
        used.remove(&window.id());
      } else {
        matches.insert(record.id, window.clone());
      }
    }
  }
  state.layout_memory.unresolved = saved
    .iter()
    .filter(|w| !matches.contains_key(&w.id))
    .map(|w| format!("{}: missing or ambiguous window", w.process))
    .collect();

  // Keep live windows not present in the snapshot in their current
  // workspace.
  let extras = state
    .workspaces()
    .into_iter()
    .map(|workspace| {
      let windows = workspace
        .descendants()
        .filter_map(|c| c.as_window_container().ok())
        .filter(|w| !used.contains(&w.id()))
        .collect::<Vec<_>>();
      (workspace.config().name, windows)
    })
    .collect::<HashMap<_, _>>();
  // Detach every affected root before attaching any cross-workspace leaf.
  // Otherwise clearing a later source workspace can detach an already
  // restored leaf.
  for window in matches.values() {
    if window.workspace().is_some_and(|workspace| {
      !snapshot
        .workspaces
        .iter()
        .any(|layout| layout.name == workspace.config().name)
    }) {
      // A conversion creates a new Rc with the same logical window ID.
      // Remove its old representation even when the source workspace is
      // outside this partial restore.
      crate::commands::container::detach_container(window.clone().into())?;
    }
  }
  for layout in &snapshot.workspaces {
    if state.workspace_by_name(&layout.name).is_none() {
      if layout.children.is_empty() {
        state
          .layout_memory
          .inactive
          .insert(layout.name.clone(), layout.clone());
        continue;
      }
      if !config
        .value
        .workspaces
        .iter()
        .any(|w| w.name == layout.name)
      {
        continue;
      }
      crate::commands::workspace::activate_workspace(
        Some(&layout.name),
        None,
        state,
        config,
      )?;
    }
    let workspace = state
      .workspace_by_name(&layout.name)
      .context("No workspace to restore.")?;
    if !layout.monitor.is_empty() {
      if let Some(monitor) = state
        .monitors()
        .into_iter()
        .find(|m| m.native_properties().stable_key() == layout.monitor)
      {
        if workspace
          .monitor()
          .is_some_and(|current| current.id() != monitor.id())
        {
          crate::commands::monitor::move_workspace_to_monitor(
            &workspace, &monitor, state, config,
          )?;
        }
      } else {
        state
          .layout_memory
          .monitor_homes
          .insert(layout.name.clone(), layout.monitor.clone());
      }
    }
    workspace.set_layout_locked(false)?;
    // Clear original links before rebuilding; state is guarded by a
    // checkpoint.
    for child in workspace.children() {
      *child.borrow_parent_mut() = None;
    }
    workspace.borrow_children_mut().clear();
    workspace.borrow_child_focus_order_mut().clear();
  }
  for layout in &snapshot.workspaces {
    let Some(workspace) = state.workspace_by_name(&layout.name) else {
      continue;
    };
    workspace.set_tiling_direction(layout.direction.clone());
    for node in &layout.children {
      if let Some(child) = rebuild(node, &matches, config, layout.locked)?
      {
        link(&workspace.clone().into(), &child);
      }
    }
    normalize(&workspace.clone().into());
    if let Some(extra) = extras.get(&layout.name) {
      for window in extra {
        *window.borrow_parent_mut() = None;
        let window = if layout.locked && window.is_tiling_window() {
          WindowContainer::NonTilingWindow(
            window
              .as_tiling_window()
              .context("Expected tiling window")?
              .to_non_tiling(
                WindowState::Floating(
                  config
                    .value
                    .window_behavior
                    .state_defaults
                    .floating
                    .clone(),
                ),
                None,
              ),
          )
        } else {
          window.clone()
        };
        if !layout.locked
          && config.value.window_behavior.tiling_method
            == wm_common::TilingMethod::Bsp
          && window.is_tiling_window()
        {
          if let Some(sibling) = workspace
            .descendant_focus_order()
            .find(Container::is_tiling_window)
            .and_then(|c| c.as_tiling_container().ok())
          {
            crate::commands::window::attach_bsp_container(
              &window.clone().try_into()?,
              &sibling,
              &config.value.gaps,
            )?;
            continue;
          }
        }
        crate::commands::container::attach_container(
          &window.clone().into(),
          &workspace.clone().into(),
          None,
        )?;
      }
    }
    normalize(&workspace.clone().into());
    workspace.set_layout_locked(layout.locked)?;
    if layout.locked {
      workspace.set_locked_layout_template(layout.clone());
    }
  }
  // Remove stale references to matched windows in workspaces absent from
  // save.
  for workspace in state.workspaces() {
    if snapshot
      .workspaces
      .iter()
      .any(|w| w.name == workspace.config().name)
    {
      continue;
    }
    prune_moved(&workspace.clone().into());
    normalize(&workspace.into());
  }
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone())
    .queue_focus_change();
  for layout in &snapshot.workspaces {
    let mut identities = Vec::new();
    for node in &layout.children {
      node.identities(&mut identities);
    }
    let pending_ids = identities
      .into_iter()
      .filter(|w| !matches.contains_key(&w.id))
      .map(|w| w.id)
      .collect::<Vec<_>>();
    if !pending_ids.is_empty()
      && !state
        .layout_memory
        .deferred
        .iter()
        .any(|d| d.workspace.name == layout.name)
    {
      let expected_signature = state
        .workspace_by_name(&layout.name)
        .map(|w| WorkspaceLayout::capture(&w).tiling_signature())
        .unwrap_or_default();
      state.layout_memory.deferred.push(DeferredLayout {
        workspace: layout.clone(),
        pending_ids,
        expected_signature,
      });
    }
  }
  for (name, saved_temporary) in &snapshot.temporary {
    let Some(workspace) = state.workspace_by_name(name) else {
      continue;
    };
    let mut temporary = saved_temporary.clone();
    temporary.absent = temporary
      .absent
      .iter()
      .filter_map(|id| identity_map.get(id).map(|w| w.id))
      .collect();
    fn remap(
      node: &mut LayoutNode,
      identities: &HashMap<Uuid, WindowIdentity>,
    ) {
      if let Some(identity) = node.window.as_mut() {
        if let Some(live) = identities.get(&identity.id) {
          *identity = live.clone();
        }
      }
      for child in &mut node.children {
        remap(child, identities);
      }
    }
    for node in &mut temporary.layout.children {
      remap(node, &identity_map);
    }
    temporary.expected_signature =
      WorkspaceLayout::capture(&workspace).tiling_signature();
    if !temporary.absent.is_empty() {
      state
        .layout_memory
        .temporary
        .insert(name.clone(), temporary);
    }
  }
  Ok(())
}

/// Places a later app only when its pending saved slot can be identified
/// uniquely. A manual edit prevents replay of the old subtree; only this
/// new window moves.
pub fn restore_later_window(
  window: &WindowContainer,
  before: &LayoutSnapshot,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if !config.value.general.remember_window_layout {
    return Ok(());
  }
  let identity = WindowIdentity::capture(window);
  let mut candidates = Vec::new();
  for (index, deferred) in state.layout_memory.deferred.iter().enumerate()
  {
    let mut records = Vec::new();
    for node in &deferred.workspace.children {
      node.identities(&mut records);
    }
    for record in records {
      if deferred.pending_ids.contains(&record.id)
        && state.container_by_id(record.id).is_none()
        && record.process == identity.process
        && record.class == identity.class
      {
        candidates.push((index, record));
      }
    }
  }
  if candidates.len() > 1 {
    candidates.retain(|(_, record)| record.title == identity.title);
  }
  if candidates.len() != 1 {
    return Ok(());
  }
  let live_peers = state
    .windows()
    .iter()
    .map(WindowIdentity::capture)
    .filter(|w| {
      w.process == identity.process
        && w.class == identity.class
        && w.title == identity.title
    })
    .count();
  if live_peers > 1 {
    return Ok(());
  }
  let (index, record) = candidates.remove(0);
  let deferred = state.layout_memory.deferred[index].clone();
  if !config
    .value
    .workspaces
    .iter()
    .any(|w| w.name == deferred.workspace.name)
  {
    return Ok(());
  }
  let unchanged = before
    .workspaces
    .iter()
    .find(|w| w.name == deferred.workspace.name)
    .is_some_and(|w| w.tiling_signature() == deferred.expected_signature);
  if unchanged {
    let snapshot = LayoutSnapshot {
      version: 1,
      workspaces: vec![deferred.workspace.clone()],
      deferred: Vec::new(),
      temporary: HashMap::new(),
    };
    restore(&snapshot, state, config)?;
  } else {
    crate::commands::window::move_window_to_workspace(
      window.clone(),
      crate::models::WorkspaceTarget::Name(
        deferred.workspace.name.clone(),
      ),
      state,
      config,
    )?;
  }
  if let Some(entry) = state.layout_memory.deferred.get_mut(index) {
    entry.pending_ids.retain(|id| *id != record.id);
  }
  let expected = state
    .workspace_by_name(&deferred.workspace.name)
    .map(|w| WorkspaceLayout::capture(&w).tiling_signature())
    .unwrap_or_default();
  if let Some(entry) = state.layout_memory.deferred.get_mut(index) {
    entry.expected_signature = expected;
  }
  state
    .layout_memory
    .deferred
    .retain(|entry| !entry.pending_ids.is_empty());
  Ok(())
}

fn link(parent: &Container, child: &Container) {
  *child.borrow_parent_mut() = Some(parent.clone());
  parent.borrow_children_mut().push_back(child.clone());
  parent.borrow_child_focus_order_mut().push_back(child.id());
}

fn rebuild(
  node: &LayoutNode,
  matches: &HashMap<Uuid, WindowContainer>,
  config: &UserConfig,
  locked: bool,
) -> anyhow::Result<Option<Container>> {
  if let Some(identity) = &node.window {
    let Some(original) = matches.get(&identity.id) else {
      if locked && node.state == Some(WindowState::Tiling) {
        let reservation = SplitContainer::new(
          TilingDirection::Horizontal,
          config.value.gaps.clone(),
        );
        reservation.set_tiling_size(node.size);
        return Ok(Some(reservation.into()));
      }
      return Ok(None);
    };
    let desired = node.state.clone().context("Missing saved state.")?;
    // Do not force native minimized windows to restore as a side effect.
    let desired = if original.native_properties().is_minimized {
      WindowState::Minimized
    } else {
      desired
    };
    let window: WindowContainer = match (original, desired.clone()) {
      (WindowContainer::NonTilingWindow(w), WindowState::Tiling) => {
        w.to_tiling(config.value.gaps.clone()).into()
      }
      (WindowContainer::TilingWindow(w), WindowState::Tiling) => {
        w.clone().into()
      }
      (WindowContainer::TilingWindow(w), state) => {
        w.to_non_tiling(state, None).into()
      }
      (WindowContainer::NonTilingWindow(w), state) => {
        w.set_state(state);
        w.clone().into()
      }
    };
    if let Some(rect) = &node.floating {
      window.set_floating_placement(rect.clone());
    }
    if let Ok(tiling) = window.as_tiling_container() {
      tiling.set_tiling_size(node.size);
    }
    return Ok(Some(window.into()));
  }
  let split = SplitContainer::new(
    node.direction.clone().context("Missing split direction.")?,
    config.value.gaps.clone(),
  );
  split.set_tiling_size(node.size);
  for child in &node.children {
    if let Some(child) = rebuild(child, matches, config, locked)? {
      link(&split.clone().into(), &child);
    }
  }
  if split.child_count() == 0 {
    return Ok(None);
  }
  normalize(&split.clone().into());
  Ok(Some(split.into()))
}

fn normalize(parent: &Container) {
  let tiling = parent.tiling_children().collect::<Vec<_>>();
  let total = tiling
    .iter()
    .map(TilingSizeGetters::tiling_size)
    .sum::<f32>();
  for child in tiling {
    child.set_tiling_size(child.tiling_size() / total);
  }
}

fn prune_moved(parent: &Container) {
  for child in parent.children() {
    prune_moved(&child);
  }
  let retained = parent
    .children()
    .into_iter()
    .filter(|c| {
      c.parent().as_ref() == Some(parent)
        && (!c.is_split() || c.has_children())
    })
    .collect();
  *parent.borrow_children_mut() = retained;
  let ids = parent
    .children()
    .iter()
    .map(CommonGetters::id)
    .collect::<HashSet<_>>();
  parent
    .borrow_child_focus_order_mut()
    .retain(|id| ids.contains(id));
  normalize(parent);
}
