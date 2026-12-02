use std::{iter, net::SocketAddr};

use anyhow::{bail, Context};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::{broadcast, mpsc},
  task,
};
use tokio_tungstenite::{
  accept_hdr_async,
  tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::{
      header::{HOST, ORIGIN},
      uri::Authority,
      StatusCode,
    },
    Message,
  },
};
use tracing::{info, warn};
use uuid::Uuid;
use wm_common::{
  AppCommand, AppMetadataData, BindingModesData, ClientResponseData,
  ClientResponseMessage, CommandData, EventSubscribeData,
  EventSubscriptionMessage, FocusedData, MonitorsData, QueryCommand,
  ServerMessage, SubscribableEvent, TilingDirectionData, WindowsData,
  WmEvent, WorkspacesData, DEFAULT_IPC_PORT,
};

use crate::{
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm::WindowManager,
};

pub struct IpcServer {
  abort_handle: task::AbortHandle,
  pub message_rx: mpsc::UnboundedReceiver<(
    String,
    mpsc::UnboundedSender<Message>,
    broadcast::Sender<()>,
  )>,
  _event_rx: broadcast::Receiver<(u64, SubscribableEvent, WmEvent)>,
  event_tx: broadcast::Sender<(u64, SubscribableEvent, WmEvent)>,
  event_sequence: u64,
  _unsubscribe_rx: broadcast::Receiver<Uuid>,
  unsubscribe_tx: broadcast::Sender<Uuid>,
}

impl IpcServer {
  pub async fn start() -> anyhow::Result<Self> {
    let (message_tx, message_rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = broadcast::channel(16);
    let (unsubscribe_tx, _unsubscribe_rx) = broadcast::channel(16);

    let server_addr = format!("127.0.0.1:{DEFAULT_IPC_PORT}");
    let server = TcpListener::bind(server_addr.clone()).await?;
    info!("IPC server started on: '{}'.", server_addr);

    let task = task::spawn(async move {
      while let Ok((stream, addr)) = server.accept().await {
        let message_tx = message_tx.clone();

        task::spawn(async move {
          if let Err(err) =
            Self::handle_connection(stream, addr, message_tx).await
          {
            warn!("Error handling connection: {}", err);
          }
        });
      }
    });

    Ok(Self {
      abort_handle: task.abort_handle(),
      #[allow(clippy::used_underscore_binding)]
      _event_rx,
      event_tx,
      event_sequence: 0,
      message_rx,
      unsubscribe_tx,
      #[allow(clippy::used_underscore_binding)]
      _unsubscribe_rx,
    })
  }

  async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    message_tx: mpsc::UnboundedSender<(
      String,
      mpsc::UnboundedSender<Message>,
      broadcast::Sender<()>,
    )>,
  ) -> anyhow::Result<()> {
    info!("Incoming IPC connection from: {}.", addr);

    let port = stream.local_addr()?.port();
    let ws_stream = accept_hdr_async(
      stream,
      move |request: &Request, response: Response| {
        validate_handshake(request, response, port)
      },
    )
    .await
    .context("Error during websocket handshake.")?;

    let (mut outgoing, mut incoming) = ws_stream.split();
    let (response_tx, mut response_rx) = mpsc::unbounded_channel();
    let (disconnection_tx, _) = broadcast::channel(16);
    let mut pending_requests = 0usize;
    let mut query_only = true;
    let mut sent_response = false;

    let res = async {
      loop {
        tokio::select! {
          Some(response) = response_rx.recv() => {
            outgoing.send(response).await?;
            pending_requests = pending_requests.saturating_sub(1);
            sent_response = true;
          }
          message = incoming.next() => {
            match message {
              Some(Ok(message)) => {
                if message.is_close() {
                  // Reading Close queues its acknowledgement in tungstenite.
                  outgoing.flush().await?;
                  break Ok(());
                }
                if message.is_text() || message.is_binary() {
                  let text = message.to_text()?;
                  query_only &= matches!(
                    AppCommand::try_parse_from(iter::once("").chain(text.split_whitespace())),
                    Ok(AppCommand::Query { .. })
                  );
                  pending_requests += 1;
                  message_tx.send((
                    text.to_string(),
                    response_tx.clone(),
                    disconnection_tx.clone(),
                  ))?;
                }
              }
              Some(Err(err)) => {
                if query_only && sent_response && pending_requests == 0
                  && matches!(err, tokio_tungstenite::tungstenite::Error::Protocol(
                    tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake
                  ) | tokio_tungstenite::tungstenite::Error::Io(_))
                {
                  tracing::debug!(%addr, %err, "Query client disconnected after response");
                  break Ok(());
                }
                bail!("WebSocket error: {}", err);
              },
              None => {
                // WebSocket connection closed.
                break Ok(());
              },
            }
          }
        }
      }
    }
    .await;

    info!("IPC disconnection from: {}.", addr);

    // No subscribers is normal for short query and command connections.
    let _ = disconnection_tx.send(());

    res
  }

