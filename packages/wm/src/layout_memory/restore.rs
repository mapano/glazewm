//! Plans restoration from cached state, then applies it to the live tree.
use std::collections::{HashMap, HashSet};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{TilingDirection, WindowState};

use super::{
  matching::{match_late_window, match_windows},
  schema::{
    DeferredLayout, LayoutNode, LayoutSnapshot, WindowIdentity,
    WorkspaceLayout,
  },
};
use crate::{
  commands::container::{
    attach_container_with_saved_size, clear_descendants,
    normalize_tiling_sizes, prune_empty_splits,
  },
  models::{Container, Monitor, SplitContainer, WindowContainer},
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

struct RestorePlan<'a> {
  workspaces: Vec<WorkspaceRestore<'a>>,
  inactive: Vec<&'a WorkspaceLayout>,
  matches: HashMap<Uuid, WindowContainer>,
  identity_map: HashMap<Uuid, WindowIdentity>,
  unresolved: Vec<String>,
}

struct WorkspaceRestore<'a> {
  layout: &'a WorkspaceLayout,
  monitor: MonitorTarget,
  extras: Vec<WindowContainer>,
}

enum MonitorTarget {
  Current,
  Connected(Monitor),
  Missing,
}

impl<'a> RestorePlan<'a> {
  /// Resolves destinations and identities before detaching anything.
  fn build(
    snapshot: &'a LayoutSnapshot,
    state: &WmState,
    config: &UserConfig,
  ) -> Self {
    let active = state
      .workspaces()
      .into_iter()
      .map(|w| (w.config().name, w))
      .collect::<HashMap<_, _>>();
    let configured = config
      .value
      .workspaces
      .iter()
      .map(|w| w.name.as_str())
      .collect::<HashSet<_>>();
    let monitors = state
      .monitors()
      .into_iter()
      .map(|m| (m.native_properties().stable_key(), m))
      .collect::<HashMap<_, _>>();
    let mut workspaces = Vec::new();
    let mut inactive = Vec::new();
    let mut unresolved = Vec::new();
    for layout in &snapshot.workspaces {
      if !active.contains_key(&layout.name) {
        if layout.children.is_empty() {
          inactive.push(layout);
          continue;
        }
        if !configured.contains(layout.name.as_str()) {
          unresolved.push(format!(
            "{}: workspace no longer configured",
            layout.name
          ));
          continue;
        }
      }
      let monitor = if layout.monitor.is_empty() {
        MonitorTarget::Current
      } else {
        monitors
          .get(&layout.monitor)
          .cloned()
          .map_or(MonitorTarget::Missing, MonitorTarget::Connected)
      };
      workspaces.push(WorkspaceRestore {
        layout,
        monitor,
        extras: Vec::new(),
      });
    }

    let saved = workspaces
      .iter()
      .flat_map(|entry| entry.layout.identities())
      .collect::<Vec<_>>();
    let live = state
      .windows()
      .into_iter()
      .map(|w| (w.id(), w))
      .collect::<HashMap<_, _>>();
    let identities = live
      .values()
      .map(WindowIdentity::capture)
      .collect::<Vec<_>>();
    let identity_map = match_windows(&saved, &identities)
      .into_iter()
      .map(|(saved, live)| (saved, live.clone()))
      .collect::<HashMap<_, _>>();
    let temporarily_absent = state
      .layout_memory
      .temporary
      .values()
      .flat_map(|layout| layout.absent.iter().copied())
      .collect::<HashSet<_>>();
    let matches = identity_map
      .iter()
      .filter_map(|(&saved, identity)| {
        let window = &live[&identity.id];
        (!window.native_properties().is_minimized
          && !temporarily_absent.contains(&identity.id))
        .then_some((saved, window.clone()))
      })
      .collect::<HashMap<_, _>>();
    let used = matches
      .values()
      .map(CommonGetters::id)
      .collect::<HashSet<_>>();
    unresolved.extend(
      saved
        .iter()
        .filter(|w| !matches.contains_key(&w.id))
        .map(|w| format!("{}: missing or ambiguous window", w.process)),
    );
    for entry in &mut workspaces {
      if let Some(workspace) = active.get(&entry.layout.name) {
        entry.extras = workspace
          .descendants()
          .filter_map(|c| c.as_window_container().ok())
          .filter(|window| !used.contains(&window.id()))
          .collect();
      }
    }
    Self {
      workspaces,
      inactive,
      matches,
      identity_map,
      unresolved,
    }
  }
}

