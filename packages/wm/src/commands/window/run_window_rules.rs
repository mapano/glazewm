use tracing::info;
use wm_common::{InvokeCommand, WindowRuleEvent};

use crate::{
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm::WindowManager,
  wm_state::WmState,
};

/// Returns the window (if it's still attached) after running the window
/// rules.
pub fn run_window_rules(
  window: WindowContainer,
  event_type: &WindowRuleEvent,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<Option<WindowContainer>> {
  let pending_window_rules =
    config.pending_window_rules(&window, event_type);

  let mut subject_window = window;

  for rule in pending_window_rules {
    info!("Running window rule with commands: {:?}.", rule.commands);

    for command in &rule.commands {
      #[cfg(target_os = "windows")]
      let has_managed_owner = *event_type == WindowRuleEvent::Manage
        && state
          .managed_owner_window(&subject_window.native())
          .is_some();
      #[cfg(not(target_os = "windows"))]
      let has_managed_owner = false;

      // Owned windows follow their managed owner's workspace. Ignore only
      // workspace-targeting move commands while running manage rules;
      // directional moves within that workspace are still allowed.
      if *event_type == WindowRuleEvent::Manage
        && has_managed_owner
        && is_workspace_move(command)
      {
        info!(
          "Skipping workspace move rule for window with managed owner."
        );
        continue;
      }

      WindowManager::run_command(
        command,
        subject_window.clone().into(),
        state,
        config,
      )?;

      // Update the subject container in case the container type changes.
      // For example, when going from a tiling to a floating window.
      subject_window = if subject_window.is_detached() {
        match state.window_from_native(&subject_window.native()) {
          Some(window) => window,
          None => return Ok(None),
        }
      } else {
        subject_window
      }
    }

    // Add the window rule as done.
    if rule.run_once {
      let window_rules = subject_window
        .done_window_rules()
        .into_iter()
        .chain(std::iter::once(rule));

      subject_window.set_done_window_rules(window_rules.collect());
    }
  }

  Ok(Some(subject_window))
}

fn is_workspace_move(command: &InvokeCommand) -> bool {
  let InvokeCommand::Move(args) = command else {
    return false;
  };

  args.workspace.is_some()
    || args.workspace_in_direction.is_some()
    || args.next_active_workspace
    || args.prev_active_workspace
    || args.next_workspace
    || args.prev_workspace
    || args.next_active_workspace_on_monitor
    || args.prev_active_workspace_on_monitor
    || args.recent_workspace
}

#[cfg(test)]
mod tests {
  use wm_common::InvokeCommand;

  use super::is_workspace_move;

  #[test]
  fn identifies_workspace_move_without_blocking_directional_move() {
    let workspace_move: InvokeCommand =
      serde_yaml::from_str("\"move --workspace 4\"").unwrap();
    let directional_move: InvokeCommand =
      serde_yaml::from_str("\"move --direction left\"").unwrap();

    assert!(is_workspace_move(&workspace_move));
    assert!(!is_workspace_move(&directional_move));
  }
}
