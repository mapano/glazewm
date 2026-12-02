//! Layout history, diagnostics and the entry points for persistence.
use std::{
  collections::{HashMap, VecDeque},
  path::PathBuf,
  time::Instant,
};

use serde::Serialize;
use uuid::Uuid;

use crate::user_config::UserConfig;

mod matching;
mod restore;
mod schema;
mod storage;

pub use restore::{restore, restore_later_window};
use schema::DeferredLayout;
pub use schema::{LayoutSnapshot, TemporaryLayout, WorkspaceLayout};
pub use storage::write_snapshot;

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

#[derive(Clone)]
pub struct SyncFailure {
  pub attempts: u32,
  pub next_attempt: Instant,
  pub error: String,
}

impl LayoutMemory {
  /// Clears the global sync failure and its matching status message.
  pub fn reset_global_sync_failure(&mut self) {
    if let Some(failure) = self.global_sync_failure.take() {
      if self.error.as_ref() == Some(&failure.error) {
        self.error = None;
      }
    }
  }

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
    match storage::read_snapshot(&Self::path(config)) {
      Ok(Some(snapshot)) => {
        self.deferred = snapshot.deferred.clone();
        self.saved = Some(snapshot.into());
      }
      Ok(None) => {}
      Err(error) => {
        self.error = Some(error.to_string());
        self.protect_file = true;
      }
    }
  }
}