/// Restores only unambiguous live windows. Missing windows never launch
/// apps.
pub fn restore(
  snapshot: &LayoutSnapshot,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  snapshot.validate()?;
  let plan = RestorePlan::build(snapshot, state, config);
  state.layout_memory.unresolved = plan.unresolved;
  for layout in plan.inactive {
    state
      .layout_memory
      .inactive
      .insert(layout.name.clone(), layout.clone());
  }
  // Detach every affected root before attaching any cross-workspace leaf.
  // Otherwise clearing a later source workspace can detach an already
  // restored leaf.
  let affected = plan
    .workspaces
    .iter()
    .map(|entry| entry.layout.name.as_str())
    .collect::<HashSet<_>>();
  let mut sources = HashMap::new();
  for window in plan.matches.values() {
    if let Some(workspace) = window
      .workspace()
      .filter(|w| !affected.contains(w.config().name.as_str()))
    {
      // A conversion creates a new Rc with the same logical window ID.
      // Remove its old representation even when the source workspace is
      // outside this partial restore.
      crate::commands::container::detach_container(window.clone().into())?;
      sources.insert(workspace.id(), workspace);
    }
  }
  for entry in &plan.workspaces {
    prepare_workspace(entry, state, config)?;
  }
  for entry in &plan.workspaces {
    restore_workspace(entry, &plan.matches, state, config)?;
  }
  // Only restore destinations and source workspaces were edited.
  for workspace in sources.into_values() {
    prune_empty_splits(&workspace.into())?;
  }
  if !plan.workspaces.is_empty() {
    state
      .pending_sync
      .queue_container_to_redraw(state.root_container.clone())
      .queue_focus_change();
  }
  for entry in &plan.workspaces {
    let layout = entry.layout;
    let pending_ids = layout
      .identities()
      .into_iter()
      .filter(|w| !plan.matches.contains_key(&w.id))
      .map(|w| w.id)
      .collect::<Vec<_>>();
    if !pending_ids.is_empty()
      && !state
        .layout_memory
        .deferred
        .iter()
        .any(|d| d.workspace.name == layout.name)
    {
      let expected_signature = current_signature(state, &layout.name);
      state.layout_memory.deferred.push(DeferredLayout {
        workspace: layout.clone(),
        pending_ids,
        expected_signature,
      });
    }
  }
  restore_temporary_records(snapshot, &plan.identity_map, state);
  Ok(())
}

