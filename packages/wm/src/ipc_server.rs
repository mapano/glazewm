use std::collections::HashMap;

use tokio::{
  net::TcpListener,
  sync::{broadcast, mpsc, oneshot},
  task,
};
use uuid::Uuid;
use wm_common::{
  AppCommand, ClientResponseData, ClientResponseMessage,
  EventSubscribeData, EventSubscriptionMessage, QueryCommand,
  ServerMessage, SubscribableEvent, WmEvent, DEFAULT_IPC_PORT,
};

use crate::{user_config::UserConfig, wm::WindowManager};

mod commands;
mod transport;

use transport::CommandRequest;

type PublishedEvent = (u64, SubscribableEvent, WmEvent);

pub struct IpcServer {
  abort_handle: task::AbortHandle,
  pub(crate) message_rx: mpsc::UnboundedReceiver<CommandRequest>,
  event_tx: broadcast::Sender<PublishedEvent>,
  event_sequence: u64,
  subscriptions: HashMap<Uuid, oneshot::Sender<()>>,
}

impl IpcServer {
  pub async fn start() -> anyhow::Result<Self> {
    let address = format!("127.0.0.1:{DEFAULT_IPC_PORT}");
    let listener = TcpListener::bind(&address).await?;
    tracing::info!(%address, "IPC server started");
    let (sender, receiver) = mpsc::unbounded_channel();
    Ok(Self::new(transport::accept(listener, sender), receiver))
  }

  fn new(
    abort_handle: task::AbortHandle,
    message_rx: mpsc::UnboundedReceiver<CommandRequest>,
  ) -> Self {
    Self {
      abort_handle,
      message_rx,
      event_tx: broadcast::channel(16).0,
      event_sequence: 0,
      subscriptions: HashMap::new(),
    }
  }

  pub(crate) fn process_message(
    &mut self,
    request: CommandRequest,
    wm: &mut WindowManager,
    config: &mut UserConfig,
    mut observe_event: impl FnMut(
      &WmEvent,
      &crate::wm_state::WmState,
      &UserConfig,
    ),
  ) -> anyhow::Result<()> {
    let CommandRequest {
      message,
      command,
      response,
    } = request;
    self.subscriptions.retain(|_, stop| !stop.is_closed());

    // Drain committed events so query windows describes the same moment
    // as its event watermark.
    if matches!(
      &command,
      Ok(AppCommand::Query {
        command: QueryCommand::Windows
      })
    ) {
      while let Ok(event) = wm.event_rx.try_recv() {
        observe_event(&event, &wm.state, config);
        self.process_event(event);
      }
    }

    let data = match command {
      Ok(AppCommand::Sub { events }) => {
        return self.subscribe(message, response, events)
      }
      Ok(AppCommand::Unsub { subscription_id }) => {
        if let Some(stop) = self.subscriptions.remove(&subscription_id) {
          let _ = stop.send(());
        }
        Ok(ClientResponseData::EventUnsubscribe)
      }
      Ok(command) => {
        commands::execute(command, self.event_sequence, wm, config)
      }
      Err(error) => Err(error),
    };
    send_response(message, &response, data)
  }

  fn subscribe(
    &mut self,
    message: String,
    response: mpsc::UnboundedSender<ServerMessage>,
    events: Vec<SubscribableEvent>,
  ) -> anyhow::Result<()> {
    let id = Uuid::new_v4();
    let event_rx = self.event_tx.subscribe();
    let (stop, unsubscribe) = oneshot::channel();
    send_response(
      message,
      &response,
      Ok(ClientResponseData::EventSubscribe(EventSubscribeData {
        subscription_id: id,
      })),
    )?;
    self.subscriptions.insert(id, stop);
    task::spawn(forward_subscription(
      id,
      events,
      response,
      event_rx,
      unsubscribe,
    ));
    Ok(())
  }

  pub fn process_event(&mut self, event: WmEvent) {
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
    let _ = self.event_tx.send((self.event_sequence, event_type, event));
  }

  fn stop(&self) {
    tracing::info!("Shutting down IPC listener");
    self.abort_handle.abort();
  }
}

