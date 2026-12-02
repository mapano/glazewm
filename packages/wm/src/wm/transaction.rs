use uuid::Uuid;

use super::WindowManager;
use crate::{
  commands::general::platform_sync,
  layout::{self, TreeCheckpoint},
  layout_memory::LayoutSnapshot,
  traits::WindowGetters,
  user_config::UserConfig,
  wm_state::WmState,
};

/// A committed model result. Pending native work is retried independently.
#[derive(Debug)]
pub(crate) struct Committed<T> {
  pub value: T,
  pub sync_pending: bool,
}

impl WindowManager {
  /// Validates and commits the model before attempting native effects.
  pub(crate) fn transaction<T>(
    &mut self,
    config: &mut UserConfig,
    reason: String,
    operation: impl FnOnce(&mut Self, &mut UserConfig) -> anyhow::Result<T>,
  ) -> anyhow::Result<Committed<T>> {
    let started = std::time::Instant::now();
    let span = tracing::debug_span!(
      "layout_transaction",
      transaction_id = %Uuid::new_v4(),
      reason = %reason
    );
    let _entered = span.enter();
    tracing::debug!("Transaction started");

    let previous_diagnostic = latest_diagnostic(&self.state);
    let (value, geometry_changed) =
      self.commit_model(config, reason, operation)?;
    let diagnostic = latest_diagnostic(&self.state)
      .filter(|id| Some(*id) != previous_diagnostic);
    let sync_pending =
      synchronize_committed(&mut self.state, config, diagnostic);

    tracing::debug!(
      elapsed_us = started.elapsed().as_micros() as u64,
      geometry_changed,
      sync_pending,
      "Transaction committed"
    );
    Ok(Committed {
      value,
      sync_pending,
    })
  }

  /// Restores the checkpoint on rejection, or records and publishes the
  /// accepted model changes before any synchronization is attempted.
  fn commit_model<T>(
    &mut self,
    config: &mut UserConfig,
    reason: String,
    operation: impl FnOnce(&mut Self, &mut UserConfig) -> anyhow::Result<T>,
  ) -> anyhow::Result<(T, bool)> {
    let checkpoint =
      TreeCheckpoint::capture(&self.state.root_container.clone().into())?;
    let before = LayoutSnapshot::capture(&self.state);
    let memory = self.state.layout_memory.clone();
    let pending = self.state.pending_sync.clone();
    let ignored = self.state.ignored_windows.clone();
    let recent = self.state.recent_workspace_name.clone();
    let bindings = self.state.binding_modes.clone();
    let paused = self.state.is_paused;
    let was_focus_synced = self.state.is_focus_synced;
    let removal_timestamp = self.state.unmanaged_or_minimized_timestamp;
    let old_config = config.clone();
    *self.state.buffered_events.borrow_mut() = Some(Vec::new());
    let result = operation(self, config).and_then(|value| {
      layout::validate(&self.state.root_container.clone().into())?;
      Ok(value)
    });
    let events = self
      .state
      .buffered_events
      .borrow_mut()
      .take()
      .unwrap_or_default();
    let value = match result {
      Ok(value) => value,
      Err(error) => {
        checkpoint.restore();
        self.state.pending_sync = pending;
        self.state.ignored_windows = ignored;
        self.state.recent_workspace_name = recent;
        self.state.binding_modes = bindings;
        self.state.is_paused = paused;
        self.state.is_focus_synced = was_focus_synced;
        self.state.unmanaged_or_minimized_timestamp = removal_timestamp;
        self.state.layout_memory = memory;
        self
          .state
          .layout_memory
          .diagnose(reason.clone(), format!("rolled back: {error:#}"));
        *config = old_config;
        tracing::error!(operation = %reason, "Layout transaction rolled back: {error:#}");
        return Err(error);
      }
    };
    drop(memory);
    drop(old_config);

    let after = LayoutSnapshot::capture(&self.state);
    let geometry_changed =
      before.geometry_signature() != after.geometry_signature();
    let dragging = (geometry_changed
      || config.value.general.remember_window_layout)
      && self
        .state
        .windows()
        .iter()
        .any(|w| w.active_drag().is_some());
    if geometry_changed && !dragging {
      // Redraw from the committed tree, never a removed split.
      for layout in &after.workspaces {
        if before.workspaces.iter().find(|w| w.name == layout.name)
          != Some(layout)
        {
          if let Some(workspace) =
            self.state.workspace_by_name(&layout.name)
          {
            self.state.pending_sync.queue_container_to_redraw(workspace);
          }
        }
      }
    }

    let memory = &mut self.state.layout_memory;
    if !config.value.general.remember_window_layout {
      memory.undo.clear();
      memory.redo.clear();
      memory.drag_before = None;
      memory.dirty_since = None;
      memory.saved = None;
      memory.deferred.clear();
      memory.temporary.clear();
      memory.unresolved.clear();
    } else if dragging {
      memory.drag_before.get_or_insert(before.into());
    } else if let Some(drag_before) = memory.drag_before.take() {
      memory.record(drag_before, &after, reason);
    } else {
      memory.record_prechecked(
        before.into(),
        &after,
        reason,
        geometry_changed,
      );
    }
    for event in events {
      self.state.emit_event(event);
    }
    Ok((value, geometry_changed))
  }
}