/// Resolves temporarily absent windows to their current session IDs.
fn restore_temporary_records(
  snapshot: &LayoutSnapshot,
  identity_map: &HashMap<Uuid, WindowIdentity>,
  state: &mut WmState,
) {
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
    for node in &mut temporary.layout.children {
      remap_identities(node, identity_map);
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
}

/// Updates the saved identity wherever it occurs in this subtree.
fn remap_identities(
  node: &mut LayoutNode,
  identities: &HashMap<Uuid, WindowIdentity>,
) {
  if let Some(live) =
    node.window.as_ref().and_then(|w| identities.get(&w.id))
  {
    node.window = Some(live.clone());
  }
  for child in &mut node.children {
    remap_identities(child, identities);
  }
}

/// Uses an empty signature until the saved workspace becomes active.
fn current_signature(state: &WmState, name: &str) -> String {
  state
    .workspace_by_name(name)
    .map_or_else(String::new, |workspace| {
      WorkspaceLayout::capture(&workspace).tiling_signature()
    })
}

/// Activates the destination and clears its old layout.
fn prepare_workspace(
  entry: &WorkspaceRestore<'_>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let layout = entry.layout;
  if state.workspace_by_name(&layout.name).is_none() {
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
  match &entry.monitor {
    MonitorTarget::Current => {}
    MonitorTarget::Connected(monitor) => {
      if workspace
        .monitor()
        .is_some_and(|current| current.id() != monitor.id())
      {
        crate::commands::monitor::move_workspace_to_monitor(
          &workspace, monitor, state, config,
        )?;
      }
      state.layout_memory.monitor_homes.remove(&layout.name);
    }
    MonitorTarget::Missing => {
      state
        .layout_memory
        .monitor_homes
        .insert(layout.name.clone(), layout.monitor.clone());
    }
  }
  workspace.set_layout_locked(false)?;
  // Detach original leaves so restoration can reuse their containers.
  clear_descendants(&workspace.as_container());
  Ok(())
}

/// Rebuilds the saved tree and rejoins live windows without saved slots.
fn restore_workspace(
  entry: &WorkspaceRestore<'_>,
  matches: &HashMap<Uuid, WindowContainer>,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let layout = entry.layout;
  let workspace = state
    .workspace_by_name(&layout.name)
    .context("No workspace to restore.")?;
  workspace.set_tiling_direction(layout.direction.clone());
  for node in &layout.children {
    if let Some(child) = rebuild(node, matches, config, layout.locked)? {
      attach_container_with_saved_size(&child, &workspace.as_container())?;
    }
  }
  normalize_tiling_sizes(&workspace.as_container());
  for window in &entry.extras {
    let window = if layout.locked && window.is_tiling_window() {
      WindowContainer::NonTilingWindow(
        window
          .as_tiling_window()
          .context("Expected tiling window")?
          .to_non_tiling(
            WindowState::Floating(
              config.value.window_behavior.state_defaults.floating.clone(),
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
          &window.as_container(),
          &sibling,
          &config.value.gaps,
        )?;
        continue;
      }
    }
    crate::commands::container::attach_container(
      &window.as_container(),
      &workspace.as_container(),
      None,
    )?;
  }
  normalize_tiling_sizes(&workspace.as_container());
  workspace.set_layout_locked(layout.locked)?;
  if layout.locked {
    workspace.set_locked_layout_template(layout.clone());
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
  let live = state
    .windows()
    .iter()
    .map(WindowIdentity::capture)
    .collect::<Vec<_>>();
  let deferred = state.layout_memory.deferred.iter().enumerate().filter(
    |(_, entry)| {
      config
        .value
        .workspaces
        .iter()
        .any(|w| w.name == entry.workspace.name)
    },
  );
  let Some((index, record_id)) =
    match_late_window(&identity, &live, deferred)
  else {
    return Ok(());
  };
  let deferred = state.layout_memory.deferred[index].clone();
  let unchanged = before
    .workspaces
    .iter()
    .find(|w| w.name == deferred.workspace.name)
    .is_some_and(|w| w.tiling_signature() == deferred.expected_signature);
  if unchanged {
    let records = deferred.workspace.identities();
    if match_windows(&records, &live)
      .get(&record_id)
      .is_none_or(|candidate| candidate.id != window.id())
      || window.native_properties().is_minimized
      || state
        .layout_memory
        .temporary
        .values()
        .any(|entry| entry.absent.contains(&window.id()))
    {
      return Ok(());
    }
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
  let expected_signature = if unchanged {
    current_signature(state, &deferred.workspace.name)
  } else {
    // An edited layout must also survive the remaining late arrivals.
    String::new()
  };
  if let Some(entry) = state.layout_memory.deferred.get_mut(index) {
    entry.pending_ids.retain(|id| *id != record_id);
    entry.expected_signature = expected_signature;
  }
  state
    .layout_memory
    .deferred
    .retain(|entry| !entry.pending_ids.is_empty());
  Ok(())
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
      attach_container_with_saved_size(&child, &split.as_container())?;
    }
  }
  if split.child_count() == 0 {
    return Ok(None);
  }
  normalize_tiling_sizes(&split.as_container());
  Ok(Some(split.into()))
}
