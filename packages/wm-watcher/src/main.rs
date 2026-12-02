// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashSet;

use anyhow::Context;
use wm_common::{ClientResponseData, ContainerDto, WindowsData, WmEvent};
use wm_ipc_client::IpcClient;
use wm_platform::{NativeWindow, NativeWindowWindowsExt, OpacityValue};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
  tracing_subscriber::fmt().init();

  let mut client = IpcClient::connect().await?;
  let mut recovery_home = None;
  if client.send("query game-desktop").await.is_ok() {
    if let Some(ClientResponseData::Layout(data)) = client
      .client_response("query game-desktop")
      .await
      .and_then(|response| response.data)
    {
      recovery_home = data
        .get("gameDesktop")
        .and_then(|value| value.get("returnDesktopId"))
        .and_then(|id| id.as_str())
        .and_then(|id| {
          u128::from_str_radix(&id.replace('-', ""), 16).ok()
        });
    }
  }

  let mut recovery = RecoveryState::default();

  // Update window handles on window manage/unmanage events.
  let subscribe_res =
    watch_managed_handles(&mut client, &mut recovery).await;

  match subscribe_res {
    Ok(()) => {
      tracing::info!("WM exited successfully. Skipping watcher cleanup.");
    }
    Err(err) => {
      tracing::info!(
        "Running watcher cleanup. WM exited unexpectedly: {}",
        err
      );

      let managed_windows = recovery
        .handles
        .into_iter()
        .map(NativeWindow::from_handle)
        .collect::<Vec<_>>();
      // Recovery must show windows on their own native desktop, otherwise
      // ShowWindow can migrate the work session onto the current games
      // desk.
      let recovery_home = recovery_home.or_else(|| {
        managed_windows.iter().find_map(|window| {
          wm_platform::window_native_desktop(window).ok()
        })
      });
      if let Some(home) = recovery_home {
        if wm_platform::current_native_desktop().ok() != Some(home) {
          if let Err(error) = wm_platform::switch_native_desktop(home) {
            tracing::warn!("Cannot select recovery desktop: {error}");
            return Ok(());
          }
        }
      }

      for window in managed_windows {
        if wm_platform::window_native_desktop(&window).is_ok_and(|owner| {
          wm_platform::current_native_desktop().ok() != Some(owner)
        }) {
          continue;
        }
        // Showing a window does not remove DWM cloak. Attempt both
        // independently so one failed operation cannot suppress the other.
        if let Err(err) = window.set_cloaked(false) {
          tracing::warn!("Failed to uncloak window: {:?}", err);
        }
        if let Err(err) = window.show() {
          tracing::warn!("Failed to show window: {:?}", err);
        }

        let _ = window.set_taskbar_visibility(true);
        let _ = window.set_border_color(None);
        let _ =
          window.set_transparency(&OpacityValue::from_alpha(u8::MAX));
      }
    }
  }

  Ok(())
}

async fn query_initial_windows(
  client: &mut IpcClient,
) -> anyhow::Result<WindowsData> {
  let query_message = "query windows";

  client
    .send(query_message)
    .await
    .context("Failed to send window query command.")?;

  client
    .client_response(query_message)
    .await
    .and_then(|response| match response.data {
      Some(ClientResponseData::Windows(data)) => Some(data),
      _ => None,
    })
    .context("Invalid data in windows query response.")
}

#[derive(Default)]
struct RecoveryState {
  handles: HashSet<isize>,
  sequence: u64,
}

impl RecoveryState {
  fn replace(&mut self, snapshot: WindowsData) {
    self.handles = snapshot
      .windows
      .into_iter()
      .filter_map(|window| match window {
        ContainerDto::Window(window) => Some(window.handle),
        _ => None,
      })
      .collect();
    self.sequence = snapshot.event_sequence;
  }

