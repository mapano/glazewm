use anyhow::{bail, Context};
use uuid::Uuid;
use wm_common::{
  AppCommand, AppMetadataData, BindingModesData, ClientResponseData,
  CommandData, FocusedData, MonitorsData, QueryCommand,
  TilingDirectionData, WindowsData, WorkspacesData,
};

use crate::{
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm::WindowManager,
};

pub(super) fn execute(
  command: AppCommand,
  event_sequence: u64,
  wm: &mut WindowManager,
  config: &mut UserConfig,
) -> anyhow::Result<ClientResponseData> {
  let response = match command {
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
            "syncFailures":[],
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
      QueryCommand::Windows => ClientResponseData::Windows(WindowsData {
        event_sequence,
        windows: wm
          .state
          .windows()
          .into_iter()
          .map(|window| window.to_dto())
          .try_collect()?,
      }),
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
          binding_modes: wm
            .state
            .binding_modes
            .iter()
            .map(|mode| serde_json::json!(mode))
            .collect(),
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
      let result =
        wm.process_commands(&vec![command], subject_container_id, config)?;

      ClientResponseData::Command(CommandData {
        subject_container_id: result.value,
        sync_pending: result.sync_pending,
      })
    }
    _ => bail!("Unsupported IPC command."),
  };
  Ok(response)
}
