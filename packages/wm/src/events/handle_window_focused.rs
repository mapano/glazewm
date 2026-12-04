use anyhow::Context;
use tracing::info;
use wm_common::{DisplayState, WindowRuleEvent, WmEvent};
use wm_platform::{FocusEvidence, NativeWindow};

use crate::{
  commands::{
    container::set_focused_descendant, window::run_window_rules,
    workspace::focus_workspace,
  },
  models::WorkspaceTarget,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_focused(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
  foreground: Option<Result<NativeWindow, String>>,
  evidence: Option<FocusEvidence>,
  visible: Option<Result<bool, String>>,
) -> anyhow::Result<()> {
  // Queued foreground notifications can arrive after a newer focus
  // decision. Only the OS's current foreground window may change logical
  // focus.
  if foreground
    .unwrap_or_else(|| {
      state.dispatcher.focused_window().map_err(|e| e.to_string())
    })
    .ok()
    .as_ref()
    != Some(native_window)
  {
    return Ok(());
  }
  let found_window = state.window_from_native(native_window);
  let Some(focused_container) = state.focused_container() else {
    return Ok(());
  };
  if found_window.is_none()
    && state.is_on_excluded_monitor(native_window, config)
  {
    state.is_focus_synced = false;
    state.pending_sync.acknowledge_focus();
    state.pending_sync.queue_focused_effect_update();
    state
      .layout_memory
      .sync_tasks
      .cancel(focused_container.id(), crate::sync_tasks::Operation::Focus);
    return Ok(());
  }

  // Update the focus sync state. If the OS focused window is not same as
  // the WM's focused container, then the focus is not synced.
  state.is_focus_synced = match focused_container.as_window_container() {
    Ok(window) => *window.native() == *native_window,
    _ => native_window.is_desktop_window().unwrap_or(false),
  };

  let user_activation = evidence.is_some_and(|e| e.user_activation);
  // WinEvent/GetTickCount timestamps have system-timer granularity.
  // Allow one tick when mapping them to Instant; this is independent of
  // the animation duration.
  let stale = evidence
    .zip(state.pending_sync.workspace_focus_requested_at)
    .is_some_and(|(event, request)| {
      request.saturating_duration_since(event.occurred_at)
        > std::time::Duration::from_millis(16)
    });
  if !state.is_focus_synced && stale {
    return Ok(());
  }

  // A deliberate shell activation supersedes pending focus, including
  // the close/minimize grace period. Automatic activation does not.
  if should_override_focus(state) && !user_activation {
    if !state.pending_sync.corrected_background_focus {
      state.pending_sync.corrected_background_focus = true;
      state.pending_sync.queue_focus_change();
    }
    return Ok(());
  }

  let observed_visible = if found_window.is_some() {
    visible
      .unwrap_or_else(|| {
        native_window.is_visible().map_err(|e| e.to_string())
      })
      .ok()
  } else {
    None
  };
  if let Some(window) = &found_window {
    let expected_visible =
      window.workspace().is_some_and(|w| w.is_displayed());
    let accepted = accept_window_focus(
      window.display_state(),
      expected_visible,
      observed_visible,
      evidence.map(|e| e.user_activation),
      state.pending_sync.needs_focus_update() && !state.is_focus_synced,
    );
    if !accepted {
      // Keep the logical workspace. One bounded native correction is
      // sufficient; later grabs must not reset the scheduler's budget.
      if !expected_visible
        && !state.pending_sync.corrected_background_focus
      {
        state.pending_sync.corrected_background_focus = true;
        state.pending_sync.queue_focus_change();
        state.pending_sync.queue_container_to_redraw(window.clone());
      }
      tracing::debug!(window_id = %window.id(), expected_visible,
        user_activation, "Rejected unrequested foreground activation");
      return Ok(());
    }
  } else if user_activation {
    // Ignored applications are outside the layout but can still be the
    // user's deliberate foreground target. Cancel focus retries to them.
    state.pending_sync.acknowledge_focus();
    state
      .layout_memory
      .sync_tasks
      .cancel(focused_container.id(), crate::sync_tasks::Operation::Focus);
  }
  // Focus effect should be updated for any change in focus that shouldn't
  // be overwritten. The incoming focus event at this point is either:
  //  1. WM's focus container (window or workspace). This is the desktop
  //     window in the case of a workspace.
  //  2. An ignored window.
  //  3. A window that received manual focus.
  state.pending_sync.queue_focused_effect_update();

  if let Some(window) = found_window {
    let workspace = window.workspace().context("No workspace")?;

    // Native focus has been synced to the WM's focused container.
    if focused_container == window.clone().into() {
      state.is_focus_synced = true;
      state.pending_sync.acknowledge_focus();
      state
        .layout_memory
        .sync_tasks
        .acknowledge_focus(window.id());
      state.pending_sync.queue_workspace_to_reorder(workspace);
      return Ok(());
    }

    info!(user_activation, "Accepted foreground window: {window}");

    // Switch by desired workspace visibility, not a transient display
    // state that may still be Hiding/Showing after an OS notification.
    if !workspace.is_displayed() {
      info!("Focusing off-screen window: {window}");

      focus_workspace(
        WorkspaceTarget::Name(workspace.config().name),
        state,
        config,
      )?;
    }

    // Update the WM's focus state.
    set_focused_descendant(&window.clone().into(), None);

    // Run window rules for focus events.
    run_window_rules(
      window.clone(),
      &WindowRuleEvent::Focus,
      state,
      config,
    )?;

    state.is_focus_synced = observed_visible == Some(true)
      && state
        .focused_container()
        .is_some_and(|focused| focused.id() == window.id());
    // A confirmed external activation supersedes a failed native request;
    // its timer must not later steal focus back.
    if state.is_focus_synced {
      state.pending_sync.acknowledge_focus();
      state
        .layout_memory
        .sync_tasks
        .acknowledge_focus(window.id());
    } else {
      // A deliberate selection can target a still-cloaked window. Let
      // redraw reveal it before native focus is confirmed. Focus rules
      // may also have selected a different target.
      state.pending_sync.queue_focus_change();
    }
    state.pending_sync.queue_workspace_to_reorder(workspace);

    // Broadcast the focus change event.
    state.emit_event(WmEvent::FocusChanged {
      focused_container: window.to_dto()?,
    });
    state.pending_sync.acknowledge_focus_notification();
  }

  Ok(())
}

/// Uses desired visibility and input evidence, independently of rendering.
/// Missing provenance retains the pre-existing policy on other platforms.
fn accept_window_focus(
  display: DisplayState,
  expected_visible: bool,
  observed_visible: Option<bool>,
  user_activation: Option<bool>,
  pending_focus: bool,
) -> bool {
  if observed_visible.is_none() {
    return false;
  }
  if user_activation == Some(true) && !expected_visible {
    return true;
  }
  if observed_visible != Some(true) {
    return false;
  }
  if user_activation == Some(true) {
    return true;
  }
  display != DisplayState::Hiding
    && (user_activation.is_none() || (expected_visible && !pending_focus))
}

#[cfg(test)]
mod focus_tests {
  use std::time::{Duration, Instant};

  use super::*;
  use crate::commands::container::{
    attach_container, detach_container, set_focused_descendant,
  };

  #[test]
  fn queued_background_events_cannot_reverse_selection_or_restart_correction(
  ) {
    let (mut state, mut config, one, two, a, b) =
      crate::layout_integration_tests::fixture();
    detach_container(b.clone().into()).unwrap();
    attach_container(&b.clone().into(), &two.clone().into(), None)
      .unwrap();
    set_focused_descendant(&b.clone().into(), None);
    state
      .pending_sync
      .queue_workspace_transition(one.clone(), two.clone());
    state.pending_sync.acknowledge_redraw();
    a.set_display_state(DisplayState::Hidden);
    let native = a.native().clone();
    let request = state.pending_sync.workspace_focus_requested_at.unwrap();
    for i in 0..1000 {
      handle_window_focused(
        &native,
        &mut state,
        &mut config,
        Some(Ok(a.native().clone())),
        Some(FocusEvidence {
          occurred_at: request + Duration::from_secs(1),
          user_activation: false,
        }),
        Some(Ok(true)),
      )
      .unwrap();
      assert_eq!(state.focused_container().unwrap().id(), b.id());
      assert_eq!(state.pending_sync.needs_focus_update(), i == 0);
      state.pending_sync.acknowledge_focus();
    }
    // A delayed user event cannot override a later workspace selection.
    handle_window_focused(
      &native,
      &mut state,
      &mut config,
      Some(Ok(a.native().clone())),
      Some(FocusEvidence {
        occurred_at: request - Duration::from_secs(1),
        user_activation: true,
      }),
      Some(Ok(true)),
    )
    .unwrap();
    assert_eq!(state.focused_container().unwrap().id(), b.id());
    // A fresh deliberate selection works even inside the minimize grace
    // period.
    state.unmanaged_or_minimized_timestamp = Some(Instant::now());
    handle_window_focused(
      &native,
      &mut state,
      &mut config,
      Some(Ok(a.native().clone())),
      Some(FocusEvidence {
        occurred_at: request + Duration::from_secs(2),
        user_activation: true,
      }),
      Some(Ok(false)),
    )
    .unwrap();
    assert_eq!(state.focused_container().unwrap().id(), a.id());
    assert!(one.is_displayed());
    assert!(state.pending_sync.needs_focus_update());
    assert!(!state.is_focus_synced);
    handle_window_focused(
      &native,
      &mut state,
      &mut config,
      Some(Ok(native.clone())),
      Some(FocusEvidence {
        occurred_at: request + Duration::from_secs(3),
        user_activation: false,
      }),
      Some(Ok(true)),
    )
    .unwrap();
    assert!(!state.pending_sync.needs_focus_update());
  }

  #[test]
  fn ignored_user_target_cancels_native_focus_retry() {
    let (mut state, mut config, _, _, a, _) =
      crate::layout_integration_tests::fixture();
    set_focused_descendant(&a.clone().into(), None);
    state.pending_sync.queue_focus_change();
    state.layout_memory.sync_tasks.execute(
      a.id(),
      crate::sync_tasks::Operation::Focus,
      a.id().to_string(),
      Instant::now(),
      || anyhow::bail!("denied"),
    );
    let external = NativeWindow::mock_with_id(999);
    handle_window_focused(
      &external,
      &mut state,
      &mut config,
      Some(Ok(external.clone())),
      Some(FocusEvidence {
        occurred_at: Instant::now(),
        user_activation: true,
      }),
      None,
    )
    .unwrap();
    assert!(!state.pending_sync.needs_focus_update());
    assert!(!state
      .layout_memory
      .sync_tasks
      .failures
      .contains_key(&(a.id(), crate::sync_tasks::Operation::Focus)));
    assert_eq!(state.focused_container().unwrap().id(), a.id());
  }
  #[test]
  fn background_activation_never_depends_on_animation_lifetime() {
    for pending in [false, true] {
      assert!(!accept_window_focus(
        DisplayState::Hidden,
        false,
        Some(true),
        Some(false),
        pending
      ));
      assert!(accept_window_focus(
        DisplayState::Hidden,
        false,
        Some(true),
        Some(true),
        pending
      ));
    }
  }
  #[test]
  fn user_selection_supersedes_pending_focus_but_needs_visibility() {
    assert!(accept_window_focus(
      DisplayState::Hidden,
      false,
      Some(false),
      Some(true),
      true
    ));
    assert!(accept_window_focus(
      DisplayState::Hiding,
      false,
      Some(true),
      Some(true),
      true
    ));
    assert!(!accept_window_focus(
      DisplayState::Shown,
      true,
      None,
      Some(true),
      true
    ));
    assert!(!accept_window_focus(
      DisplayState::Shown,
      true,
      Some(false),
      Some(true),
      false
    ));
    assert!(!accept_window_focus(
      DisplayState::Shown,
      true,
      Some(true),
      Some(false),
      true
    ));
    assert!(accept_window_focus(
      DisplayState::Shown,
      true,
      Some(true),
      Some(false),
      false
    ));
  }
  #[test]
  fn platforms_without_provenance_keep_existing_activation() {
    assert!(accept_window_focus(
      DisplayState::Hidden,
      false,
      Some(true),
      None,
      false
    ));
    assert!(!accept_window_focus(
      DisplayState::Hiding,
      false,
      Some(true),
      None,
      false
    ));
  }
}
/// Returns true if focus should be reassigned to the WM's focus container.
fn should_override_focus(state: &WmState) -> bool {
  let has_recent_unmanage = state
    .unmanaged_or_minimized_timestamp
    .is_some_and(|time| time.elapsed().as_millis() < 100);

  has_recent_unmanage && !state.is_focus_synced
}
