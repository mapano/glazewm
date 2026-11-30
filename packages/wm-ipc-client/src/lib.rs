#![allow(clippy::missing_errors_doc)]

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
    let server_addr = format!("ws://127.0.0.1:{DEFAULT_IPC_PORT}");

    let (stream, _) = connect_async(server_addr)
      .await
      .context("Failed to connect to IPC server.")?;

    Ok(Self { stream })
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
    loop {
      let response = self
        .stream
        .next()
        .await
        .context("IPC connection closed before a response.")?
        .context("Failed to receive response.")?;

      match response {
        Message::Text(_) | Message::Binary(_) => {
          return Ok(serde_json::from_str(response.to_text()?)?);
        }
        Message::Ping(_) => self.stream.flush().await?,
        Message::Close(_) => {
          self.stream.flush().await?;
          anyhow::bail!("IPC connection closed before a response.");
        }
        _ => {}
      }
    }
  }

  pub async fn client_response(
    &mut self,
    client_message: &str,
  ) -> Option<ClientResponseMessage> {
    while let Ok(response) = self.next_message().await {
      if let ServerMessage::ClientResponse(client_response) = response {
        if client_response.client_message == client_message {
          return Some(client_response);
        }
      }
    }

    None
  }

  pub async fn event_subscription(
    &mut self,
    subscription_id: &Uuid,
  ) -> Option<EventSubscriptionMessage> {
    while let Ok(response) = self.next_message().await {
      if let ServerMessage::EventSubscription(event_sub) = response {
        if &event_sub.subscription_id == subscription_id {
          return Some(event_sub);
        }
      }
    }

    None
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
  async fn response_wait_survives_ping_and_skips_unrelated_replies(
  ) -> anyhow::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let server = async {
      let (tcp, _) = listener.accept().await?;
      let mut socket = accept_async(tcp).await?;
      let request = socket.next().await.context("Missing request.")??;
      assert_eq!(request.to_text()?, "query paused");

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
      let (stream, _) = connect_async(format!("ws://{address}")).await?;
      let mut client = IpcClient { stream };
      client.send("query paused").await?;
      let reply = client
        .client_response("query paused")
        .await
        .context("Missing query response.")?;
      assert!(reply.success);
      assert!(matches!(
        reply.data,
        Some(wm_common::ClientResponseData::Paused(true))
      ));
      anyhow::Ok(())
    };

    timeout(Duration::from_secs(5), async {
      tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
  }
}