  /// Returns true only for a newly observed graceful shutdown.
  fn apply(&mut self, sequence: u64, event: WmEvent) -> bool {
    if sequence <= self.sequence {
      return false;
    }
    self.sequence = sequence;
    match event {
      WmEvent::WindowManaged {
        managed_window: ContainerDto::Window(window),
      } => {
        self.handles.insert(window.handle);
      }
      WmEvent::WindowUnmanaged {
        unmanaged_handle, ..
      } => {
        self.handles.remove(&unmanaged_handle);
      }
      WmEvent::ApplicationExiting => return true,
      _ => {}
    }
    false
  }
}

async fn watch_managed_handles(
  client: &mut IpcClient,
  recovery: &mut RecoveryState,
) -> anyhow::Result<()> {
  let subscription_message =
    "sub -e window_managed window_unmanaged application_exiting";

  client
    .send(subscription_message)
    .await
    .context("Failed to send subscribe command to IPC server.")?;

  let subscription_id = client
    .client_response(subscription_message)
    .await
    .and_then(|response| match response.data {
      Some(ClientResponseData::EventSubscribe(data)) => {
        Some(data.subscription_id)
      }
      _ => None,
    })
    .context("No subscription ID in watcher event subscription.")?;

  // Subscribe first, then obtain the snapshot on a separate connection.
  // The event connection retains updates arriving during the query.
  let mut query_client = IpcClient::connect().await?;
  recovery.replace(query_initial_windows(&mut query_client).await?);

  loop {
    let message = client
      .event_subscription(&subscription_id)
      .await
      .context("IPC connection closed unexpectedly.")?;
    if !message.success || message.data.is_none() {
      tracing::warn!(error = ?message.error, "Watcher resynchronizing after event gap");
      recovery.replace(query_initial_windows(&mut query_client).await?);
      continue;
    }
    if let Some(event) = message.data {
      if recovery.apply(message.sequence, event) {
        return Ok(());
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{DisplayState, WindowDto, WindowState};
  use wm_platform::{Rect, RectDelta};

  use super::*;

  fn window(handle: isize) -> ContainerDto {
    ContainerDto::Window(WindowDto {
      id: Default::default(),
      parent_id: None,
      has_focus: false,
      tiling_size: Some(1.0),
      width: 100,
      height: 100,
      x: 0,
      y: 0,
      state: WindowState::Tiling,
      prev_state: None,
      display_state: DisplayState::Shown,
      border_delta: RectDelta::zero(),
      floating_placement: Rect::from_xy(0, 0, 100, 100),
      handle,
      title: "fixture".into(),
      class_name: "fixture".into(),
      process_name: "fixture".into(),
      active_drag: None,
    })
  }

  #[test]
  fn snapshot_watermark_prevents_stale_events_from_undoing_recovery_state()
  {
    let mut state = RecoveryState::default();
    state.replace(WindowsData {
      event_sequence: 10,
      windows: vec![window(101), window(102)],
    });
    assert!(!state.apply(
      9,
      WmEvent::WindowUnmanaged {
        unmanaged_id: Default::default(),
        unmanaged_handle: 101
      }
    ));
    assert!(state.handles.contains(&101));
    state.apply(
      11,
      WmEvent::WindowUnmanaged {
        unmanaged_id: Default::default(),
        unmanaged_handle: 101,
      },
    );
    assert!(!state.handles.contains(&101));
    state.apply(
      8,
      WmEvent::WindowManaged {
        managed_window: window(103),
      },
    );
    assert!(!state.handles.contains(&103));
    state.apply(
      12,
      WmEvent::WindowManaged {
        managed_window: window(103),
      },
    );
    state.apply(
      12,
      WmEvent::WindowManaged {
        managed_window: window(103),
      },
    );
    assert_eq!(state.handles.len(), 2);
    state.replace(WindowsData {
      event_sequence: 30,
      windows: vec![window(104)],
    });
    state.apply(
      20,
      WmEvent::WindowManaged {
        managed_window: window(103),
      },
    );
    assert_eq!(state.handles, HashSet::from([104]));
    assert!(!state.apply(25, WmEvent::ApplicationExiting));
    assert!(state.apply(31, WmEvent::ApplicationExiting));
  }
}