/// Identifies the newest history record so a sync attempt can only
/// annotate the transaction that created it.
fn latest_diagnostic(state: &WmState) -> Option<Uuid> {
  state
    .layout_memory
    .history
    .back()
    .map(|record| record.transaction_id)
}

/// Attempts queued effects without changing the model result.
fn synchronize_committed(
  state: &mut WmState,
  config: &UserConfig,
  diagnostic: Option<Uuid>,
) -> bool {
  if !state.is_paused && state.pending_sync.has_changes() {
    let error = platform_sync(state, config).err().map(|error| {
      tracing::warn!(error = %format!("{error:#}"), "Committed layout could not synchronize with native windows");
      state.layout_memory.error = Some(error.to_string());
      error.to_string()
    });

    let memory = &mut state.layout_memory;
    if let Some(record) = memory
      .history
      .back_mut()
      .filter(|record| Some(record.transaction_id) == diagnostic)
    {
      record.sync_errors.extend(error.or_else(|| {
        memory
          .global_sync_failure
          .as_ref()
          .map(|failure| failure.error.clone())
      }));
      record.sync_errors.extend(
        memory
          .sync_failures
          .values()
          .map(|failure| failure.error.clone()),
      );
      record
        .sync_errors
        .extend(memory.sync_tasks.failures.iter().map(
          |((id, operation), failure)| {
            format!("{id} {operation:?}: {}", failure.error)
          },
        ));
    }
  }
  state.has_pending_platform_sync()
}

#[cfg(test)]
mod tests {
  use wm_common::WmEvent;

  use crate::{
    layout_integration_tests::{fixture, manager},
    layout_memory::LayoutSnapshot,
    traits::TilingSizeGetters,
  };

  #[test]
  fn failed_validation_rolls_back_before_sync_and_discards_events() {
    let (mut state, mut config, _, _, a, _) = fixture();
    state.test_finish_initialization();
    let mut wm = manager(state);
    let before = LayoutSnapshot::capture(&wm.state);
    let before_size = a.tiling_size().to_bits();
    let before_config = config.value_str.clone();

    let outcome = wm.transaction(
      &mut config,
      "invalid geometry".into(),
      |wm, config| {
        a.set_tiling_size(f32::NAN);
        config.value_str = "uncommitted source".into();
        wm.state.pending_sync.queue_focus_change();
        wm.state
          .emit_event(WmEvent::PauseChanged { is_paused: false });
        Ok(())
      },
    );

    assert!(outcome
      .unwrap_err()
      .to_string()
      .contains("Invalid tiling size"));
    assert_eq!(LayoutSnapshot::capture(&wm.state), before);
    assert_eq!(a.tiling_size().to_bits(), before_size);
    assert_eq!(config.value_str, before_config);
    assert!(!wm.state.pending_sync.has_changes());
    assert_eq!(wm.state.test_platform_sync.attempts, 0);
    assert!(wm.state.layout_memory.undo.is_empty());
    assert!(wm.event_rx.try_recv().is_err());
  }
}
