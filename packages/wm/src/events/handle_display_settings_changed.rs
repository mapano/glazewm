use anyhow::Context;
use wm_common::try_warn;

use crate::{
  commands::monitor::{
    add_monitor, move_bounded_workspaces_to_new_monitor, remove_monitor,
    sort_monitors, update_monitor,
  },
  models::{Monitor, NativeMonitorProperties},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_display_settings_changed(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  tracing::info!("Display settings changed.");

  // Ignore the event if retrieval of the displays or their properties
  // fails (can happen transiently during sleep/wake).
  let displays = try_warn!(state
    .dispatcher
    .sorted_displays()
    .map_err(anyhow::Error::from)
    .and_then(|displays| {
      displays
        .into_iter()
        .map(|display| {
          let properties = NativeMonitorProperties::try_from(&display)?;
          Ok((display, properties))
        })
        .try_collect::<Vec<_>>()
    }));

  let mut pending_monitors = state.monitors();
  let mut unmatched_displays = displays;

  // Match each display to an existing monitor and update it.
  for strength in 0..3 {
    let mut remaining = Vec::new();
    #[cfg(target_os = "windows")]
    let hardware_counts = unmatched_displays
      .iter()
      .filter_map(|(_, properties)| properties.hardware_id.clone())
      .fold(
        std::collections::HashMap::<String, usize>::new(),
        |mut counts, id| {
          *counts.entry(id).or_default() += 1;
          counts
        },
      );
    for (display, properties) in unmatched_displays {
      #[cfg(target_os = "windows")]
      if strength == 2
        && properties.hardware_id.as_ref().is_some_and(|id| {
          hardware_counts.get(id).copied().unwrap_or(0) != 1
        })
      {
        remaining.push((display, properties));
        continue;
      }
      match find_matching_monitor(&pending_monitors, &properties, strength)
      {
        Some((monitor, index)) => {
          update_monitor(monitor, &display, properties, state)?;
          pending_monitors.remove(index);
        }
        None => remaining.push((display, properties)),
      }
    }
    unmatched_displays = remaining;
  }

  let mut new_monitors: Vec<Monitor> = Vec::new();

  // Pair unmatched displays with unmatched monitors, or add new ones.
  for (display, properties) in unmatched_displays {
    let monitor = add_monitor(display, properties, state)?;
    new_monitors.push(monitor);
  }

  // Remove monitors that no longer have a corresponding display and move
  // their workspaces to other monitors.
  //
  // Prevent removal of the last monitor (i.e. for when all monitors are
  // disconnected). This will cause the WM's monitors to temporarily
  // mismatch the OS monitor state, however, it'll be updated correctly
  // when a new monitor is connected again.
  for monitor in pending_monitors {
    if state.monitors().len() > 1 {
      remove_monitor(monitor, state, config)?;
    }
  }

  // Sort monitors by position.
  sort_monitors(&state.root_container)?;

  for new_monitor in new_monitors {
    let home = new_monitor.native_properties().stable_key();
    let returning = state
      .layout_memory
      .monitor_homes
      .iter()
      .filter(|(_, key)| **key == home)
      .map(|(name, _)| name.clone())
      .collect::<Vec<_>>();
    for name in returning {
      if let Some(workspace) = state.workspace_by_name(&name) {
        crate::commands::monitor::move_workspace_to_monitor(
          &workspace,
          &new_monitor,
          state,
          config,
        )?;
        state.layout_memory.monitor_homes.remove(&name);
      }
    }
    move_bounded_workspaces_to_new_monitor(&new_monitor, state, config)?;
  }

  for window in state.windows() {
    // Display setting changes can spread windows out sporadically, so mark
    // all windows as needing a DPI adjustment (just in case).
    window.set_has_pending_dpi_adjustment(true);

    // Need to update floating position of moved windows when a monitor is
    // disconnected or if the primary display is changed. The primary
    // display dictates the position of 0,0.
    let workspace = window.workspace().context("No workspace.")?;

    let should_recenter = if window.has_custom_floating_placement() {
      let workspace_rect = workspace.to_rect()?;

      // Keep the placement if it still intersects the workspace, since
      // `PlatformEvent::DisplaySettingsChanged` can be triggered by
      // non-monitor changes (e.g. unplugging a USB device).
      window
        .floating_placement()
        .intersection_area(&workspace_rect)
        == 0
    } else {
      true
    };

    if should_recenter {
      window.set_floating_placement(
        window
          .floating_placement()
          .translate_to_center(&workspace.to_rect()?),
      );
    }
  }

  // Redraw full container tree.
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone());

  Ok(())
}

/// Finds the monitor matching the given display properties.
///
/// Returns the monitor and its index within the list of monitors.
fn find_matching_monitor<'a>(
  monitors: &'a [Monitor],
  properties: &NativeMonitorProperties,
  strength: u8,
) -> Option<(&'a Monitor, usize)> {
  monitors.iter().enumerate().find_map(|(index, monitor)| {
    let existing = monitor.native_properties();

    let is_match = {
      #[cfg(target_os = "macos")]
      {
        strength == 0 && existing.device_uuid == properties.device_uuid
      }

      // On Windows, match the monitor by:
      // 1. Its handle
      // 2. Its device path
      // 3. Its hardware ID (if unique)
      //
      // Monitor handles and device paths are unique, but can change over
      // time. The hardware ID is not guaranteed to be unique, so we
      // match against that last.
      #[cfg(target_os = "windows")]
      {
        (strength == 1 && existing.handle == properties.handle)
          || (strength == 0
            && existing.device_path.as_deref().is_some_and(
              |device_path| {
                properties.device_path.as_deref() == Some(device_path)
              },
            ))
          || (strength == 2
            && existing.hardware_id.as_deref().is_some_and(
              |hardware_id| {
                let is_unique = monitors
                  .iter()
                  .filter(|other_monitor| {
                    other_monitor
                      .native_properties()
                      .hardware_id
                      .as_deref()
                      == Some(hardware_id)
                  })
                  .count()
                  == 1;

                is_unique
                  && properties.hardware_id.as_deref() == Some(hardware_id)
              },
            ))
      }
    };

    is_match.then_some((monitor, index))
  })
}
