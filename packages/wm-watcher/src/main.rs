// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{future::Future, time::Duration};

use anyhow::Context;
use wm_common::{ClientResponseData, WindowsData};
use wm_ipc_client::IpcClient;
use wm_platform::WatchedProcess;

mod recovery;
use recovery::{Recovery, RecoveryState};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
  tracing_subscriber::fmt().init();
  tracing::info!("GlazeWM watcher started (PID {})", std::process::id());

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
      watch_managed_handles(
        &mut client,
        &mut recovery,
        fetch_snapshot,
        Duration::from_millis(250),
      )
      .await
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

  let response = client.receive_response(query_message).await?;
  anyhow::ensure!(
    response.success,
    "Window query failed: {:?}",
    response.error
  );
  match response.data {
    Some(ClientResponseData::Windows(data)) => Ok(data),
    _ => anyhow::bail!("Invalid data in windows query response."),
  }
}

async fn watch_managed_handles<
  F: Future<Output = anyhow::Result<WindowsData>>,
>(
  client: &mut IpcClient,
  recovery: &mut RecoveryState,
  snapshot: impl Fn() -> F,
  retry_delay: Duration,
) -> anyhow::Result<()> {
  let subscription_message =
    "sub -e window_managed window_unmanaged application_exiting";

  client
    .send(subscription_message)
    .await
    .context("Failed to send subscribe command to IPC server.")?;

  let subscribed = client.receive_response(subscription_message).await?;
  anyhow::ensure!(
    subscribed.success,
    "Watcher subscription failed: {:?}",
    subscribed.error
  );
  let Some(ClientResponseData::EventSubscribe(subscription)) =
    subscribed.data
  else {
    anyhow::bail!("No subscription ID in watcher event subscription.");
  };

  // Subscribe first, then obtain the snapshot on a separate connection.
  // The event connection retains updates arriving during the query.
  let mut retry_at =
    refresh_snapshot(recovery, &snapshot, retry_delay).await;

  loop {
    let message = tokio::select! {
      event = client.receive_event(&subscription.subscription_id) => {
        event?.context("IPC connection closed unexpectedly.")?
      }
      () = async {
        if let Some(at) = retry_at {
          tokio::time::sleep_until(at).await;
        } else {
          std::future::pending::<()>().await;
        }
      } => {
        retry_at = refresh_snapshot(recovery, &snapshot, retry_delay).await;
        continue;
      }
    };
    match (message.success, message.data) {
      (true, Some(event)) => {
        if recovery.apply(message.sequence, event) {
          return Ok(());
        }
      }
      _ => {
        tracing::warn!(error = ?message.error, "Watcher resynchronizing after event gap");
        if retry_at.is_none() {
          retry_at =
            refresh_snapshot(recovery, &snapshot, retry_delay).await;
        }
      }
    }
  }
}

async fn fetch_snapshot() -> anyhow::Result<WindowsData> {
  let mut client = IpcClient::connect().await?;
  query_initial_windows(&mut client).await
}

async fn refresh_snapshot<
  F: Future<Output = anyhow::Result<WindowsData>>,
