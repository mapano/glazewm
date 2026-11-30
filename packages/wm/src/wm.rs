use anyhow::{bail, Context};
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wm_common::TitleBarVisibility;
use wm_common::{
  FloatingStateConfig, FullscreenStateConfig, InvokeCommand, WindowState,
  WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{
  Dispatcher, LengthValue, PlatformEvent, RectDelta, WindowEvent,
};

use crate::{
  commands::{
    container::{
      focus_container_by_id, focus_in_direction, set_tiling_direction,
      toggle_tiling_direction,
    },
    general::{
      cycle_focus, disable_binding_mode, enable_binding_mode,
      platform_sync, reload_config, shell_exec, toggle_pause,
    },
    monitor::focus_monitor,
    window::{
      ignore_window, move_window_in_direction, move_window_to_workspace,
      resize_window, set_window_position, set_window_size,
      update_window_state, WindowPositionTarget,
    },
    workspace::{
      focus_workspace, move_workspace_in_direction,
      update_workspace_config,
    },
  },
  events::{
    handle_display_settings_changed, handle_mouse_move,
    handle_window_destroyed, handle_window_focused, handle_window_hidden,
    handle_window_minimize_ended, handle_window_minimized,
    handle_window_moved_or_resized, handle_window_shown,
    handle_window_title_changed,
  },
  ipc_server::IpcServer,
  models::{Container, WorkspaceTarget},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub struct WindowManager {
  pub event_rx: mpsc::UnboundedReceiver<WmEvent>,
  pub exit_rx: mpsc::UnboundedReceiver<()>,
  pub state: WmState,
  pub unmanaged_event_summary: crate::diagnostics::UnmanagedEventSummary,
}

impl WindowManager {
  pub fn new(
    config: &mut UserConfig,
    dispatcher: Dispatcher,
  ) -> anyhow::Result<Self> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (exit_tx, exit_rx) = mpsc::unbounded_channel();

    let mut state = WmState::new(dispatcher, event_tx, exit_tx);
    #[cfg(target_os = "windows")]
    if let Err(error) = state.game_desktop.refresh(&config.value.general.game_desktop) {
      state.game_desktop.report(&error);
    }
    state.populate(config)?;
    state.layout_memory.load(config);
    if let Some(saved) = state.layout_memory.saved.clone() {
      let memory = state.layout_memory.clone();
      let pending = state.pending_sync.clone();
      let checkpoint = crate::layout::TreeCheckpoint::capture(
        &state.root_container.clone().into(),
      )?;
      let restored =
        crate::layout_memory::restore(&saved, &mut state, config)
          .and_then(|()| {
            crate::layout::validate(&state.root_container.clone().into())
          });
      if let Err(error) = restored {
        checkpoint.restore();
        state.layout_memory = memory;
        state.pending_sync = pending;
        state.layout_memory.error = Some(error.to_string());
        state.layout_memory.protect_file = true;
      }
    }

    // Hooks are already collecting events. Reconcile windows created or
    // destroyed during enumeration before the first desktop sync.
    state.cleanup_invalid_windows()?;
    for native in state.dispatcher.visible_windows()? {
      if state.window_from_native(&native).is_none()
        && !state.ignored_windows.contains(&native)
      {
        crate::commands::window::manage_window(
          native, None, &mut state, config,
        )?;
      }
    }
    crate::layout::validate(&state.root_container.clone().into())?;
    if let Err(error) = platform_sync(&mut state, config) {
      state.layout_memory.error = Some(error.to_string());
      tracing::warn!("Initial layout sync will be retried: {error}");
    }

    Ok(Self {
      event_rx,
      exit_rx,
      state,
      unmanaged_event_summary: Default::default(),
    })
  }

  pub fn process_event(
    &mut self,
    event: PlatformEvent,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let mut observer = crate::event_preparation::NativeObserver(
      self.state.dispatcher.clone(),
    );
    self.process_observed_event(
      event,
      config,
      &mut observer,
      std::time::Instant::now(),
    )
  }

  /// Uses the same prepared-event path with native or injected
  /// observations.
  pub(crate) fn process_observed_event(
    &mut self,
    event: PlatformEvent,
    config: &mut UserConfig,
    observer: &mut impl crate::event_preparation::Observer,
    now: std::time::Instant,
  ) -> anyhow::Result<()> {
    // Destruction must invalidate ignores even when desktop isolation/paused
    // handling suppresses the rest of the event. HWNDs can be reused quickly.
    if let PlatformEvent::Window(WindowEvent::Destroyed { window_id, .. }) = &event {
      self.state.ignored_windows.remove_id(*window_id);
    }
    #[cfg(target_os = "windows")]
    if crate::game_desktop::suppress_event(&event, &mut self.state, config) {
      return Ok(());
    }
    // Keybindings enter through process_commands and own their
    // transaction.
    if matches!(event, PlatformEvent::Keybinding(_))
      || self.state.is_paused
    {
      return self.process_event_inner(event, config, Default::default());
    }
    let (decision, reads) = crate::event_preparation::prepare(
      &event,
      &self.state,
      config,
      observer,
      now,
    );
    let unmanaged_move = matches!(&event,
      PlatformEvent::Window(WindowEvent::MovedOrResized { window, .. })
        if self.state.window_from_native(window).is_none());
    if unmanaged_move {
      if let PlatformEvent::Window(WindowEvent::MovedOrResized {
        window,
        ..
      }) = &event
      {
        self.unmanaged_event_summary.record(window.id(), now);
      }
    } else if matches!(event, PlatformEvent::Window(_))
      && !(matches!(
        event,
        PlatformEvent::Window(WindowEvent::MovedOrResized { .. })
      ) && matches!(
        decision,
        crate::event_preparation::Decision::NoChange
      ))
    {
      tracing::debug!(?event, frame = ?reads.frame, visible = ?reads.visible,
        foreground = ?reads.foreground, maximized = ?reads.maximized,
        transaction_required = matches!(decision, crate::event_preparation::Decision::Transaction),
        "Prepared window observation");
    }
    if !matches!(decision, crate::event_preparation::Decision::Transaction)
    {
      crate::event_preparation::apply(decision, &mut self.state);
      return Ok(());
    }
    let reason = format!("{event:?}");
    self.transaction(config, reason, |wm, config| {
      wm.process_event_inner(event, config, reads)
    })
  }

  /// Reference path for differential tests: always takes the full
  /// transaction.
  #[cfg(test)]
  pub(crate) fn process_reference_event(
    &mut self,
    event: PlatformEvent,
    config: &mut UserConfig,
    observer: &mut impl crate::event_preparation::Observer,
  ) -> anyhow::Result<()> {
    let (_, reads) = crate::event_preparation::prepare(
      &event,
      &self.state,
      config,
      observer,
      std::time::Instant::now(),
    );
    self.transaction(config, "reference event".into(), |wm, config| {
      wm.process_event_inner(event, config, reads)
    })
  }

  /// Applies a mutation, validates it, then publishes and synchronizes.
  pub fn cleanup_invalid_windows(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    self.transaction(config, "cleanup-invalid-windows".into(), |wm, _| {
      wm.state.cleanup_invalid_windows()
    })?;
    #[cfg(not(test))]
    {
      #[cfg(target_os = "windows")]
      {
        self.state.game_desktop.refresh(&config.value.general.game_desktop)?;
        if self.state.game_desktop.suspended { return Ok(()); }
      }
      // WinEvent delivery and shell ownership are not atomic at app startup.
      // Reconcile visible candidates every existing cleanup tick (5 seconds),
      // using the SAME admission guards/rules, never a force-manage bypass.
      let candidates = self.state.dispatcher.visible_windows()?.into_iter()
        .filter(|window| window.is_visible().ok() == Some(true))
        .collect::<Vec<_>>();
      self.reconcile_unmanaged_windows(candidates, config, |window, state, config| {
        crate::commands::window::manage_window(window, None, state, config)
      })?;
    }
    Ok(())
  }

  pub(crate) fn reconcile_unmanaged_windows(
    &mut self,
    candidates: Vec<wm_platform::NativeWindow>,
    config: &mut UserConfig,
    mut admit: impl FnMut(wm_platform::NativeWindow, &mut WmState, &mut UserConfig) -> anyhow::Result<()>,
  ) -> anyhow::Result<()> {
    if self.state.is_paused { return Ok(()); }
    #[cfg(target_os = "windows")]
    if self.state.game_desktop.suspended { return Ok(()); }
    for native in candidates {
      if self.state.window_from_native(&native).is_some()
        || self.state.ignored_windows.contains(&native) { continue; }
      // A failed candidate rolls back independently; it cannot lose another
      // application's successful recovery or published WindowManaged event.
      if let Err(error) = self.transaction(config, "reconcile-unmanaged-window".into(), |wm, config| {
        admit(native.clone(), &mut wm.state, config)
      }) {
        tracing::warn!(hwnd = native.id().0, error = %error,
          "Window admission reconciliation failed; will retry on next cleanup");
      }
    }
    Ok(())
  }

  /// Applies a mutation, validates it, then publishes and synchronizes.
  pub(crate) fn transaction<T>(
    &mut self,
    config: &mut UserConfig,
    reason: String,
    operation: impl FnOnce(&mut Self, &mut UserConfig) -> anyhow::Result<T>,
  ) -> anyhow::Result<T> {
    let started = std::time::Instant::now();
    let span = tracing::debug_span!("layout_transaction", transaction_id = %Uuid::new_v4(), reason = %reason);
    let _entered = span.enter();
    tracing::debug!("Transaction started");
    let checkpoint = crate::layout::TreeCheckpoint::capture(
      &self.state.root_container.clone().into(),
    )?;
    let before =
      crate::layout_memory::LayoutSnapshot::capture(&self.state);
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
      crate::layout::validate(&self.state.root_container.clone().into())?;
      Ok(value)
    });
    let events = self
      .state
      .buffered_events
      .borrow_mut()
      .take()
      .unwrap_or_default();
    match result {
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
        Err(error)
      }
      Ok(value) => {
        drop(memory);
        drop(old_config);
        let after =
          crate::layout_memory::LayoutSnapshot::capture(&self.state);
        let geometry_changed =
          before.geometry_signature() != after.geometry_signature();
        if geometry_changed
          && !self
            .state
            .windows()
            .iter()
            .any(|w| w.active_drag().is_some())
        {
          // Redraw from the committed tree, never a removed split.
          for layout in &after.workspaces {
            if before.workspaces.iter().find(|w| w.name == layout.name)
              != Some(layout)
            {
              if let Some(workspace) =
                self.state.workspace_by_name(&layout.name)
              {
                self
                  .state
                  .pending_sync
                  .queue_container_to_redraw(workspace);
              }
            }
          }
        }
        if !config.value.general.remember_window_layout {
          self.state.layout_memory.undo.clear();
          self.state.layout_memory.redo.clear();
          self.state.layout_memory.drag_before = None;
          self.state.layout_memory.dirty_since = None;
          self.state.layout_memory.saved = None;
          self.state.layout_memory.deferred.clear();
          self.state.layout_memory.temporary.clear();
          self.state.layout_memory.unresolved.clear();
        } else if self
          .state
          .windows()
          .iter()
          .any(|w| w.active_drag().is_some())
        {
          self
            .state
            .layout_memory
            .drag_before
            .get_or_insert(before.into());
        } else {
          let drag_before = self.state.layout_memory.drag_before.take();
          if let Some(drag_before) = drag_before {
            self.state.layout_memory.record(drag_before, &after, reason);
          } else {
            self.state.layout_memory.record_prechecked(
              before.into(),
              &after,
              reason,
              geometry_changed,
            );
          }
        }
        for event in events {
          self.state.emit_event(event);
        }
        if !self.state.is_paused && self.state.pending_sync.has_changes() {
          let sync = platform_sync(&mut self.state, config);
          let mut errors = self
            .state
            .layout_memory
            .sync_failures
            .values()
            .map(|failure| failure.error.clone())
            .collect::<Vec<_>>();
          errors.extend(
            self.state.layout_memory.sync_tasks.failures.iter().map(
              |((id, operation), failure)| {
                format!("{id} {operation:?}: {}", failure.error)
              },
            ),
          );
          if let Err(error) = &sync {
            tracing::warn!(error = %format!("{error:#}"), "Committed layout could not synchronize with native windows");
            errors.push(error.to_string());
            self.state.layout_memory.error = Some(error.to_string());
          }
          if let Some(diagnostic) =
            self.state.layout_memory.history.back_mut()
          {
            diagnostic.sync_errors = errors;
          }
          sync?;
        }
        tracing::debug!(
          elapsed_us = started.elapsed().as_micros() as u64,
          geometry_changed,
          "Transaction committed"
        );
        Ok(value)
      }
    }
  }

  fn process_event_inner(
    &mut self,
    event: PlatformEvent,
    config: &mut UserConfig,
    reads: crate::event_preparation::Reads,
  ) -> anyhow::Result<()> {
    let state = &mut self.state;
    if state.is_paused && !matches!(event, PlatformEvent::Keybinding(_)) {
      match &event {
        PlatformEvent::Window(WindowEvent::Destroyed {
          window_id,
          ..
        }) => {
          state
            .layout_memory
            .paused_liveness
            .insert(window_id.0 as i64, false);
        }
        PlatformEvent::Window(WindowEvent::Shown { window, .. }) => {
          state
            .layout_memory
            .paused_liveness
            .insert(window.id().0 as i64, true);
        }
        _ => {}
      }
      // Reconcile against the OS once on resume, never replay stale moves.
      return Ok(());
    }

    match event {
      PlatformEvent::DisplaySettingsChanged => {
        handle_display_settings_changed(state, config)
      }
      PlatformEvent::Keybinding(keybinding_event) => {
        // Find the keybinding config that matches this keybinding.
        let commands = config
          .active_keybinding_configs(
            &self.state.binding_modes,
            self.state.is_paused,
          )
          .find(|kb_config| {
            kb_config.bindings.contains(&keybinding_event.0)
          })
          .map(|kb_config| kb_config.commands.clone());

        if let Some(commands) = commands {
          #[cfg(target_os = "windows")]
          if self.state.game_desktop.suspended
            && !(self.state.game_desktop.on_games && crate::game_desktop::workspace_return_target(&commands).is_some())
            && !commands.iter().all(|command| matches!(
            command, InvokeCommand::WmToggleGameDesktop | InvokeCommand::WmExit | InvokeCommand::WmReloadConfig
          )) { return Ok(()); }
          self.process_commands(&commands, None, config)?;
        }

        // Return early since we don't want to redraw twice.
        return Ok(());
      }
      PlatformEvent::Mouse(event) => {
        handle_mouse_move(&event, state, config)
      }
      PlatformEvent::Window(window_event) => match window_event {
        WindowEvent::Focused {
          window,
          notification,
        } => handle_window_focused(
          &window,
          state,
          config,
          reads.foreground,
          notification.focus_evidence(),
          reads.visible,
        ),
        WindowEvent::Shown {
          window,
          is_cloak_event,
          ..
        } => handle_window_shown(window, is_cloak_event, state, config),
        WindowEvent::Hidden {
          window,
          is_cloak_event,
          ..
        } => handle_window_hidden(&window, is_cloak_event, state, config),
        WindowEvent::MovedOrResized {
          window,
          is_interactive_start,
          is_interactive_end,
          ..
        } => handle_window_moved_or_resized(
          &window,
          is_interactive_start,
          is_interactive_end,
          state,
          config,
          reads,
        ),
        WindowEvent::Minimized { window, .. } => {
          handle_window_minimized(&window, state, config)
        }
        WindowEvent::MinimizeEnded { window, .. } => {
          handle_window_minimize_ended(&window, state, config)
        }
        WindowEvent::TitleChanged { window, .. } => {
          handle_window_title_changed(&window, state, config, reads.title)
        }
        WindowEvent::Destroyed { window_id, .. } => {
          handle_window_destroyed(window_id, state)
        }
      },
    }?;

    Ok(())
  }

  pub fn process_commands(
    &mut self,
    commands: &Vec<InvokeCommand>,
    subject_container_id: Option<Uuid>,
    config: &mut UserConfig,
  ) -> anyhow::Result<Uuid> {
    let mut same_workspace_return = false;
    #[cfg(target_os = "windows")]
    if commands == &vec![InvokeCommand::WmToggleGameDesktop] {
      crate::game_desktop::toggle(&mut self.state, config)?;
      return Ok(self.state.root_container.id());
    }
    #[cfg(target_os = "windows")]
    {
      if let Err(error) = self.state.game_desktop.refresh(&config.value.general.game_desktop) {
        self.state.game_desktop.report(&error);
      }
      if self.state.game_desktop.on_games {
        if let Some(name) = crate::game_desktop::workspace_return_target(commands) {
          anyhow::ensure!(config.value.workspaces.iter().any(|workspace| workspace.name == name)
            || self.state.workspace_by_name(name).is_some(), "Unknown workspace: {name}");
          same_workspace_return = self.state.focused_container().and_then(|container| container.workspace())
            .is_some_and(|workspace| workspace.config().name == name);
          crate::game_desktop::return_to_work(&mut self.state, config)?;
        }
      }
      anyhow::ensure!(!self.state.game_desktop.suspended || commands.iter().all(|command| matches!(
        command, InvokeCommand::WmExit | InvokeCommand::WmReloadConfig
      )), "GlazeWM commands are suspended on the games desktop; use wm-toggle-game-desktop to return.");
    }
    self.transaction(config, format!("{commands:?}"), |wm, config| {
      // Explicit commands may retry; automatic events must respect
      // backoff.
      wm.state.layout_memory.global_sync_failure = None;
      // An explicit target on Games must select that workspace even when
      // toggle_workspace_on_refocus is enabled for ordinary Work shortcuts.
      let result = if same_workspace_return {
        wm.state.pending_sync.queue_focus_change();
        wm.state.root_container.id()
      } else {
        wm.process_commands_inner(commands, subject_container_id, config)?
      };
      if commands.iter().any(|command| {
        matches!(
          command,
          InvokeCommand::Focus(_) | InvokeCommand::WmCycleFocus { .. }
        )
      }) {
        wm.state.pending_sync.corrected_background_focus = false;
        wm.state.pending_sync.workspace_focus_requested_at =
          Some(std::time::Instant::now());
        if let Some(target) = wm.state.focused_container() {
          wm.state
            .layout_memory
            .sync_tasks
            .failures
            .remove(&(target.id(), crate::sync_tasks::Operation::Focus));
        }
      }
      Ok(result)
    })
  }

  fn process_commands_inner(
    &mut self,
    commands: &Vec<InvokeCommand>,
    subject_container_id: Option<Uuid>,
    config: &mut UserConfig,
  ) -> anyhow::Result<Uuid> {
    let state = &mut self.state;
    if commands == &vec![InvokeCommand::WmApplyWindowRules]
      && subject_container_id.is_none()
    {
      for window in state.windows() {
        window.set_done_window_rules(Vec::new());
        crate::commands::window::run_window_rules(
          window,
          &wm_common::WindowRuleEvent::Manage,
          state,
          config,
        )?;
      }
      return Ok(
        state
          .focused_container()
          .context("No focused container.")?
          .id(),
      );
    }

    // Get the container to run WM commands with.
    let subject_container = match subject_container_id {
      Some(id) => state.container_by_id(id).with_context(|| {
        format!("No container found with the given ID '{id}'.")
      })?,
      None => state
        .focused_container()
        .context("No subject container for command.")?,
    };

    let new_subject_container_id = WindowManager::run_commands(
      commands,
      subject_container,
      state,
      config,
    )?;

    Ok(new_subject_container_id)
  }

  pub fn run_commands(
    commands: &Vec<InvokeCommand>,
    subject_container: Container,
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<Uuid> {
    let mut current_subject_container = subject_container;

    for command in commands {
      WindowManager::run_command(
        command,
        current_subject_container.clone(),
        state,
        config,
      )?;

      // Update the subject container in case the container type changes.
      // For example, when going from a tiling to a floating window.
      current_subject_container =
        if current_subject_container.is_detached() {
          match state.container_by_id(current_subject_container.id()) {
            Some(container) => container,
            None => break,
          }
        } else {
          current_subject_container
        }
    }

    Ok(current_subject_container.id())
  }

  #[allow(clippy::too_many_lines)]
  pub fn run_command(
    command: &InvokeCommand,
    subject_container: Container,
    state: &mut WmState,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // No-op if WM is currently paused.
    if state.is_paused && *command != InvokeCommand::WmTogglePause {
      return Ok(());
    }

    if subject_container.is_detached() {
      bail!("Cannot run command because subject container is detached.");
    }
    let changes_geometry = matches!(
      command,
      InvokeCommand::Move(_)
        | InvokeCommand::MoveWorkspace { .. }
        | InvokeCommand::Resize(_)
        | InvokeCommand::Size(_)
        | InvokeCommand::Position(_)
        | InvokeCommand::ToggleTilingDirection
        | InvokeCommand::SetTilingDirection { .. }
        | InvokeCommand::SetTiling
        | InvokeCommand::ToggleTiling
        | InvokeCommand::SetFloating { .. }
        | InvokeCommand::ToggleFloating { .. }
    );
    if changes_geometry
      && (!subject_container.is_non_tiling_window()
        || matches!(
          command,
          InvokeCommand::SetTiling
            | InvokeCommand::ToggleTiling
            | InvokeCommand::ToggleFloating { .. }
        ))
      && subject_container
        .workspace()
        .is_some_and(|w| w.is_layout_locked())
    {
      bail!("Workspace layout is locked.");
    }

    match &command {
      InvokeCommand::WmApplyWindowRules => {
        let window = subject_container.as_window_container()?;
        window.set_done_window_rules(Vec::new());
        crate::commands::window::run_window_rules(
          window,
          &wm_common::WindowRuleEvent::Manage,
          state,
          config,
        )?;
        Ok(())
      }
      InvokeCommand::WmToggleGameDesktop => {
        #[cfg(target_os = "windows")]
        { crate::game_desktop::toggle(state, config) }
        #[cfg(not(target_os = "windows"))]
        { anyhow::bail!("Native game desktops are only available on Windows.") }
      }
      InvokeCommand::WmLayoutUndo | InvokeCommand::WmLayoutRedo => {
        anyhow::ensure!(
          config.value.general.remember_window_layout,
          "Layout history is disabled."
        );
        let current = crate::layout_memory::LayoutSnapshot::capture(state);
        let undo = matches!(command, InvokeCommand::WmLayoutUndo);
        let snapshot = if undo {
          state.layout_memory.undo.pop_back()
        } else {
          state.layout_memory.redo.pop_back()
        };
        if let Some(snapshot) = snapshot {
          crate::layout_memory::restore(&snapshot, state, config)?;
          if undo {
            state.layout_memory.redo.push_back(current.into());
          } else {
            state.layout_memory.undo.push_back(current.into());
          }
          state.layout_memory.replaying = true;
        }
        Ok(())
      }
      InvokeCommand::WmLayoutSave => Self::save_layout(state, config),
      InvokeCommand::WmLayoutRestore => {
        anyhow::ensure!(
          config.value.general.remember_window_layout,
          "Layout restoration is disabled."
        );
        let snapshot = state
          .layout_memory
          .saved
          .clone()
          .context("No valid saved layout.")?;
        crate::layout_memory::restore(&snapshot, state, config)
      }
      InvokeCommand::WmToggleLayoutLock => {
        let workspace =
          subject_container.workspace().context("No workspace.")?;
        workspace.set_layout_locked(!workspace.is_layout_locked())?;
        state.pending_sync.queue_container_to_redraw(workspace);
        Ok(())
      }
      InvokeCommand::Swap {
        direction,
        container_id,
      } => {
        let target = if let Some(id) = container_id {
          state
            .container_by_id(*id)
            .context("Swap target not found.")?
        } else {
          crate::commands::container::focus_in_direction(
            &subject_container,
            direction.as_ref().context("No direction.")?,
            state,
          )?;
          let target =
            state.focused_container().context("No swap target.")?;
          crate::commands::container::set_focused_descendant(
            &subject_container,
            None,
          );
          target
        };
        crate::commands::container::swap(&subject_container, &target)?;
        state
          .pending_sync
          .queue_container_to_redraw(state.root_container.clone());
        Ok(())
      }
      InvokeCommand::AdjustBorders(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            let args = args.clone();
            let border_delta = RectDelta::new(
              args.left.unwrap_or(LengthValue::from_px(0)),
              args.top.unwrap_or(LengthValue::from_px(0)),
              args.right.unwrap_or(LengthValue::from_px(0)),
              args.bottom.unwrap_or(LengthValue::from_px(0)),
            );

            window.set_border_delta(border_delta);
            state.pending_sync.queue_container_to_redraw(window);

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::Close => {
        match subject_container.as_window_container() {
          Ok(window) => {
            // Window handle might no longer be valid here.
            if let Err(err) = window.native().close() {
              warn!("Failed to close window: {:?}", err);
            }

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::Focus(args) => {
        if let Some(direction) = &args.direction {
          focus_in_direction(&subject_container, direction, state)?;
        }

        if let Some(direction) = &args.workspace_in_direction {
          focus_workspace(
            WorkspaceTarget::Direction(direction.clone()),
            state,
            config,
          )?;
        }

        if let Some(container_id) = &args.container_id {
          focus_container_by_id(container_id, state)?;
        }

        if let Some(name) = &args.workspace {
          focus_workspace(
            WorkspaceTarget::Name(name.clone()),
            state,
            config,
          )?;
        }

        if let Some(monitor_index) = &args.monitor {
          focus_monitor(*monitor_index, state, config)?;
        }

        if args.next_active_workspace {
          focus_workspace(WorkspaceTarget::NextActive, state, config)?;
        }

        if args.prev_active_workspace {
          focus_workspace(WorkspaceTarget::PreviousActive, state, config)?;
        }

        if args.next_workspace {
          focus_workspace(WorkspaceTarget::Next, state, config)?;
        }

        if args.prev_workspace {
          focus_workspace(WorkspaceTarget::Previous, state, config)?;
        }

        if args.recent_workspace {
          focus_workspace(WorkspaceTarget::Recent, state, config)?;
        }

        if args.next_active_workspace_on_monitor {
          focus_workspace(
            WorkspaceTarget::NextActiveInMonitor,
            state,
            config,
          )?;
        }

        if args.prev_active_workspace_on_monitor {
          focus_workspace(
            WorkspaceTarget::PreviousActiveInMonitor,
            state,
            config,
          )?;
        }

        Ok(())
      }
      InvokeCommand::Ignore => {
        match subject_container.as_window_container() {
          Ok(window) => ignore_window(window, state),
          _ => Ok(()),
        }
      }
      InvokeCommand::Move(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            if let Some(direction) = &args.direction {
              move_window_in_direction(
                window.clone(),
                direction,
                state,
                config,
              )?;
            }

            if let Some(direction) = &args.workspace_in_direction {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Direction(direction.clone()),
                state,
                config,
              )?;
            }

            if let Some(name) = &args.workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Name(name.clone()),
                state,
                config,
              )?;
            }

            if args.next_active_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::NextActive,
                state,
                config,
              )?;
            }

            if args.prev_active_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::PreviousActive,
                state,
                config,
              )?;
            }

            if args.next_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Next,
                state,
                config,
              )?;
            }

            if args.prev_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Previous,
                state,
                config,
              )?;
            }

            if args.recent_workspace {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::Recent,
                state,
                config,
              )?;
            }

            if args.next_active_workspace_on_monitor {
              move_window_to_workspace(
                window.clone(),
                WorkspaceTarget::NextActiveInMonitor,
                state,
                config,
              )?;
            }

            if args.prev_active_workspace_on_monitor {
              move_window_to_workspace(
                window,
                WorkspaceTarget::PreviousActiveInMonitor,
                state,
                config,
              )?;
            }
            Ok(())
          }

          _ => Ok(()),
        }
      }
      InvokeCommand::MoveWorkspace { direction } => {
        let workspace =
          subject_container.workspace().context("No workspace.")?;

        move_workspace_in_direction(&workspace, direction, state, config)
      }
      InvokeCommand::Position(args) => {
        match subject_container.as_window_container() {
          Ok(window) => {
            if args.centered {
              set_window_position(
                window,
                &WindowPositionTarget::Centered,
                state,
              )
            } else {
              set_window_position(
                window,
                &WindowPositionTarget::Coordinates(args.x_pos, args.y_pos),
                state,
              )
            }
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::UpdateWorkspaceConfig {
        workspace,
        new_config,
      } => {
        let workspace = if let Some(workspace_name) = workspace {
          state
            .workspace_by_name(workspace_name)
            .context("Workspace doesn't exist.")?
        } else {
          subject_container.workspace().context("No workspace.")?
        };
        update_workspace_config(&workspace, state, config, new_config)
      }
      InvokeCommand::Resize(args) => {
        match subject_container.as_window_container() {
          Ok(window) => resize_window(
            &window,
            args.width.clone(),
            args.height.clone(),
            state,
          ),
          _ => Ok(()),
        }
      }
      InvokeCommand::SetFloating {
        centered,
        shown_on_top,
        x_pos,
        y_pos,
        width,
        height,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let floating_defaults =
            &config.value.window_behavior.state_defaults.floating;
          let centered = centered.unwrap_or(floating_defaults.centered);

          let window = update_window_state(
            window.clone(),
            WindowState::Floating(FloatingStateConfig {
              centered,
              shown_on_top: shown_on_top
                .unwrap_or(floating_defaults.shown_on_top),
            }),
            state,
            config,
          )?;

          // Allow size and position to be set if window has not previously
          // been manually placed.
          if !window.has_custom_floating_placement() {
            if width.is_some() || height.is_some() {
              set_window_size(
                window.clone(),
                width.clone(),
                height.clone(),
                state,
              )?;
            }

            if centered {
              set_window_position(
                window,
                &WindowPositionTarget::Centered,
                state,
              )?;
            } else if x_pos.is_some() || y_pos.is_some() {
              set_window_position(
                window,
                &WindowPositionTarget::Coordinates(*x_pos, *y_pos),
                state,
              )?;
            }
          }

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::SetFullscreen {
        maximized,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let fullscreen_defaults =
            &config.value.window_behavior.state_defaults.fullscreen;

          update_window_state(
            window.clone(),
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized: maximized
                .unwrap_or(fullscreen_defaults.maximized),
              shown_on_top: shown_on_top
                .unwrap_or(fullscreen_defaults.shown_on_top),
            }),
            state,
            config,
          )?;

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::SetMinimized => {
        match subject_container.as_window_container() {
          Ok(window) => {
            update_window_state(
              window.clone(),
              WindowState::Minimized,
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::SetTiling => {
        match subject_container.as_window_container() {
          Ok(window) => {
            update_window_state(
              window,
              WindowState::Tiling,
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::SetTitleBarVisibility {
        // LINT: `visibility` is only used on Windows.
        #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
        visibility,
      } => match subject_container.as_window_container() {
        #[cfg(target_os = "windows")]
        Ok(window) => {
          _ = window.native().set_title_bar_visibility(
            *visibility == TitleBarVisibility::Shown,
          );
          Ok(())
        }
        _ => Ok(()),
      },
      // LINT: `args` is only used on Windows.
      #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
      InvokeCommand::SetTransparency(args) => {
        match subject_container.as_window_container() {
          #[cfg(target_os = "windows")]
          Ok(window) => {
            if let Some(opacity) = &args.opacity {
              _ = window.native().set_transparency(opacity);
            }

            if let Some(opacity_delta) = &args.opacity_delta {
              _ = window.native().adjust_transparency(opacity_delta);
            }

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ShellExec {
        hide_window,
        command,
      } => shell_exec(&command.join(" "), *hide_window, state),
      InvokeCommand::Size(args) => {
        match subject_container.as_window_container() {
          Ok(window) => set_window_size(
            window,
            args.width.clone(),
            args.height.clone(),
            state,
          ),
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleFloating {
        centered,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let floating_defaults =
            &config.value.window_behavior.state_defaults.floating;

          let centered = centered.unwrap_or(floating_defaults.centered);
          let target_state = WindowState::Floating(FloatingStateConfig {
            centered,
            shown_on_top: shown_on_top
              .unwrap_or(floating_defaults.shown_on_top),
          });

          let window = update_window_state(
            window.clone(),
            window.toggled_state(target_state, config),
            state,
            config,
          )?;

          if !window.has_custom_floating_placement() && centered {
            set_window_position(
              window,
              &WindowPositionTarget::Centered,
              state,
            )?;
          }

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::ToggleFullscreen {
        maximized,
        shown_on_top,
      } => match subject_container.as_window_container() {
        Ok(window) => {
          let fullscreen_defaults =
            &config.value.window_behavior.state_defaults.fullscreen;

          let target_state =
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized: maximized
                .unwrap_or(fullscreen_defaults.maximized),
              shown_on_top: shown_on_top
                .unwrap_or(fullscreen_defaults.shown_on_top),
            });

          update_window_state(
            window.clone(),
            window.toggled_state(target_state, config),
            state,
            config,
          )?;

          Ok(())
        }
        _ => Ok(()),
      },
      InvokeCommand::ToggleMinimized => {
        match subject_container.as_window_container() {
          Ok(window) => {
            update_window_state(
              window.clone(),
              window.toggled_state(WindowState::Minimized, config),
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleTiling => {
        match subject_container.as_window_container() {
          Ok(window) => {
            update_window_state(
              window.clone(),
              window.toggled_state(WindowState::Tiling, config),
              state,
              config,
            )?;

            Ok(())
          }
          _ => Ok(()),
        }
      }
      InvokeCommand::ToggleTilingDirection => {
        toggle_tiling_direction(subject_container, state, config)
      }
      InvokeCommand::SetTilingDirection { tiling_direction } => {
        set_tiling_direction(
          subject_container,
          state,
          config,
          tiling_direction,
        )
      }
      InvokeCommand::WmCycleFocus {
        omit_floating,
        omit_fullscreen,
        omit_minimized,
        omit_tiling,
      } => cycle_focus(
        *omit_floating,
        *omit_fullscreen,
        *omit_minimized,
        *omit_tiling,
        state,
        config,
      ),
      InvokeCommand::WmDisableBindingMode { name } => {
        disable_binding_mode(name, state);
        Ok(())
      }
      InvokeCommand::WmEnableBindingMode { name } => {
        enable_binding_mode(name, state, config)
      }
      InvokeCommand::WmExit => state.emit_exit(),
      InvokeCommand::WmRedraw => {
        state
          .pending_sync
          .queue_container_to_redraw(state.root_container.clone());

        Ok(())
      }
      InvokeCommand::WmReloadConfig => reload_config(state, config),
      InvokeCommand::WmTogglePause => {
        toggle_pause(state);
        #[cfg(target_os = "windows")]
        if state.is_paused {
          state.workspace_animation = None;
          state.drop_preview = None;
        }
        if !state.is_paused {
          state.layout_memory.sync_tasks = Default::default();
          state.pending_sync.clear();
          state
            .pending_sync
            .queue_container_to_redraw(state.root_container.clone());
          state.pending_sync.queue_focus_change();
          state.layout_memory.paused_liveness.clear();
          state.cleanup_invalid_windows()?;
          for native in state.dispatcher.visible_windows()? {
            if state.window_from_native(&native).is_none()
              && !state.ignored_windows.contains(&native)
            {
              crate::commands::window::manage_window(
                native, None, state, config,
              )?;
            }
          }
          for window in state.windows() {
            window.set_active_drag(None);
            let minimized = window.native().is_minimized();
            if let Ok(minimized) = minimized {
              window.update_native_properties(|properties| {
                properties.is_minimized = minimized
              });
              if minimized && window.state() != WindowState::Minimized {
                update_window_state(
                  window.clone(),
                  WindowState::Minimized,
                  state,
                  config,
                )?;
              } else if !minimized
                && window.state() == WindowState::Minimized
              {
                update_window_state(
                  window.clone(),
                  window.prev_state().unwrap_or(WindowState::Tiling),
                  state,
                  config,
                )?;
              }
            }
          }
          state.layout_memory.drag_before = None;
        }
        Ok(())
      }
    }
  }

  /// Runs cleanup tasks when the WM is exiting.
  pub fn save_layout(
    state: &mut WmState,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    if !config.value.general.remember_window_layout {
      state.layout_memory.dirty_since = None;
      return Ok(());
    }
    anyhow::ensure!(!state.layout_memory.protect_file, "Saved layout is protected after a read error; preserve or repair the file first.");
    let mut snapshot =
      crate::layout_memory::LayoutSnapshot::capture(state);
    // Preserve inactive workspaces instead of forgetting their settings.
    if let Some(saved) = &state.layout_memory.saved {
      for workspace in &saved.workspaces {
        if !snapshot.workspaces.iter().any(|w| w.name == workspace.name) {
          snapshot.workspaces.push(workspace.clone());
        }
      }
    }
    crate::layout_memory::write_snapshot(
      &crate::layout_memory::LayoutMemory::path(config),
      &snapshot,
    )?;
    state.layout_memory.saved = Some(snapshot.into());
    state.layout_memory.dirty_since = None;
    state.layout_memory.error = None;
    Ok(())
  }

  /// Runs cleanup tasks when the WM is exiting.
  pub(crate) fn cleanup(
    &mut self,
    config: &mut UserConfig,
    ipc_server: &mut IpcServer,
  ) {
    #[cfg(target_os = "windows")]
    if let Err(error) = crate::game_desktop::cleanup(&mut self.state, config) {
      tracing::warn!("Failed to restore desktop UI: {error:#}");
    }
    if let Err(error) = Self::save_layout(&mut self.state, config) {
      tracing::warn!("Failed to save layout on shutdown: {error:#}");
    }
    self.state.emit_event(WmEvent::ApplicationExiting);

    // Ensure that the WM is unpaused, otherwise, shutdown commands won't
    // get executed.
    self.state.is_paused = false;

    // Run user's shutdown commands.
    if let Err(err) = self.process_commands(
      &config.value.general.shutdown_commands.clone(),
      None,
      config,
    ) {
      tracing::warn!("Failed to run shutdown commands: {:?}", err);
    }

    // Emit remaining WM events before exiting.
    while let Ok(wm_event) = self.event_rx.try_recv() {
      tracing::info!(
        "Emitting WM event before shutting down: {:?}",
        wm_event
      );

      if let Err(err) = ipc_server.process_event(wm_event) {
        tracing::warn!("{:?}", err);
      }
    }
  }
}
