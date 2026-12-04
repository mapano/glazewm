use std::collections::HashMap;

use uuid::Uuid;

use crate::{
  models::{Container, Workspace},
  traits::CommonGetters,
};

#[derive(Clone, Debug, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct PendingSync {
  pub(super) released_windows: Vec<ReleasedWindow>,
  reload_resets: HashMap<Uuid, ReloadReset>,
  deferred_reload_commands: Vec<wm_common::InvokeCommand>,
  #[cfg(target_os = "windows")]
  pub reclassify_games: bool,
  windows_to_minimize: HashMap<Uuid, crate::models::WindowContainer>,
  /// Containers (and their descendants) that have a pending redraw.
  containers_to_redraw: HashMap<Uuid, Container>,

  /// Workspaces where z-order should be updated. Windows that match the
  /// focused window's state should be brought to the front.
  workspaces_to_reorder: Vec<Workspace>,

  /// Workspace transition that should be animated during the next redraw.
  workspace_transition: Option<WorkspaceTransition>,

  /// Whether native focus should be reassigned to the WM's focused
  /// container.
  needs_focus_update: bool,
  /// IPC describes committed logical focus, independently of OS
  /// acknowledgement.
  needs_focus_notification: bool,
  /// Persists after redraw/animation acknowledgement to reject older
  /// focus.
  pub workspace_focus_requested_at: Option<std::time::Instant>,
  /// At most one corrective request per workspace selection. Repeated
  /// foreground grabs must not create an endless focus tug-of-war.
  pub corrected_background_focus: bool,

  /// Whether window effect for the focused window should be updated.
  needs_focused_effect_update: bool,

  /// Whether window effects for all windows should be updated.
  needs_all_effects_update: bool,

  /// Whether to jump the cursor to the focused container (if enabled in
  /// user config).
  needs_cursor_jump: bool,
}

#[derive(Clone, Debug)]
pub struct ReleasedWindow {
  pub window: crate::models::WindowContainer,
  pub restore_frame: Option<wm_platform::Rect>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReloadReset {
  pub visibility: bool,
  pub taskbar: bool,
  pub border: bool,
}

#[derive(Clone, Debug)]
pub struct WorkspaceTransition {
  pub entering: Workspace,
  pub leaving: Workspace,
}

impl PendingSync {
  pub fn has_changes(&self) -> bool {
    !self.deferred_reload_commands.is_empty()
      || !self.reload_resets.is_empty()
      || !self.released_windows.is_empty()
      || !self.windows_to_minimize.is_empty()
      || !self.containers_to_redraw.is_empty()
      || !self.workspaces_to_reorder.is_empty()
      || self.workspace_transition.is_some()
      || self.needs_focus_update
      || self.needs_focus_notification
      || self.needs_focused_effect_update
      || self.needs_all_effects_update
      || self.needs_cursor_jump
  }

  #[cfg(test)]
  pub fn clear(&mut self) -> &mut Self {
    self.reload_resets.clear();
    self.released_windows.clear();
    self.deferred_reload_commands.clear();
    self.reset_after_pause()
  }

  /// Discards stale desktop activity and keeps work accepted by reload.
  pub fn reset_after_pause(&mut self) -> &mut Self {
    self.windows_to_minimize.clear();
    self.containers_to_redraw.clear();
    self.workspaces_to_reorder.clear();
    self.workspace_transition = None;
    self.needs_focus_update = false;
    self.needs_focus_notification = false;
    self.needs_focused_effect_update = false;
    self.needs_all_effects_update = false;
    self.needs_cursor_jump = false;
    self
  }

  pub fn queue_reload_reset(&mut self, id: Uuid, reset: ReloadReset) {
    let pending = self.reload_resets.entry(id).or_default();
    pending.visibility |= reset.visibility;
    pending.taskbar |= reset.taskbar;
    pending.border |= reset.border;
  }

  pub fn reload_resets(&self) -> &HashMap<Uuid, ReloadReset> {
    &self.reload_resets
  }

  pub fn acknowledge_reload_reset(&mut self, id: Uuid) {
    self.reload_resets.remove(&id);
  }

  pub fn defer_reload_commands(
    &mut self,
    commands: Vec<wm_common::InvokeCommand>,
  ) {
    self.deferred_reload_commands = commands;
  }

  pub fn take_reload_commands(&mut self) -> Vec<wm_common::InvokeCommand> {
    std::mem::take(&mut self.deferred_reload_commands)
  }

