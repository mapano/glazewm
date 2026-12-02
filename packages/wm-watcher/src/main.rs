// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::time::Duration;

use anyhow::Context;
use wm_common::{ClientResponseData, WindowsData};
use wm_ipc_client::IpcClient;
use wm_platform::WatchedProcess;

mod recovery;
use recovery::{Recovery, RecoveryState};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
  tracing_subscriber::fmt().init();

  let parent = std::env::var("GLAZEWM_WATCHED_PID")
    .ok()
    .map(|pid| {
      WatchedProcess::open(pid.parse::<u32>()?)
        .map_err(anyhow::Error::from)
    })
    .transpose()?;
  let mut recovery_home = None;
  let mut recovery = RecoveryState::default();
  loop {
    if parent.as_ref().map(WatchedProcess::exited).transpose()?
      == Some(true)
    {
      break;
    }
    let result = async {
      let mut client = IpcClient::connect().await?;
      if parent.as_ref().map(WatchedProcess::exited).transpose()?
        == Some(true)
      {
        anyhow::bail!("Original WM has exited");
      }
      if recovery_home.is_none() {
        recovery_home = query_home(&mut client).await;
      }
      watch_managed_handles(&mut client, &mut recovery).await
    }
    .await;
    match result {
      Ok(()) => break,
      Err(error) => {
        tracing::info!(%error, "Watcher event stream disconnected");
        if parent.is_none() {
          break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
      }
    }
  }
  // A normal shutdown clears the tags it restored. On exit or lost IPC,
  // only windows with their original, still-outstanding tag are eligible.
  let mut recovery = Recovery::new(recovery, recovery_home);
  let mut remaining = recovery.attempt();
  for _ in 0..10 {
    if remaining == 0 {
      break;
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    remaining = recovery.attempt();
  }
  if remaining != 0 {
    tracing::warn!(remaining, "Window recovery retry budget exhausted");
  }

  Ok(())
}

async fn query_home(client: &mut IpcClient) -> Option<u128> {
  if client.send("query game-desktop").await.is_ok() {
    if let Some(ClientResponseData::Layout(data)) = client
      .client_response("query game-desktop")
      .await
      .and_then(|response| response.data)
    {
      return data
        .get("gameDesktop")
        .and_then(|value| value.get("returnDesktopId"))
        .and_then(|id| id.as_str())
        .and_then(|id| {
          u128::from_str_radix(&id.replace('-', ""), 16).ok()
        });
    }
  }
  None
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
  let mut needs_snapshot = !refresh_snapshot(recovery).await;

  loop {
    let message = client
      .event_subscription(&subscription_id)
      .await
      .context("IPC connection closed unexpectedly.")?;
    if !message.success || message.data.is_none() {
      tracing::warn!(error = ?message.error, "Watcher resynchronizing after event gap");
      needs_snapshot = !refresh_snapshot(recovery).await;
      continue;
    }
    if let Some(event) = message.data {
      if recovery.apply(message.sequence, event) {
        return Ok(());
      }
      if needs_snapshot {
        needs_snapshot = !refresh_snapshot(recovery).await;
      }
    }
  }
}

async fn refresh_snapshot(recovery: &mut RecoveryState) -> bool {
  let snapshot = tokio::time::timeout(Duration::from_secs(1), async {
    let mut query_client = IpcClient::connect().await?;
    query_initial_windows(&mut query_client).await
  })
  .await;
  match snapshot {
    Ok(Ok(snapshot)) => {
      recovery.replace(snapshot);
      true
    }
    failure => {
      tracing::warn!(
        ?failure,
        "Watcher snapshot unavailable; keeping event stream open"
      );
      false
    }
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{
    ContainerDto, DisplayState, WindowDto, WindowState, WmEvent,
  };
  use wm_platform::{Rect, RectDelta};

  use super::*;

  fn window(handle: isize) -> ContainerDto {
    ContainerDto::Window(WindowDto {
      id: format!("{handle:032x}").parse().unwrap(),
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
        unmanaged_id: format!("{:032x}", 101).parse().unwrap(),
        unmanaged_handle: 101
      }
    ));
    assert!(state.handles.contains_key(&101));
    state.apply(
      11,
      WmEvent::WindowUnmanaged {
        unmanaged_id: format!("{:032x}", 101).parse().unwrap(),
        unmanaged_handle: 101,
      },
    );
    assert!(!state.handles.contains_key(&101));
    state.apply(
      8,
      WmEvent::WindowManaged {
        managed_window: window(103),
      },
    );
    assert!(!state.handles.contains_key(&103));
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
    assert_eq!(state.handles, [(104, 104)].into());
    assert!(!state.apply(25, WmEvent::ApplicationExiting));
    assert!(state.apply(31, WmEvent::ApplicationExiting));
  }

  #[test]
  fn buffered_unmanage_after_resnapshot_does_not_remove_reused_handle() {
    let mut state = RecoveryState::default();
    state.replace(WindowsData {
      event_sequence: 4,
      windows: vec![window(101)],
    });
    let mut replacement = match window(101) {
      ContainerDto::Window(window) => window,
      _ => unreachable!(),
    };
    replacement.id = format!("{:032x}", 202).parse().unwrap();
    state.replace(WindowsData {
      event_sequence: 30,
      windows: vec![ContainerDto::Window(replacement)],
    });
    state.apply(
      31,
      WmEvent::WindowUnmanaged {
        unmanaged_id: format!("{:032x}", 101).parse().unwrap(),
        unmanaged_handle: 101,
      },
    );
    assert_eq!(state.handles, [(101, 202)].into());
    state.apply(
      32,
      WmEvent::WindowUnmanaged {
        unmanaged_id: format!("{:032x}", 202).parse().unwrap(),
        unmanaged_handle: 101,
      },
    );
    assert!(state.handles.is_empty());
  }
}
