use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{ContainerDto, TilingDirection, WmEvent};

pub const DEFAULT_IPC_PORT: u32 = 6123;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "messageType", rename_all = "snake_case")]
pub enum ServerMessage {
  ClientResponse(ClientResponseMessage),
  EventSubscription(EventSubscriptionMessage),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientResponseMessage {
  pub client_message: String,
  pub data: Option<ClientResponseData>,
  pub error: Option<String>,
  pub success: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ClientResponseData {
  AppMetadata(AppMetadataData),
  BindingModes(BindingModesData),
  Command(CommandData),
  EventSubscribe(EventSubscribeData),
  EventUnsubscribe,
  Focused(FocusedData),
  Monitors(MonitorsData),
  TilingDirection(TilingDirectionData),
  Windows(WindowsData),
  Workspaces(WorkspacesData),
  Paused(bool),
  Layout(serde_json::Value),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppMetadataData {
  pub version: String,
  #[serde(default)]
  pub build_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingModesData {
  /// Configuration is transmitted in its output format, with already
  /// parsed commands. Preserve it as JSON when reading it from the wire.
  pub binding_modes: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandData {
  pub subject_container_id: Uuid,
  /// The command committed, and the WM still has native work outstanding.
  /// A client can inspect it with `query layout-status`.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub sync_pending: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSubscribeData {
  pub subscription_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusedData {
  pub focused: ContainerDto,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorsData {
  pub monitors: Vec<ContainerDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TilingDirectionData {
  pub tiling_direction: TilingDirection,
  pub direction_container: ContainerDto,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsData {
  pub windows: Vec<ContainerDto>,
  /// Event watermark of this coherent snapshot. Optional for older peers.
  #[serde(default)]
  pub event_sequence: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacesData {
  pub workspaces: Vec<ContainerDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSubscriptionMessage {
  #[serde(default)]
  pub sequence: u64,
  pub data: Option<WmEvent>,
  pub error: Option<String>,
  pub subscription_id: Uuid,
  pub success: bool,
}

#[cfg(test)]
mod tests {
  use serde_json::{from_value, json, to_value};

  use super::*;

  #[test]
  fn command_response_accepts_old_payload_and_omits_completed_sync_flag(
  ) -> anyhow::Result<()> {
    let subject = Uuid::new_v4();
    let old = json!({"subjectContainerId": subject});
    let mut command: CommandData = from_value(old.clone())?;
    assert!(!command.sync_pending);
    assert_eq!(to_value(&command)?, old);
    command.sync_pending = true;
    assert_eq!(
      to_value(command)?,
      json!({"subjectContainerId": subject, "syncPending": true})
    );
    Ok(())
  }

  #[test]
  fn windows_snapshot_accepts_older_message_and_serializes_watermark(
  ) -> anyhow::Result<()> {
    let legacy = json!({
      "messageType": "client_response",
      "clientMessage": "query windows",
      "success": true,
      "error": null,
      "data": { "windows": [] }
    });
    let message: ServerMessage = from_value(legacy)?;
    let ServerMessage::ClientResponse(mut response) = message else {
      anyhow::bail!("Expected a client response.");
    };
    let Some(ClientResponseData::Windows(snapshot)) = &mut response.data
    else {
      anyhow::bail!("Expected a typed window snapshot.");
    };
    assert!(snapshot.windows.is_empty());
    assert_eq!(snapshot.event_sequence, 0);
    snapshot.event_sequence = 42;

    let encoded = to_value(ServerMessage::ClientResponse(response))?;
    assert_eq!(encoded["messageType"], "client_response");
    assert_eq!(encoded["data"]["eventSequence"], 42);
    Ok(())
  }

  #[test]
  fn subscription_accepts_older_message_without_a_sequence(
  ) -> anyhow::Result<()> {
    let message: ServerMessage = from_value(json!({
      "messageType": "event_subscription",
      "subscriptionId": "00000000-0000-0000-0000-000000000042",
      "success": true,
      "data": { "eventType": "application_exiting" }
    }))?;
    let ServerMessage::EventSubscription(event) = message else {
      anyhow::bail!("Expected a subscription message.");
    };
    assert_eq!(event.sequence, 0);
    assert!(matches!(event.data, Some(WmEvent::ApplicationExiting)));
    Ok(())
  }

  #[test]
  fn older_config_events_and_binding_mode_responses_keep_their_nested_json(
  ) -> anyhow::Result<()> {
    let mode = json!({
      "name": "resize mode",
      "displayName": "Resize",
      "keybindings": [{
        "bindings": ["alt+r"],
        "commands": [{"Resize": {"width": "+2%", "height": null}}, "WmRedraw"]
      }]
    });
    for data in [
      json!({"eventType": "binding_modes_changed", "newBindingModes": [mode.clone()]}),
      json!({
        "eventType": "user_config_changed",
        "configPath": "C:\\profile\\config.yaml",
        "configString": "general: {}",
        "parsedConfig": {"bindingModes": [mode.clone()], "general": {"hideMethod": "cloak"}}
      }),
    ] {
      let wire = json!({
        "messageType": "event_subscription",
        "subscriptionId": "00000000-0000-0000-0000-000000000042",
        "success": true, "data": data
      });
      let event: ServerMessage = from_value(wire)?;
      assert_eq!(to_value(event)?["data"], data);
    }
    let data = json!({ "bindingModes": [mode] });
    let reply: ServerMessage = from_value(json!({
      "messageType": "client_response", "clientMessage": "q binding-modes",
      "success": true, "data": data
    }))?;
    assert!(
      matches!(&reply, ServerMessage::ClientResponse(response) if matches!(response.data, Some(ClientResponseData::BindingModes(_))))
    );
    assert_eq!(to_value(reply)?["data"], data);
    Ok(())
  }
}
