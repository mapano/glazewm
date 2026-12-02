use std::{
  path::PathBuf,
  time::{Duration, Instant},
};

use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;
use wm_common::WmEvent;

use super::IpcServer;
use crate::{
  commands::general::retry_pending_sync,
  layout_integration_tests::{fixture, manager},
  layout_memory::LayoutSnapshot,
  traits::{CommonGetters, PositionGetters},
  user_config::UserConfig,
  wm::WindowManager,
};

struct TestConfig(PathBuf);

impl TestConfig {
  fn new(config: &mut UserConfig) -> Self {
    let path = std::env::temp_dir()
      .join(format!("glazewm-t05-{}.yaml", Uuid::new_v4()));
    config.path.clone_from(&path);
    Self(path)
  }

  fn write(
    &self,
    swap_target: Uuid,
    missing_target: Option<Uuid>,
  ) -> String {
    let mut contents = format!(
      "general:\n  remember_window_layout: true\n  config_reload_commands:\n    - 'swap --container-id {swap_target}'\n"
    );
    if let Some(missing_target) = missing_target {
      use std::fmt::Write as _;
      writeln!(contents, "    - 'swap --container-id {missing_target}'")
        .unwrap();
    }
    contents.push_str("window_behavior:\n  tiling_method: bsp\nworkspaces:\n  - name: '1'\n    display_name: renamed\n  - name: '2'\n");
    std::fs::write(&self.0, &contents).unwrap();
    contents
  }
}

impl Drop for TestConfig {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(&self.0);
  }
}

fn server() -> IpcServer {
  let task = tokio::spawn(std::future::pending::<()>());
  let (_, message_rx) = mpsc::unbounded_channel();
  let (event_tx, event_rx) = broadcast::channel(16);
  let (unsubscribe_tx, unsubscribe_rx) = broadcast::channel(16);
  IpcServer {
    abort_handle: task.abort_handle(),
    message_rx,
    _event_rx: event_rx,
    event_tx,
    event_sequence: 0,
    _unsubscribe_rx: unsubscribe_rx,
    unsubscribe_tx,
  }
}

fn request(
  server: &mut IpcServer,
  wm: &mut WindowManager,
  config: &mut UserConfig,
  message: &str,
) -> Value {
  let (response_tx, mut response_rx) = mpsc::unbounded_channel();
  let (disconnect, _) = broadcast::channel(16);
  server
    .process_message(message.into(), &response_tx, &disconnect, wm, config)
    .unwrap();
  let response = response_rx.try_recv().unwrap();
  serde_json::from_str(response.to_text().unwrap()).unwrap()
}

#[tokio::test]
async fn rejected_reload_restores_model_and_allows_corrected_command_retry(
) {
  let (mut state, mut config, workspace, _, a, b) = fixture();
  state.test_finish_initialization();
  state.pending_sync.queue_container_to_redraw(b.clone());
  let mut wm = manager(state);
  let mut server = server();
  let file = TestConfig::new(&mut config);
  let missing = Uuid::new_v4();
  file.write(b.id(), Some(missing));
  let command = format!("command --id {} wm-reload-config", a.id());
  let before = LayoutSnapshot::capture(&wm.state);
  let old_config = serde_yaml::to_string(&config.value).unwrap();
  let old_source = config.value_str.clone();
  let old_rect = a.to_rect().unwrap();
  let swap_rect = b.to_rect().unwrap();
  let old_workspace_config = workspace.config();

  let failure = request(&mut server, &mut wm, &mut config, &command);

  assert_eq!(failure["success"], false);
  assert!(failure["data"].is_null());
  assert!(failure["error"]
    .as_str()
    .unwrap()
    .contains("Swap target not found"));
  assert_eq!(LayoutSnapshot::capture(&wm.state), before);
  assert_eq!(a.to_rect().unwrap(), old_rect);
  assert_eq!(workspace.config(), old_workspace_config);
  assert_eq!(serde_yaml::to_string(&config.value).unwrap(), old_config);
  assert_eq!(config.value_str, old_source);
  assert_eq!(wm.state.pending_sync.containers_to_redraw().len(), 1);
  assert!(wm
    .state
    .pending_sync
    .containers_to_redraw()
    .contains_key(&b.id()));
  assert_eq!(wm.state.test_platform_sync.attempts, 0);
  assert!(wm.state.layout_memory.undo.is_empty());
  assert!(wm.state.layout_memory.redo.is_empty());
  assert!(wm.state.layout_memory.dirty_since.is_none());
  assert!(wm
    .state
    .layout_memory
    .history
    .back()
    .unwrap()
    .result
    .starts_with("rolled back:"));
  assert!(wm.event_rx.try_recv().is_err());

  let corrected = file.write(b.id(), None);
  let success = request(&mut server, &mut wm, &mut config, &command);

  assert_eq!(success["success"], true);
  assert_eq!(success["data"]["subjectContainerId"], a.id().to_string());
  assert!(success["data"].get("syncPending").is_none());
  assert_eq!(a.to_rect().unwrap(), swap_rect);
  assert_eq!(config.value_str, corrected);
  assert_eq!(workspace.config().display_name.as_deref(), Some("renamed"));
  assert_eq!(wm.state.test_platform_sync.attempts, 1);
  assert_eq!(wm.state.layout_memory.undo.len(), 1);
  assert_eq!(&**wm.state.layout_memory.undo.back().unwrap(), &before);
  assert_eq!(wm.state.layout_memory.history.len(), 2);
  let events =
    std::iter::from_fn(|| wm.event_rx.try_recv().ok()).collect::<Vec<_>>();
  assert_eq!(
    events
      .iter()
      .filter(|event| matches!(event, WmEvent::UserConfigChanged { .. }))
      .count(),
    1
  );
}

