use std::net::SocketAddr;

use anyhow::{bail, Context};
use futures_util::{SinkExt, StreamExt};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::mpsc,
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
use wm_common::{AppCommand, ServerMessage};

pub(crate) struct CommandRequest {
  pub message: String,
  pub(super) command: anyhow::Result<AppCommand>,
  pub(super) response: mpsc::UnboundedSender<ServerMessage>,
}

impl CommandRequest {
  pub(super) fn new(
    message: String,
    response: mpsc::UnboundedSender<ServerMessage>,
  ) -> Self {
    let command =
      AppCommand::parse_ipc(&message).map_err(anyhow::Error::from);
    Self {
      message,
      command,
      response,
    }
  }
}

pub(super) fn accept(
  listener: TcpListener,
  commands: mpsc::UnboundedSender<CommandRequest>,
) -> task::AbortHandle {
  task::spawn(async move {
    while let Ok((stream, addr)) = listener.accept().await {
      let commands = commands.clone();
      task::spawn(async move {
        if let Err(error) = handle_connection(stream, addr, commands).await
        {
          tracing::warn!(%addr, %error, "IPC connection ended");
        }
      });
    }
  })
  .abort_handle()
}

pub(super) async fn handle_connection(
  stream: TcpStream,
  addr: SocketAddr,
  commands: mpsc::UnboundedSender<CommandRequest>,
) -> anyhow::Result<()> {
  tracing::info!(%addr, "Incoming IPC connection");
  let port = stream.local_addr()?.port();
  let stream = accept_hdr_async(
    stream,
    move |request: &Request, response: Response| {
      validate_handshake(request, response, port)
    },
  )
  .await
  .context("Error during websocket handshake.")?;
  let (mut outgoing, mut incoming) = stream.split();
  let (response, mut replies) = mpsc::unbounded_channel();
  let mut pending = 0usize;
  let mut query_only = true;
  let mut replied = false;
  loop {
    tokio::select! {
      Some(reply) = replies.recv() => {
        let is_response = matches!(reply, ServerMessage::ClientResponse(_));
        outgoing.send(Message::Text(serde_json::to_string(&reply)?.into())).await?;
        if is_response {
          pending = pending.saturating_sub(1);
          replied = true;
        }
      }
      message = incoming.next() => {
        match message {
          Some(Ok(message)) if message.is_close() => {
            outgoing.flush().await?;
            return Ok(());
          }
          Some(Ok(Message::Ping(_))) => outgoing.flush().await?,
          Some(Ok(message)) if message.is_text() || message.is_binary() => {
            let request = CommandRequest::new(message.to_text()?.to_owned(), response.clone());
            query_only &= matches!(&request.command, Ok(AppCommand::Query { .. }));
            pending += 1;
            commands.send(request)?;
          }
          Some(Ok(_)) => {}
          Some(Err(error)) => {
            if query_only && replied && pending == 0
              && matches!(error, tokio_tungstenite::tungstenite::Error::Protocol(
                tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake
              ) | tokio_tungstenite::tungstenite::Error::Io(_)) {
              return Ok(());
            }
            bail!("WebSocket error: {error}");
          }
          None => return Ok(()),
        }
      }
    }
  }
}

/// Keeps the native loopback protocol unavailable to browser origins.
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