  pub fn process_message(
    &mut self,
    message: String,
    response_tx: &mpsc::UnboundedSender<Message>,
    disconnection_tx: &broadcast::Sender<()>,
    wm: &mut WindowManager,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let app_command = AppCommand::try_parse_from(
      iter::once("").chain(message.split_whitespace()),
    );

    // Flush committed events before capturing windows so the watermark
    // includes every state change already represented by the snapshot.
    if matches!(
      &app_command,
      Ok(AppCommand::Query {
        command: QueryCommand::Windows
      })
    ) {
      while let Ok(event) = wm.event_rx.try_recv() {
        self.process_event(event)?;
      }
    }

    let response_data =
      app_command
        .map_err(anyhow::Error::msg)
        .and_then(|app_command| {
          self.handle_app_command(
            app_command,
            response_tx,
            disconnection_tx,
            wm,
            config,
          )
        });

    // Respond to the client with the result of the command.
    response_tx
      .send(Self::to_client_response_msg(message, response_data)?)
      .map_err(|err| {
        anyhow::anyhow!("Failed to send response: {}", err)
      })?;

    Ok(())
  }

  #[allow(clippy::too_many_lines)]
  fn handle_app_command(
    &self,
    app_command: AppCommand,
    response_tx: &mpsc::UnboundedSender<Message>,
    disconnection_tx: &broadcast::Sender<()>,
    wm: &mut WindowManager,
    config: &mut UserConfig,
  ) -> anyhow::Result<ClientResponseData> {
    let response_data = match app_command {
      AppCommand::Query { command } => match command {
        QueryCommand::LayoutStatus => {
          ClientResponseData::Layout(serde_json::json!({
            "layoutStatus": {"error": wm.state.layout_memory.error,
              "syncPending": wm.state.has_pending_platform_sync(),
              "unresolved":wm.state.layout_memory.unresolved,
              "undoCount":wm.state.layout_memory.undo.len(), "redoCount":wm.state.layout_memory.redo.len(),
              "protected":wm.state.layout_memory.protect_file,
              "globalSyncFailure":wm.state.layout_memory.global_sync_failure.as_ref().map(|f| serde_json::json!({"attempts":f.attempts,"error":f.error})),
              "recentOperations":wm.state.layout_memory.sync_tasks.recent.iter().map(|t| serde_json::json!({"windowId":t.id,"operation":format!("{:?}",t.operation),"phase":format!("{:?}",t.phase),"generation":t.generation,"setterCalls":t.attempts})).collect::<Vec<_>>(),
              "operationFailures":wm.state.layout_memory.sync_tasks.failures.iter().map(|((id, operation), f)| serde_json::json!({"windowId":id,"operation":format!("{operation:?}"),"desired":f.desired,"attempts":f.attempts,"phase":format!("{:?}",f.phase),"generation":f.generation,"setterCalls":f.attempts,"ackDeadlineInMs":f.deadline.map(|at| at.saturating_duration_since(std::time::Instant::now()).as_millis()),"exhausted":f.phase == crate::sync_tasks::Phase::Exhausted,"retryInMs":f.next_attempt.saturating_duration_since(std::time::Instant::now()).as_millis(),"error":f.error})).collect::<Vec<_>>(),
              "savePath":crate::layout_memory::LayoutMemory::path(config),
              "savePending":wm.state.layout_memory.dirty_since.is_some(),
              "syncFailures":wm.state.layout_memory.sync_failures.iter().map(|(id, f)| serde_json::json!({"windowId":id,"attempts":f.attempts,"error":f.error})).collect::<Vec<_>>(),
              "lockedWorkspaces":wm.state.workspaces().iter().filter(|w| w.is_layout_locked()).map(|w| w.config().name).collect::<Vec<_>>()}
          }))
        }
        QueryCommand::GameDesktop => {
          #[cfg(target_os = "windows")]
          {
            ClientResponseData::Layout(serde_json::json!({"gameDesktop": {
              "enabled": config.value.general.game_desktop.enabled,
              "name": config.value.general.game_desktop.name,
              "suspended": wm.state.game_desktop.suspended,
              "onGamesDesktop": wm.state.game_desktop.on_games,
              "desktopId": wm.state.game_desktop.games.map(Uuid::from_u128),
              "returnDesktopId": wm.state.game_desktop.home.map(Uuid::from_u128),
              "windows": wm.state.game_desktop.windows.keys().map(|id| id.0).collect::<Vec<_>>(),
              "error": wm.state.game_desktop.error,
            }}))
          }
          #[cfg(not(target_os = "windows"))]
          {
            ClientResponseData::Layout(
              serde_json::json!({"gameDesktop": {"enabled": false}}),
            )
          }
        }
        QueryCommand::LayoutHistory => ClientResponseData::Layout(
          serde_json::json!({"layoutHistory":wm.state.layout_memory.history}),
        ),
        QueryCommand::Windows => {
          ClientResponseData::Windows(WindowsData {
            event_sequence: self.event_sequence,
            windows: wm
              .state
              .windows()
              .into_iter()
              .map(|window| window.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::Workspaces => {
          ClientResponseData::Workspaces(WorkspacesData {
            workspaces: wm
              .state
              .workspaces()
              .into_iter()
              .map(|workspace| workspace.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::Monitors => {
          ClientResponseData::Monitors(MonitorsData {
            monitors: wm
              .state
              .monitors()
              .into_iter()
              .map(|monitor| monitor.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::BindingModes => {
          ClientResponseData::BindingModes(BindingModesData {
            binding_modes: wm.state.binding_modes.clone(),
          })
        }
        QueryCommand::Focused => {
          let focused_container = wm
            .state
            .focused_container()
            .context("No focused container.")?;

          ClientResponseData::Focused(FocusedData {
            focused: focused_container.to_dto()?,
          })
        }
        QueryCommand::AppMetadata => {
          ClientResponseData::AppMetadata(AppMetadataData {
            version: env!("VERSION_NUMBER").to_string(),
            build_id: env!("WM_BUILD_ID").to_string(),
          })
        }
        QueryCommand::TilingDirection => {
          let direction_container = wm
            .state
            .focused_container()
            .and_then(|focused| focused.direction_container())
            .context("No direction container.")?;

          ClientResponseData::TilingDirection(TilingDirectionData {
            direction_container: direction_container.to_dto()?,
            tiling_direction: direction_container.tiling_direction(),
          })
        }
        QueryCommand::Paused => {
          ClientResponseData::Paused(wm.state.is_paused)
        }
      },
      AppCommand::Command {
        subject_container_id,
        command,
      } => {
        let result = wm.process_commands(
          &vec![command],
          subject_container_id,
          config,
        )?;

        ClientResponseData::Command(CommandData {
          subject_container_id: result.value,
          sync_pending: result.sync_pending,
        })
      }
      AppCommand::Sub { events } => {
        let subscription_id = Uuid::new_v4();
        info!("New event subscription {}: {:?}", subscription_id, events);

        let response_tx = response_tx.clone();
        let event_rx = self.event_tx.subscribe();
        let unsubscribe_rx = self.unsubscribe_tx.subscribe();
        let disconnection_rx = disconnection_tx.subscribe();

        task::spawn(forward_subscription(
          subscription_id,
          events,
          response_tx,
          event_rx,
          unsubscribe_rx,
          disconnection_rx,
        ));

        ClientResponseData::EventSubscribe(EventSubscribeData {
          subscription_id,
        })
      }
      AppCommand::Unsub { subscription_id } => {
        self
          .unsubscribe_tx
          .send(subscription_id)
          .context("Failed to unsubscribe from event.")?;

        ClientResponseData::EventUnsubscribe
      }
      AppCommand::Start { .. } => bail!("Unsupported IPC command."),
    };

    Ok(response_data)
  }

  fn to_client_response_msg(
    client_message: String,
    response_data: anyhow::Result<ClientResponseData>,
  ) -> anyhow::Result<Message> {
    let error = response_data.as_ref().err().map(ToString::to_string);
    let success = response_data.as_ref().is_ok();

    let message = ServerMessage::ClientResponse(ClientResponseMessage {
      client_message,
      data: response_data.ok(),
      error,
      success,
    });

    let message_json = serde_json::to_string(&message)?;
    Ok(Message::Text(message_json.into()))
  }

  fn to_event_subscription_msg(
    subscription_id: Uuid,
    sequence: u64,
    event: WmEvent,
  ) -> anyhow::Result<Message> {
    let message =
      ServerMessage::EventSubscription(EventSubscriptionMessage {
        sequence,
        data: Some(event),
        error: None,
        subscription_id,
        success: true,
      });

    let message_json = serde_json::to_string(&message)?;
    Ok(Message::Text(message_json.into()))
  }

  pub fn process_event(&mut self, event: WmEvent) -> anyhow::Result<()> {
    let event_type = match event {
      WmEvent::ApplicationExiting => SubscribableEvent::ApplicationExiting,
      WmEvent::BindingModesChanged { .. } => {
        SubscribableEvent::BindingModesChanged
      }
      WmEvent::FocusChanged { .. } => SubscribableEvent::FocusChanged,
      WmEvent::FocusedContainerMoved { .. } => {
        SubscribableEvent::FocusedContainerMoved
      }
      WmEvent::MonitorAdded { .. } => SubscribableEvent::MonitorAdded,
      WmEvent::MonitorUpdated { .. } => SubscribableEvent::MonitorUpdated,
      WmEvent::MonitorRemoved { .. } => SubscribableEvent::MonitorRemoved,
      WmEvent::TilingDirectionChanged { .. } => {
        SubscribableEvent::TilingDirectionChanged
      }
      WmEvent::UserConfigChanged { .. } => {
        SubscribableEvent::UserConfigChanged
      }
      WmEvent::WindowManaged { .. } => SubscribableEvent::WindowManaged,
      WmEvent::WindowUnmanaged { .. } => {
        SubscribableEvent::WindowUnmanaged
      }
      WmEvent::WorkspaceActivated { .. } => {
        SubscribableEvent::WorkspaceActivated
      }
      WmEvent::WorkspaceDeactivated { .. } => {
        SubscribableEvent::WorkspaceDeactivated
      }
      WmEvent::WorkspaceUpdated { .. } => {
        SubscribableEvent::WorkspaceUpdated
      }
      WmEvent::PauseChanged { .. } => SubscribableEvent::PauseChanged,
    };

    self.event_sequence += 1;
    self
      .event_tx
      .send((self.event_sequence, event_type, event))
      .map_err(|err| anyhow::anyhow!("Failed to send event: {}", err))?;

    Ok(())
  }

  pub fn stop(&self) {
    info!("Shutting down IPC server.");
    self.abort_handle.abort();
  }
}

/// Browser-originated WebSockets must never enter the native command API.
/// Native clients (CLI, watcher, YASB) send no Origin header. Validate
/// Host as well so a rebinding hostname cannot address the loopback
/// listener.
fn validate_handshake(
  request: &Request,
  response: Response,
  port: u16,
) -> Result<Response, ErrorResponse> {
  let local_host = request
    .headers()
    .get(HOST)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.parse::<Authority>().ok())
    .is_some_and(|authority| {
      matches!(
        authority.host().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "[::1]"
      ) && authority.port_u16() == Some(port)
    });
  if request.headers().contains_key(ORIGIN) || !local_host {
    let mut denied = ErrorResponse::new(Some(
      "IPC accepts native loopback clients without Origin only.".into(),
    ));
    *denied.status_mut() = StatusCode::FORBIDDEN;
    return Err(denied);
  }
  Ok(response)
}

async fn forward_subscription(
  subscription_id: Uuid,
  events: Vec<SubscribableEvent>,
  response_tx: mpsc::UnboundedSender<Message>,
  mut event_rx: broadcast::Receiver<(u64, SubscribableEvent, WmEvent)>,
  mut unsubscribe_rx: broadcast::Receiver<Uuid>,
  mut disconnection_rx: broadcast::Receiver<()>,
) {
  loop {
    let message = tokio::select! {
      _ = disconnection_rx.recv() => break,
      result = unsubscribe_rx.recv() => {
        match result {
          Ok(id) if id == subscription_id => break,
          Err(broadcast::error::RecvError::Closed) => break,
          _ => continue,
        }
      }
      result = event_rx.recv() => {
        match result {
          Ok((sequence, event_type, event)) => {
            if !events.contains(&event_type) && !events.contains(&SubscribableEvent::All) { continue; }
            IpcServer::to_event_subscription_msg(subscription_id, sequence, event)
          }
          Err(broadcast::error::RecvError::Lagged(skipped)) => {
            // Surface the gap, then keep receiving. Consumers rebuild from
            // query windows and discard buffered events up to its watermark.
            serde_json::to_string(&ServerMessage::EventSubscription(EventSubscriptionMessage {
              sequence: 0, data: None, subscription_id, success: false,
              error: Some(format!("Event stream lagged by {skipped} messages; resynchronize with query windows.")),
            })).map(|json| Message::Text(json.into())).map_err(Into::into)
          }
          Err(broadcast::error::RecvError::Closed) => break,
        }
      }
    };
    if let Err(error) = message
      .and_then(|message| response_tx.send(message).map_err(Into::into))
    {
      tracing::debug!(%error, "Event subscription ended");
      break;
    }
  }
}

impl Drop for IpcServer {
  fn drop(&mut self) {
    self.stop();
  }
}

#[cfg(test)]
mod connection_tests {
  use super::*;

  #[tokio::test]
  async fn handshake_rejects_every_origin_and_non_loopback_host_before_commands(
  ) {
    use tokio_tungstenite::tungstenite::{
      client::IntoClientRequest, http::HeaderValue,
    };
    for (origin, bad_host, allowed) in [
      (None, false, true),
      (Some("https://untrusted.invalid"), false, false),
      (Some("http://localhost"), false, false),
      (Some("null"), false, false),
      (None, true, false),
    ] {
      let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
      let address = listener.local_addr().unwrap();
      let (tx, mut commands) = mpsc::unbounded_channel();
      let server = tokio::spawn(async move {
        let (socket, peer) = listener.accept().await.unwrap();
        IpcServer::handle_connection(socket, peer, tx).await
      });
      let mut request =
        format!("ws://{address}").into_client_request().unwrap();
      if let Some(origin) = origin {
        request
          .headers_mut()
          .insert(ORIGIN, HeaderValue::from_str(origin).unwrap());
      }
      if bad_host {
        request.headers_mut().insert(
          HOST,
          HeaderValue::from_str(&format!(
            "attacker.invalid:{}",
            address.port()
          ))
          .unwrap(),
        );
      }
      let result = tokio_tungstenite::connect_async(request).await;
      assert_eq!(
        result.is_ok(),
        allowed,
        "origin={origin:?}, bad_host={bad_host}"
      );
      match result {
        Ok((mut client, _)) => {
          client.close(None).await.unwrap();
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
          assert_eq!(response.status(), StatusCode::FORBIDDEN)
        }
        Err(error) => panic!("Unexpected handshake error: {error}"),
      }
      let outcome =
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
          .await
          .unwrap()
          .unwrap();
      assert_eq!(outcome.is_ok(), allowed);
      assert!(
        commands.try_recv().is_err(),
        "Rejected clients must not enqueue commands"
      );
    }
  }

  #[tokio::test]
  async fn lagged_subscription_reports_gap_and_keeps_forwarding() {
    let id = Uuid::new_v4();
    let (events, receiver) = broadcast::channel(16);
    let (_unsub, unsub_rx) = broadcast::channel(16);
    let (disconnect, disconnect_rx) = broadcast::channel(16);
    let (responses, mut messages) = mpsc::unbounded_channel();
    for sequence in 1..=32 {
      events
        .send((
          sequence,
          SubscribableEvent::ApplicationExiting,
          WmEvent::ApplicationExiting,
        ))
        .unwrap();
    }
    let forwarding = tokio::spawn(forward_subscription(
      id,
      vec![SubscribableEvent::All],
      responses,
      receiver,
      unsub_rx,
      disconnect_rx,
    ));
    let gap = tokio::time::timeout(
      std::time::Duration::from_secs(1),
      messages.recv(),
    )
    .await
    .unwrap()
    .unwrap();
    let ServerMessage::EventSubscription(gap) =
      serde_json::from_str(gap.to_text().unwrap()).unwrap()
    else {
      panic!("Missing gap notification")
    };
    assert!(!gap.success);
    assert!(gap.data.is_none());
    assert!(gap.error.unwrap().contains("lagged"));
    for expected in 17..=32 {
      let message = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        messages.recv(),
      )
      .await
      .unwrap()
      .unwrap();
      let ServerMessage::EventSubscription(event) =
        serde_json::from_str(message.to_text().unwrap()).unwrap()
      else {
        panic!("Missing event")
      };
      assert!(event.success);
      assert_eq!(event.sequence, expected);
    }
    events
      .send((
        33,
        SubscribableEvent::ApplicationExiting,
        WmEvent::ApplicationExiting,
      ))
      .unwrap();
    let message = tokio::time::timeout(
      std::time::Duration::from_secs(1),
      messages.recv(),
    )
    .await
    .unwrap()
    .unwrap();
    let ServerMessage::EventSubscription(event) =
      serde_json::from_str(message.to_text().unwrap()).unwrap()
    else {
      panic!("Missing final event")
    };
    assert_eq!(event.sequence, 33);
    disconnect.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), forwarding)
      .await
      .unwrap()
      .unwrap();
  }

  #[tokio::test]
  async fn window_snapshot_watermark_includes_queued_committed_events() {
    let (mut state, mut config, _, _, _, _) =
      crate::layout_integration_tests::fixture();
    state.test_finish_initialization();
    let mut wm = crate::layout_integration_tests::manager(state);
    wm.state
      .emit_event(WmEvent::PauseChanged { is_paused: false });
    let task = tokio::spawn(std::future::pending::<()>());
    let (event_tx, event_rx) = broadcast::channel(16);
    let (unsubscribe_tx, unsubscribe_rx) = broadcast::channel(16);
    let (_, message_rx) = mpsc::unbounded_channel();
    let mut server = IpcServer {
      abort_handle: task.abort_handle(),
      message_rx,
      _event_rx: event_rx,
      event_tx,
      event_sequence: 0,
      _unsubscribe_rx: unsubscribe_rx,
      unsubscribe_tx,
    };
    let (response_tx, mut response_rx) = mpsc::unbounded_channel();
    let (disconnect, _) = broadcast::channel(16);
    server
      .process_message(
        "query windows".into(),
        &response_tx,
        &disconnect,
        &mut wm,
        &mut config,
      )
      .unwrap();
    let message = response_rx.recv().await.unwrap();
    let ServerMessage::ClientResponse(response) =
      serde_json::from_str(message.to_text().unwrap()).unwrap()
    else {
      panic!("Missing snapshot")
    };
    let Some(ClientResponseData::Windows(snapshot)) = response.data else {
      panic!("Missing windows")
    };
    assert_eq!(snapshot.event_sequence, 1);
    assert_eq!(snapshot.windows.len(), 2);
    assert!(wm.event_rx.try_recv().is_err());
  }

  /// Exercises the real socket handler with a fake WM responder.
  async fn disconnect(
    request: &str,
    reply: bool,
    graceful: bool,
  ) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
      let (socket, peer) = listener.accept().await?;
      IpcServer::handle_connection(socket, peer, tx).await
    });
    let (mut client, _) =
      tokio_tungstenite::connect_async(format!("ws://{address}")).await?;
    client.send(Message::Text(request.into())).await?;
    let (_, responses, _) = rx.recv().await.context("Missing request")?;
    if reply {
      responses.send(Message::Text("{}".into()))?;
      client.next().await.context("Missing reply")??;
    }
    if graceful {
      client.close(None).await?;
    }
    drop(client);
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
      .await???;
    Ok(())
  }

  #[tokio::test]
  async fn clean_query_close_is_successful_without_subscribers() {
    disconnect("query windows", true, true).await.unwrap();
  }

  #[tokio::test]
  async fn abrupt_query_close_after_reply_is_expected() {
    disconnect("query windows", true, false).await.unwrap();
  }

  #[tokio::test]
  async fn abrupt_close_before_reply_remains_an_error() {
    assert!(disconnect("query windows", false, false).await.is_err());
  }

  #[tokio::test]
  async fn abrupt_subscription_close_remains_an_error() {
    assert!(disconnect("sub --events all", true, false).await.is_err());
  }
}

#[cfg(test)]
mod transaction_tests;