#[tokio::test]
async fn committed_reload_returns_pending_and_retry_only_synchronizes() {
  let (mut state, mut config, workspace, _, a, b) = fixture();
  state.test_finish_initialization();
  let mut wm = manager(state);
  let mut server = server();
  let file = TestConfig::new(&mut config);
  let source = file.write(b.id(), None);
  let before = LayoutSnapshot::capture(&wm.state);
  let swap_rect = b.to_rect().unwrap();
  let error = "Injected native failure";
  wm.state.test_platform_sync.failure = Some(error.into());

  let success = request(
    &mut server,
    &mut wm,
    &mut config,
    &format!("command --id {} wm-reload-config", a.id()),
  );

  assert_eq!(success["success"], true);
  assert!(success["error"].is_null());
  assert_eq!(success["data"]["subjectContainerId"], a.id().to_string());
  assert_eq!(success["data"]["syncPending"], true);
  let committed = LayoutSnapshot::capture(&wm.state);
  assert_ne!(committed, before);
  assert_eq!(a.to_rect().unwrap(), swap_rect);
  assert_eq!(config.value_str, source);
  assert_eq!(workspace.config().display_name.as_deref(), Some("renamed"));
  assert_eq!(wm.state.test_platform_sync.attempts, 1);
  assert_eq!(
    wm.state.test_platform_sync.last_layout.as_ref(),
    Some(&committed)
  );
  assert_eq!(wm.state.layout_memory.undo.len(), 1);
  assert_eq!(&**wm.state.layout_memory.undo.back().unwrap(), &before);
  assert!(wm.state.layout_memory.redo.is_empty());
  assert_eq!(wm.state.layout_memory.history.len(), 1);
  let record = wm.state.layout_memory.history.back().unwrap();
  assert_eq!(record.result, "committed");
  assert_eq!(record.sync_errors, vec![error]);
  let history =
    serde_json::to_value(&wm.state.layout_memory.history).unwrap();
  let dirty_since = wm.state.layout_memory.dirty_since;
  assert!(dirty_since.is_some());
  let events =
    std::iter::from_fn(|| wm.event_rx.try_recv().ok()).collect::<Vec<_>>();
  assert_eq!(
    events
      .iter()
      .filter(|event| matches!(event, WmEvent::UserConfigChanged { .. }))
      .count(),
    1
  );

  let status =
    request(&mut server, &mut wm, &mut config, "query layout-status");
  assert_eq!(status["data"]["layoutStatus"]["syncPending"], true);
  assert_eq!(
    status["data"]["layoutStatus"]["globalSyncFailure"]["error"],
    error
  );
  let failure =
    wm.state.layout_memory.global_sync_failure.as_mut().unwrap();
  failure.next_attempt = Instant::now() + Duration::from_secs(60);
  wm.state.test_platform_sync.failure = None;
  retry_pending_sync(&mut wm.state, &config).unwrap();
  assert_eq!(wm.state.test_platform_sync.attempts, 1);
  wm.state
    .layout_memory
    .global_sync_failure
    .as_mut()
    .unwrap()
    .next_attempt = Instant::now();

  retry_pending_sync(&mut wm.state, &config).unwrap();
  retry_pending_sync(&mut wm.state, &config).unwrap();

  assert_eq!(wm.state.test_platform_sync.attempts, 2);
  assert!(!wm.state.has_pending_platform_sync());
  assert_eq!(LayoutSnapshot::capture(&wm.state), committed);
  assert_eq!(a.to_rect().unwrap(), swap_rect);
  assert_eq!(config.value_str, source);
  assert_eq!(wm.state.layout_memory.undo.len(), 1);
  assert!(wm.state.layout_memory.redo.is_empty());
  assert_eq!(wm.state.layout_memory.dirty_since, dirty_since);
  assert_eq!(
    serde_json::to_value(&wm.state.layout_memory.history).unwrap(),
    history
  );
  assert!(wm.event_rx.try_recv().is_err());
  let status =
    request(&mut server, &mut wm, &mut config, "query layout-status");
  assert_eq!(status["data"]["layoutStatus"]["syncPending"], false);
  assert!(status["data"]["layoutStatus"]["globalSyncFailure"].is_null());
  assert!(status["data"]["layoutStatus"]["error"].is_null());
}

#[tokio::test]
async fn per_operation_failure_reports_pending_without_rewriting_history()
{
  let (state, mut config, _, _, a, _) = fixture();
  let mut wm = manager(state);
  let mut server = server();
  wm.state
    .layout_memory
    .diagnose("earlier command".into(), "committed".into());
  let error = "Injected geometry setter failure";
  assert!(!wm.state.layout_memory.sync_tasks.execute(
    a.id(),
    crate::sync_tasks::Operation::Geometry,
    "new bounds".into(),
    Instant::now(),
    || anyhow::bail!("{error}"),
  ));
  let history =
    serde_json::to_value(&wm.state.layout_memory.history).unwrap();

  let response =
    request(&mut server, &mut wm, &mut config, "command wm-redraw");

  assert_eq!(response["success"], true);
  assert_eq!(response["data"]["syncPending"], true);
  assert_eq!(wm.state.test_platform_sync.attempts, 1);
  assert_eq!(
    serde_json::to_value(&wm.state.layout_memory.history).unwrap(),
    history
  );
  let status =
    request(&mut server, &mut wm, &mut config, "query layout-status");
  assert!(status["data"]["layoutStatus"]["globalSyncFailure"].is_null());
  assert_eq!(
    status["data"]["layoutStatus"]["operationFailures"][0]["error"],
    error
  );
}
