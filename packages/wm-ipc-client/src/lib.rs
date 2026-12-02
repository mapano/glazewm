use std::{collections::VecDeque, net::SocketAddr};

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{
  connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;
use wm_common::{
  ClientResponseMessage, EventSubscriptionMessage, ServerMessage,
  DEFAULT_IPC_PORT,
};

pub struct IpcClient {
  stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
  inbox: VecDeque<ServerMessage>,
}

impl IpcClient {
  /// Sends the WebSocket closing handshake before dropping a short client.
  pub async fn close(&mut self) -> anyhow::Result<()> {
    self
      .stream
      .close(None)
      .await
      .context("Failed to close IPC connection.")
  }
  pub async fn connect() -> anyhow::Result<Self> {
    Self::connect_at(format!("127.0.0.1:{DEFAULT_IPC_PORT}").parse()?)
      .await
  }

  /// Connects to the local IPC socket, including an independently bound
  /// port.
  pub async fn connect_at(address: SocketAddr) -> anyhow::Result<Self> {
    anyhow::ensure!(address.ip().is_loopback(), "IPC is local only.");
    let (stream, _) = connect_async(format!("ws://{address}"))
      .await
      .context("Failed to connect to IPC server.")?;

    Ok(Self {
      stream,
      inbox: VecDeque::new(),
    })
  }

  /// Sends a message to the IPC server.
  pub async fn send(&mut self, message: &str) -> anyhow::Result<()> {
    self
      .stream
      .send(Message::Text(message.into()))
      .await
      .context("Failed to send command.")?;

    Ok(())
  }

  /// Waits and returns the next reply from the IPC server.
  pub async fn next_message(&mut self) -> anyhow::Result<ServerMessage> {
    if let Some(message) = self.inbox.pop_front() {
      return Ok(message);
    }
    self
      .read_message()
      .await?
      .context("IPC connection closed before a response.")
  }

  async fn read_message(
    &mut self,
  ) -> anyhow::Result<Option<ServerMessage>> {
    loop {
      let Some(response) = self.stream.next().await else {
        return Ok(None);
      };
      let response = response.context("Failed to receive response.")?;

      match response {
        Message::Text(_) | Message::Binary(_) => {
          return Ok(Some(serde_json::from_str(response.to_text()?)?));
        }
        Message::Ping(_) => self.stream.flush().await?,
        Message::Close(_) => {
          self.stream.flush().await?;
          return Ok(None);
        }
        _ => {}
      }
    }
  }

  async fn receive_matching(
    &mut self,
    matches: impl Fn(&ServerMessage) -> bool,
  ) -> anyhow::Result<Option<ServerMessage>> {
    if let Some(index) = self.inbox.iter().position(&matches) {
      return Ok(self.inbox.remove(index));
    }
    while let Some(message) = self.read_message().await? {
      if matches(&message) {
        return Ok(Some(message));
      }
      anyhow::ensure!(
        self.inbox.len() < 1024,
        "Too many unread IPC messages."
      );
      self.inbox.push_back(message);
    }
    Ok(None)
  }

  /// Waits for the echoed request and keeps other messages available.
  pub async fn receive_response(
    &mut self,
    request: &str,
  ) -> anyhow::Result<ClientResponseMessage> {
    match self.receive_matching(|message| matches!(message,
      ServerMessage::ClientResponse(response) if response.client_message == request
    )).await? {
      Some(ServerMessage::ClientResponse(response)) => Ok(response),
      _ => anyhow::bail!("IPC connection closed before replying to {request}."),
    }
  }

  /// Returns `None` on a clean end to the socket.
  pub async fn receive_event(
    &mut self,
    subscription_id: &Uuid,
  ) -> anyhow::Result<Option<EventSubscriptionMessage>> {
    match self.receive_matching(|message| matches!(message,
      ServerMessage::EventSubscription(event) if &event.subscription_id == subscription_id
    )).await? {
      Some(ServerMessage::EventSubscription(event)) => Ok(Some(event)),
      _ => Ok(None),
    }
  }

  pub async fn client_response(
    &mut self,
    client_message: &str,
  ) -> Option<ClientResponseMessage> {
    self.receive_response(client_message).await.ok()
  }

  pub async fn event_subscription(
    &mut self,
    subscription_id: &Uuid,
  ) -> Option<EventSubscriptionMessage> {
    self.receive_event(subscription_id).await.ok().flatten()
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use serde_json::json;
  use tokio::{net::TcpListener, time::timeout};
  use tokio_tungstenite::accept_async;

  use super::*;

  #[tokio::test]
  async fn response_wait_survives_ping_and_preserves_out_of_order_replies(
  ) -> anyhow::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let server = async {
      let (tcp, _) = listener.accept().await?;
      let mut socket = accept_async(tcp).await?;
      let request = socket.next().await.context("Missing request.")??;
      assert_eq!(request.to_text()?, "query paused");
      let other =
        socket.next().await.context("Missing second request.")??;
      assert_eq!(other.to_text()?, "query other");

      socket.send(Message::Ping(vec![7].into())).await?;
      let pong = socket.next().await.context("Missing pong.")??;
      assert_eq!(pong, Message::Pong(vec![7].into()));

      for (command, data) in
        [("query other", false), ("query paused", true)]
      {
        socket
          .send(Message::Text(
            json!({
              "messageType": "client_response",
              "clientMessage": command,
              "success": true,
              "data": data,
            })
            .to_string()
            .into(),
          ))
          .await?;
      }
      anyhow::Ok(())
    };
    let client = async {
      let mut client = IpcClient::connect_at(address).await?;
      client.send("query paused").await?;
      client.send("query other").await?;
      let reply = client
        .client_response("query paused")
        .await
        .context("Missing query response.")?;
      assert!(reply.success);
      assert!(matches!(
        reply.data,
        Some(wm_common::ClientResponseData::Paused(true))
      ));
      let earlier = client.receive_response("query other").await?;
      assert!(matches!(
        earlier.data,
        Some(wm_common::ClientResponseData::Paused(false))
      ));
      anyhow::Ok(())
    };

    timeout(Duration::from_secs(5), async {
      tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
  }

  #[tokio::test]
  async fn subscription_wait_preserves_early_events_and_a_clean_close(
  ) -> anyhow::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let id = Uuid::new_v4();
    let command = "sub -e application_exiting";
    let server = async {
      let (tcp, _) = listener.accept().await?;
      let mut socket = accept_async(tcp).await?;
      assert_eq!(
        socket
          .next()
          .await
          .context("Missing request.")??
          .to_text()?,
        command
      );
      for value in [
        json!({"messageType": "event_subscription", "subscriptionId": id, "success": true, "data": {"eventType": "application_exiting"}}),
        json!({"messageType": "client_response", "clientMessage": command, "success": true, "data": {"subscriptionId": id}}),
      ] {
        socket.send(Message::Text(value.to_string().into())).await?;
      }
      socket.close(None).await?;
      anyhow::Ok(())
    };
    let client = async {
      let mut client = IpcClient::connect_at(address).await?;
      client.send(command).await?;
      let reply = client.receive_response(command).await?;
      assert!(reply.success);
      let event = client
        .receive_event(&id)
        .await?
        .context("Early legacy event was lost.")?;
      assert_eq!(event.sequence, 0);
      assert!(matches!(
        event.data,
        Some(wm_common::WmEvent::ApplicationExiting)
      ));
      assert!(client.receive_event(&id).await?.is_none());
      anyhow::Ok(())
    };
    timeout(Duration::from_secs(5), async {
      tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
  }
}