>(
  recovery: &mut RecoveryState,
  snapshot: &impl Fn() -> F,
  retry_delay: Duration,
) -> Option<tokio::time::Instant> {
  let snapshot =
    tokio::time::timeout(Duration::from_secs(1), snapshot()).await;
  match snapshot {
    Ok(Ok(snapshot)) => {
      if recovery.replace(snapshot) {
        tracing::info!(
          managed_windows = recovery.handles.len(),
          "Watcher recovery snapshot ready"
        );
        return None;
      }
      tracing::warn!(
        "Watcher received a snapshot older than its latest event"
      );
    }
    failure => {
      tracing::warn!(
        ?failure,
        "Watcher snapshot unavailable; keeping event stream open"
      );
    }
  }
  Some(tokio::time::Instant::now() + retry_delay)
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
    assert!(state.apply(25, WmEvent::ApplicationExiting));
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

  #[test]
  fn older_unnumbered_events_apply_in_arrival_order() {
    let mut state = RecoveryState::default();
    assert!(state.replace(WindowsData {
      windows: vec![window(101)],
      event_sequence: 0
    }));
    assert!(!state.apply(
      0,
      WmEvent::WindowManaged {
        managed_window: window(103)
      }
    ));
    assert!(!state.apply(
      0,
      WmEvent::WindowUnmanaged {
        unmanaged_id: format!("{:032x}", 101).parse().unwrap(),
        unmanaged_handle: 101
      }
    ));
    assert_eq!(state.handles, [(103, 103)].into());
    assert!(state.apply(0, WmEvent::ApplicationExiting));
    assert!(state.replace(WindowsData {
      windows: vec![window(104)],
      event_sequence: 20
    }));
    assert!(!state.replace(WindowsData {
      windows: vec![window(101)],
      event_sequence: 19
    }));
    assert_eq!(state.handles, [(104, 104)].into());
  }

  #[tokio::test]
  async fn gap_retries_snapshot_without_another_event_and_then_ignores_buffered_deltas(
  ) -> anyhow::Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::{net::TcpListener, time::timeout};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    async fn reply_to_snapshot(
      listener: &TcpListener,
      data: Option<WindowsData>,
    ) -> anyhow::Result<()> {
      let (stream, _) = listener.accept().await?;
      let mut socket = accept_async(stream).await?;
      assert_eq!(
        socket
          .next()
          .await
          .context("Missing snapshot request.")??
          .to_text()?,
        "query windows"
      );
      socket.send(Message::Text(json!({
        "messageType": "client_response", "clientMessage": "query windows",
        "success": data.is_some(), "data": data
      }).to_string().into())).await?;
      Ok(())
    }

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let id = "00000000-0000-0000-0000-000000000042";
    let server = async {
      let (stream, _) = listener.accept().await?;
      let mut events = accept_async(stream).await?;
      let request =
        events.next().await.context("Missing subscription.")??;
      assert_eq!(
        request.to_text()?,
        "sub -e window_managed window_unmanaged application_exiting"
      );
      events.send(Message::Text(json!({
        "messageType": "client_response", "clientMessage": request.to_text()?,
        "success": true, "data": {"subscriptionId": id}
      }).to_string().into())).await?;
      reply_to_snapshot(
        &listener,
        Some(WindowsData {
          event_sequence: 10,
          windows: vec![window(101)],
        }),
      )
      .await?;
      events
        .send(Message::Text(
          json!({
            "messageType": "event_subscription", "subscriptionId": id,
            "success": false, "error": "Event stream lagged"
          })
          .to_string()
          .into(),
        ))
        .await?;
      reply_to_snapshot(&listener, None).await?;

      // The event socket stays quiet. Only the watcher's retry can open
      // the next request.
      reply_to_snapshot(
        &listener,
        Some(WindowsData {
          event_sequence: 30,
          windows: vec![window(104)],
        }),
      )
      .await?;
      for (sequence, data) in [
        (
          29,
          WmEvent::WindowManaged {
            managed_window: window(101),
          },
        ),
        (
          31,
          WmEvent::WindowManaged {
            managed_window: window(105),
          },
        ),
        (32, WmEvent::ApplicationExiting),
      ] {
        events
          .send(Message::Text(
            json!({
              "messageType": "event_subscription", "subscriptionId": id,
              "success": true, "sequence": sequence, "data": data
            })
            .to_string()
            .into(),
          ))
          .await?;
      }
      anyhow::Ok(())
    };
    let watcher = async {
      let mut events = IpcClient::connect_at(address).await?;
      let mut recovered = RecoveryState::default();
      watch_managed_handles(
        &mut events,
        &mut recovered,
        || async {
          let mut query = IpcClient::connect_at(address).await?;
          query_initial_windows(&mut query).await
        },
        Duration::from_millis(10),
      )
      .await?;
      assert_eq!(recovered.handles, [(104, 104), (105, 105)].into());
      anyhow::Ok(())
    };
    timeout(Duration::from_secs(5), async {
      tokio::try_join!(server, watcher)
    })
    .await??;
    Ok(())
  }
}