fn send_response(
  client_message: String,
  response: &mpsc::UnboundedSender<ServerMessage>,
  result: anyhow::Result<ClientResponseData>,
) -> anyhow::Result<()> {
  let error = result.as_ref().err().map(ToString::to_string);
  let success = result.is_ok();
  response
    .send(ServerMessage::ClientResponse(ClientResponseMessage {
      client_message,
      data: result.ok(),
      error,
      success,
    }))
    .map_err(|_| {
      anyhow::anyhow!("IPC connection closed before the reply.")
    })
}

async fn forward_subscription(
  id: Uuid,
  events: Vec<SubscribableEvent>,
  response: mpsc::UnboundedSender<ServerMessage>,
  mut incoming: broadcast::Receiver<PublishedEvent>,
  unsubscribe: oneshot::Receiver<()>,
) {
  let cancel = async {
    // Dropping the server closes the event stream. Let buffered events
    // drain even if the server drops its subscription registry first.
    if unsubscribe.await.is_err() {
      std::future::pending::<()>().await;
    }
  };
  tokio::pin!(cancel);
  loop {
    let message = tokio::select! {
      biased;
      () = &mut cancel => break,
      () = response.closed() => break,
      event = incoming.recv() => match event {
        Ok((sequence, kind, event)) => {
          if !events.contains(&kind) && !events.contains(&SubscribableEvent::All) {
            continue;
          }
          EventSubscriptionMessage { sequence, data: Some(event), error: None, subscription_id: id, success: true }
        }
        Err(broadcast::error::RecvError::Lagged(skipped)) => EventSubscriptionMessage {
          sequence: 0,
          data: None,
          subscription_id: id,
          success: false,
          error: Some(format!("Event stream lagged by {skipped} messages; resynchronize with query windows.")),
        },
        Err(broadcast::error::RecvError::Closed) => break,
      }
    };
    if response
      .send(ServerMessage::EventSubscription(message))
      .is_err()
    {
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
  use anyhow::Context;
  use futures_util::{SinkExt, StreamExt};
  use tokio_tungstenite::tungstenite::{
    http::{
      header::{HOST, ORIGIN},
      StatusCode,
    },
    Message,
  };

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
        transport::handle_connection(socket, peer, tx).await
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
    let (unsubscribe, unsubscribe_rx) = oneshot::channel();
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
      unsubscribe_rx,
    ));
    let gap = tokio::time::timeout(
      std::time::Duration::from_secs(1),
      messages.recv(),
    )
    .await
    .unwrap()
    .unwrap();
    let ServerMessage::EventSubscription(gap) = gap else {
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
      let ServerMessage::EventSubscription(event) = message else {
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
    let ServerMessage::EventSubscription(event) = message else {
      panic!("Missing final event")
    };
    assert_eq!(event.sequence, 33);
    unsubscribe.send(()).unwrap();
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
    let (_, message_rx) = mpsc::unbounded_channel();
    let mut server = IpcServer::new(task.abort_handle(), message_rx);
    let (response_tx, mut response_rx) = mpsc::unbounded_channel();
    let mut observed = 0;
    server
      .process_message(
        CommandRequest::new("query windows".into(), response_tx),
        &mut wm,
        &mut config,
        |event, _, _| {
          assert!(matches!(
            event,
            WmEvent::PauseChanged { is_paused: false }
          ));
          observed += 1;
        },
      )
      .unwrap();
    let message = response_rx.recv().await.unwrap();
    let ServerMessage::ClientResponse(response) = message else {
      panic!("Missing snapshot")
    };
    let Some(ClientResponseData::Windows(snapshot)) = response.data else {
      panic!("Missing windows")
    };
    assert_eq!(snapshot.event_sequence, 1);
    assert_eq!(observed, 1);
    assert_eq!(snapshot.windows.len(), 2);
    assert!(wm.event_rx.try_recv().is_err());
  }

  #[tokio::test]
  async fn subscription_ack_precedes_events_and_unsubscribe_cancels_only_its_stream(
  ) -> anyhow::Result<()> {
    let (state, mut config, _, _, _, _) =
      crate::layout_integration_tests::fixture();
    let mut wm = crate::layout_integration_tests::manager(state);
    let task = task::spawn(std::future::pending::<()>());
    let (_, commands) = mpsc::unbounded_channel();
    let mut server = IpcServer::new(task.abort_handle(), commands);
    let mut subscribers = Vec::new();
    for subscribe in ["sub -e pause_changed", "sub --events pause_changed"]
    {
      let (reply, mut outgoing) = mpsc::unbounded_channel();
      server.process_message(
        CommandRequest::new(subscribe.into(), reply),
        &mut wm,
        &mut config,
        |_, _, _| {},
      )?;
      server.process_event(WmEvent::PauseChanged { is_paused: true });
      let Some(ServerMessage::ClientResponse(response)) =
        outgoing.recv().await
      else {
        anyhow::bail!(
          "Expected subscription acknowledgement before events."
        );
      };
      assert_eq!(response.client_message, subscribe);
      let Some(ClientResponseData::EventSubscribe(data)) = response.data
      else {
        anyhow::bail!("Missing subscription identifier.");
      };
      subscribers.push((data.subscription_id, outgoing));
    }

    let (closed_id, mut closed) = subscribers.remove(0);
    let (kept_id, mut kept) = subscribers.remove(0);
    let (reply, mut response) = mpsc::unbounded_channel();
    let cancel = format!("unsub --id {closed_id}");
    server.process_message(
      CommandRequest::new(cancel.clone(), reply),
      &mut wm,
      &mut config,
      |_, _, _| {},
    )?;
    let Some(ServerMessage::ClientResponse(reply)) = response.recv().await
    else {
      anyhow::bail!("Expected unsubscribe response.");
    };
    assert!(reply.success);
    assert_eq!(reply.client_message, cancel);
    assert!(serde_json::to_value(reply)?["data"].is_null());

    server.process_event(WmEvent::PauseChanged { is_paused: false });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
      // Events already queued before Unsub may still be read. New ones
      // must only arrive on the remaining subscription.
      while let Some(message) = closed.recv().await {
        assert!(matches!(message, ServerMessage::EventSubscription(event) if event.sequence <= 2));
      }
      while let Some(ServerMessage::EventSubscription(event)) = kept.recv().await {
        assert_eq!(event.subscription_id, kept_id);
        if event.sequence == 3 {
          return Ok(());
        }
      }
      anyhow::bail!("Remaining subscription did not get new events.");
    }).await??;
    Ok(())
  }

  #[tokio::test]
  async fn quoted_workspace_name_survives_legacy_text_requests(
  ) -> anyhow::Result<()> {
    use crate::traits::CommonGetters as _;

    let (state, mut config, _, target, _, _) =
      crate::layout_integration_tests::fixture();
    let mut wm = crate::layout_integration_tests::manager(state);
    let task = task::spawn(std::future::pending::<()>());
    let (_, commands) = mpsc::unbounded_channel();
    let mut server = IpcServer::new(task.abort_handle(), commands);
    let mut settings = target.config();
    let old_name = settings.name.clone();
    settings.name = "Praca  O'Brien".into();
    target.set_config(settings.clone());
    config
      .value
      .workspaces
      .iter_mut()
      .filter(|workspace| workspace.name == old_name)
      .for_each(|workspace| workspace.clone_from(&settings));
    let message = r#"c focus --workspace "Praca  O'Brien""#;
    let (reply, mut outgoing) = mpsc::unbounded_channel();
    server.process_message(
      CommandRequest::new(message.into(), reply),
      &mut wm,
      &mut config,
      |_, _, _| {},
    )?;
    let Some(ServerMessage::ClientResponse(response)) =
      outgoing.recv().await
    else {
      anyhow::bail!("Missing focus response.");
    };
    assert!(response.success, "{:?}", response.error);
    assert_eq!(response.client_message, message);
    assert_eq!(
      wm.state
        .focused_container()
        .and_then(|item| item.workspace())
        .unwrap()
        .id(),
      target.id()
    );
    Ok(())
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
      transport::handle_connection(socket, peer, tx).await
    });
    let (mut client, _) =
      tokio_tungstenite::connect_async(format!("ws://{address}")).await?;
    client.send(Message::Text(request.into())).await?;
    let received = rx.recv().await.context("Missing request")?;
    if reply {
      send_response(
        received.message,
        &received.response,
        Ok(ClientResponseData::Paused(false)),
      )?;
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