  #[cfg(target_os = "windows")]
  pub fn has_reload_commands(&self) -> bool {
    !self.deferred_reload_commands.is_empty()
  }

  pub fn queue_container_to_redraw<T>(&mut self, container: T) -> &mut Self
  where
    T: Into<Container>,
  {
    let container: Container = container.into();
    self.containers_to_redraw.insert(container.id(), container);
    self
  }

  pub fn queue_minimize(
    &mut self,
    window: crate::models::WindowContainer,
  ) {
    self.windows_to_minimize.insert(window.id(), window);
  }

  /// Acknowledges one completed minimize without losing unrelated work.
  pub fn acknowledge_minimize(&mut self, id: Uuid) {
    self.windows_to_minimize.remove(&id);
  }

  /// Clears only completed ephemeral work, retaining focus/minimize
  /// retries.
  pub fn acknowledge_effects(&mut self) {
    self.needs_focused_effect_update = false;
    self.needs_all_effects_update = false;
    self.needs_cursor_jump = false;
  }

  /// Acknowledges native focus independently of other pending operations.
  pub fn acknowledge_focus(&mut self) {
    self.needs_focus_update = false;
  }

  /// Removes completed redraw work before focus synchronization can fail.
  pub fn acknowledge_redraw(&mut self) {
    self.containers_to_redraw.clear();
    self.workspaces_to_reorder.clear();
    self.workspace_transition = None;
  }

  pub fn windows_to_minimize(
    &self,
  ) -> impl Iterator<Item = &crate::models::WindowContainer> {
    self.windows_to_minimize.values()
  }

  pub fn queue_containers_to_redraw<I, T>(
    &mut self,
    containers: I,
  ) -> &mut Self
  where
    I: IntoIterator<Item = T>,
    T: Into<Container>,
  {
    for container in containers {
      let container: Container = container.into();
      self.containers_to_redraw.insert(container.id(), container);
    }

    self
  }

  pub fn dequeue_container_from_redraw<T>(
    &mut self,
    container: T,
  ) -> &mut Self
  where
    T: Into<Container>,
  {
    self.containers_to_redraw.remove(&container.into().id());
    self
  }

  pub fn queue_workspace_to_reorder(
    &mut self,
    workspace: Workspace,
  ) -> &mut Self {
    self.workspaces_to_reorder.push(workspace);
    self
  }

  pub fn queue_workspace_transition(
    &mut self,
    leaving: Workspace,
    entering: Workspace,
  ) -> &mut Self {
    if leaving.id() != entering.id() {
      self.workspace_focus_requested_at = Some(std::time::Instant::now());
      self.corrected_background_focus = false;
      self.workspace_transition =
        Some(WorkspaceTransition { entering, leaving });
    }

    self
  }

  pub fn queue_focus_change(&mut self) -> &mut Self {
    self.needs_focus_update = true;
    self.needs_focus_notification = true;
    self
  }

  /// Retries the same native focus without republishing a logical change.
  pub fn queue_focus_retry(&mut self) {
    self.needs_focus_update = true;
  }

  /// Whether subscribers still need the committed logical focus.
  pub fn needs_focus_notification(&self) -> bool {
    self.needs_focus_notification
  }

  /// Acknowledges publication without cancelling native focus retries.
  pub fn acknowledge_focus_notification(&mut self) {
    self.needs_focus_notification = false;
  }

  pub fn queue_focused_effect_update(&mut self) -> &mut Self {
    self.needs_focused_effect_update = true;
    self
  }

  pub fn queue_all_effects_update(&mut self) -> &mut Self {
    self.needs_all_effects_update = true;
    self
  }

  pub fn queue_cursor_jump(&mut self) -> &mut Self {
    self.needs_cursor_jump = true;
    self
  }

  pub fn needs_focus_update(&self) -> bool {
    self.needs_focus_update
  }

  pub fn needs_focused_effect_update(&self) -> bool {
    self.needs_focused_effect_update
  }

  pub fn needs_all_effects_update(&self) -> bool {
    self.needs_all_effects_update
  }

  pub fn needs_cursor_jump(&self) -> bool {
    self.needs_cursor_jump
  }

  pub fn containers_to_redraw(&self) -> &HashMap<Uuid, Container> {
    &self.containers_to_redraw
  }

  pub fn workspaces_to_reorder(&self) -> &Vec<Workspace> {
    &self.workspaces_to_reorder
  }

  pub fn workspace_transition(&self) -> Option<&WorkspaceTransition> {
    self.workspace_transition.as_ref()
  }
}
