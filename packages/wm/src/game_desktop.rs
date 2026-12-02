//! Isolates fullscreen games from GlazeWM's workspace synchronization.
use std::{
  collections::HashMap,
  time::{Duration, Instant},
};

use wm_common::GameDesktopConfig;
use wm_platform::{NativeWindow, NativeWindowWindowsExt, WindowId};

use crate::{
  traits::WindowGetters, user_config::UserConfig, wm_state::WmState,
};

#[derive(Default)]
pub struct GameDesktopState {
  pub home: Option<u128>,
  pub games: Option<u128>,
  pub suspended: bool,
  pub on_games: bool,
  pub error: Option<String>,
  pub windows: HashMap<WindowId, RoutedGame>,
  needs_reconcile: bool,
  empty_since: Option<Instant>,
  name: String,
  last_game: Option<WindowId>,
  activation: Option<GameActivation>,
  shell_suspended: Option<bool>,
}

struct GameActivation {
  window: NativeWindow,
  deadline: Instant,
  next_attempt: Instant,
  attempts: u32,
}

pub struct RoutedGame {
  pub window: NativeWindow,
  pub identity: Option<String>,
}

impl GameDesktopState {
  /// Observes shell state before WM events or native setters are allowed.
  pub fn refresh(
    &mut self,
    config: &GameDesktopConfig,
  ) -> anyhow::Result<bool> {
    let was_suspended = self.suspended;
    if !config.enabled {
      self.suspended = false;
      self.on_games = false;
      return Ok(was_suspended);
    }
    #[cfg(test)]
    {
      return Ok(false);
    }
    #[allow(unreachable_code)]
    {
      let current = wm_platform::current_native_desktop()?;
      if self.name != config.name {
        let desktops = wm_platform::native_desktops()?;
        self.games = desktops
          .iter()
          .find(|d| d.name == config.name)
          .map(|d| d.id);
        self.name = config.name.clone();
        if self.home.is_none() && self.games == Some(current) {
          self.home = desktops
            .iter()
            .find(|d| Some(d.id) != self.games)
            .map(|d| d.id);
        }
      }
      if let Some(home) = &config.work_desktop {
        self.home = Some(uuid::Uuid::parse_str(home)?.as_u128());
      } else if self.home.is_none() && self.games != Some(current) {
        self.home = Some(current);
      }
      self.observe_desktop(current);
      Ok(was_suspended != self.suspended)
    }
  }

  /// Tracks selection without changing the anchored work desktop.
  pub(crate) fn observe_desktop(&mut self, current: u128) {
    let was_suspended = self.suspended;
    let was_on_games = self.on_games;
    self.on_games = self.games == Some(current);
    self.suspended = self.home != Some(current);
    if !was_on_games && self.on_games {
      self.request_activation();
    }
    if was_suspended && !self.suspended {
      self.needs_reconcile = true;
    }
  }

  /// Creates the shared desktop lazily, recovering if it was closed
  /// manually.
  fn destination(
    &mut self,
    config: &GameDesktopConfig,
  ) -> anyhow::Result<u128> {
    anyhow::ensure!(config.enabled, "Game desktop is disabled.");
    anyhow::ensure!(
      !config.name.trim().is_empty(),
      "Game desktop name must not be empty."
    );
    self.refresh(config)?;
    let desktops = wm_platform::native_desktops()?;
    let id = match desktops
      .iter()
      .find(|d| Some(d.id) == self.games || d.name == config.name)
    {
      Some(desktop) => desktop.id,
      None => wm_platform::create_native_desktop(&config.name)?,
    };
    self.games = Some(id);
    Ok(id)
  }

  /// Logs a changed failure once instead of flooding each event/tick.
  pub fn report(&mut self, error: &anyhow::Error) {
    let message = format!("{error:#}");
    if self.error.as_ref() != Some(&message) {
      tracing::warn!(error = %message, "Game desktop operation failed");
      self.error = Some(message);
    }
  }

  /// Schedules bounded restoration only on entering the games desktop.
  fn request_activation(&mut self) {
    let game = self
      .last_game
      .and_then(|id| self.windows.get(&id))
      .or_else(|| self.windows.values().next());
    self.activation = game.map(|game| GameActivation {
      window: game.window.clone(),
      deadline: Instant::now() + Duration::from_secs(3),
      next_attempt: Instant::now(),
      attempts: 0,
    });
  }
}

/// Uses the bar's own CLI so its automatic fullscreen watcher cannot
/// reveal it.
fn sync_desktop_commands(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let suspended = state.game_desktop.on_games;
  if state.game_desktop.shell_suspended == Some(suspended) {
    return Ok(());
  }
  let settings = &config.value.general.game_desktop;
  let commands = if suspended {
    &settings.enter_commands
  } else {
    &settings.leave_commands
  };
  for command in commands {
    crate::commands::general::shell_exec(command, true, state)?;
  }
  state.game_desktop.shell_suspended = Some(suspended);
  Ok(())
}

/// Restores and activates the last game after Windows has completed the
/// switch.
fn activate_game(state: &mut WmState) -> anyhow::Result<()> {
  let Some(mut activation) = state.game_desktop.activation.take() else {
    return Ok(());
  };
  if !state.game_desktop.on_games || !activation.window.is_valid() {
    return Ok(());
  }
  let now = Instant::now();
  if now < activation.next_attempt {
    state.game_desktop.activation = Some(activation);
    return Ok(());
  }
  let minimized = activation.window.is_minimized()?;
  if !minimized
    && state.dispatcher.focused_window().ok().as_ref()
      == Some(&activation.window)
  {
    tracing::info!(
      hwnd = activation.window.id().0,
      "Game foreground restored after Windows desktop switch"
    );
    state.game_desktop.error = None;
    return Ok(());
  }
  if now > activation.deadline || activation.attempts >= 5 {
    anyhow::bail!(
      "Game activation did not confirm within its retry budget."
    );
  }
  activation.attempts += 1;
  activation.next_attempt = now
    + Duration::from_millis(100 * 2u64.pow(activation.attempts.min(3)));
  let window = activation.window.clone();
  state.game_desktop.activation = Some(activation);
  if minimized {
    // Restore the game's own native placement; never apply a GlazeWM tile.
    window.restore(None)?;
  } else {
    window.focus()?;
  }
  Ok(())
}

/// Requires evidence of a game; browser fullscreen and launchers are
/// excluded.
fn is_game(
  process: &str,
  class: &str,
  path: &str,
  roots: &[String],
) -> bool {
  let process = process.to_ascii_lowercase();
  if [
    "brave",
    "chrome",
    "msedge",
    "firefox",
    "zen",
    "thorium",
    "steam",
    "steamwebhelper",
    "epicgameslauncher",
    "galaxyclient",
    "battle",
    "battlenet",
    "unity",
    "unity hub",
    "code",
    "cursor",
    "wezterm-gui",
  ]
  .contains(&process.as_str())
  {
    return false;
  }
  let path = path.replace('/', "\\").to_ascii_lowercase();
  let installed_game = [
    "\\steamapps\\common\\",
    "\\gog games\\",
    "\\epic games\\",
    "\\xboxgames\\",
    "\\games\\",
  ]
  .iter()
  .any(|root| path.contains(root))
    || roots.iter().any(|root| {
      let root = root
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
      !root.is_empty() && path.starts_with(&(root + "\\"))
    });
  installed_game
    || [
      "UnityWndClass",
      "UnrealWindow",
      "SDL_app",
      "GLFW30",
      "OsWindow",
      "waApplication Window",
    ]
    .contains(&class)
}

fn matches_game_application(
  process: &str,
  config: &GameDesktopConfig,
) -> bool {
  fn name(value: &str) -> String {
    value
      .trim()
      .to_ascii_lowercase()
      .trim_end_matches(".exe")
      .to_owned()
  }
  let process = name(process);
  !process.is_empty()
    && config
      .game_processes
      .iter()
      .any(|entry| name(entry) == process)
}

/// Identifies real monitor-covering fullscreen, including borderless
/// games.
fn is_fullscreen(
  window: &NativeWindow,
  state: &WmState,
) -> anyhow::Result<bool> {
  if window.is_minimized()? {
    return Ok(false);
  }
  let monitor = state.dispatcher.nearest_display(window)?.bounds()?;
  Ok(wm_platform::covers_native_monitor(
    &window.frame()?,
    &monitor,
  ))
}

/// Detaches without ignore's show/cloak/geometry/effect setters on a game.
fn detach_game(
  window: &NativeWindow,
  state: &mut WmState,
) -> anyhow::Result<()> {
  if state
    .prev_effects_window
    .as_ref()
    .is_some_and(|w| *w.native() == *window)
  {
    state.prev_effects_window = None;
  }
  if let Some(managed) = state.window_from_native(window) {
    crate::commands::window::unmanage_window(managed, state)?;
  }
  if !state.ignored_windows.contains(window) {
    state.ignored_windows.push(window.clone());
  }
  Ok(())
}

/// Routes a fullscreen game before the normal manage/move/focus handlers.
pub fn route_window(
  window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  let settings = &config.value.general.game_desktop;
  if !settings.enabled {
    return Ok(false);
  }
  #[cfg(test)]
  {
    let _ = (window, state);
    return Ok(false);
  }
  #[allow(unreachable_code)]
  {
    if let Some(game) = state.game_desktop.windows.get(&window.id()) {
      if game.identity == window.process_identity() {
        return Ok(true);
      }
      state.game_desktop.windows.remove(&window.id());
      state.ignored_windows.retain(|w| w != window);
    }
    // Check geometry first: this avoids process queries on ordinary move
    // storms.
    let already_on_games = state.game_desktop.games.is_some()
      && wm_platform::window_native_desktop(window).ok()
        == state.game_desktop.games;
    // Display-mode switches and closing shell windows can briefly make a
    // monitor/frame unavailable. Retry observation later without blocking
    // restoration of a different, already-isolated game.
    if !already_on_games && !is_fullscreen(window, state).unwrap_or(false)
    {
      return Ok(false);
    }
    let process = window.process_name()?;
    let class = window.class_name()?;
    let path =
      wm_platform::window_executable_path(window).unwrap_or_default();
    if !matches_game_application(&process, settings)
      && !is_game(&process, &class, &path, &settings.game_directories)
    {
      return Ok(false);
    }
    let destination = state.game_desktop.destination(settings)?;
    let foreground =
      state.dispatcher.focused_window().ok().as_ref() == Some(window);
    // Stop overlays before a native desktop switch. No game surface is
    // captured.
    state.workspace_animation = None;
    state.drop_preview = None;
    wm_platform::move_to_native_desktop(window, destination)?;
    state.game_desktop.windows.insert(
      window.id(),
      RoutedGame {
        window: window.clone(),
        identity: window.process_identity(),
      },
    );
    if foreground || state.game_desktop.last_game.is_none() {
      state.game_desktop.last_game = Some(window.id());
    }
    detach_game(window, state)?;
    if foreground && !already_on_games {
      wm_platform::switch_native_desktop(destination)?;
    }
    state.game_desktop.refresh(settings)?;
    if foreground
      || (already_on_games
        && state.game_desktop.on_games
        && state.game_desktop.activation.is_none())
    {
      state.game_desktop.request_activation();
    }
    sync_desktop_commands(state, config)?;
    state.game_desktop.error = None;
    tracing::info!(hwnd = window.id().0, process, desktop = %uuid::Uuid::from_u128(destination),
      followed = foreground, "Isolated fullscreen game on Windows desktop");
    Ok(true)
  }
}

/// Explicit workspace assignments also establish ownership of the work
/// desktop. Moving through the shell never selects a desktop or applies
/// work geometry.
pub fn route_assigned_work_window(
  window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  if !config.value.general.game_desktop.enabled
    || state.game_desktop.windows.contains_key(&window.id())
    || state.ignored_windows.contains(window)
  {
    return Ok(false);
  }
  let owner = wm_platform::window_native_desktop(window).ok();
  if owner.is_none() || owner != state.game_desktop.games {
    return Ok(false);
  }
  // Keep shell helpers, game-owned popups and non-activatable surfaces
  // out.
  if window.has_window_style(wm_platform::WS_CHILD)
    || window.has_window_style_ex(
      wm_platform::WS_EX_NOACTIVATE | wm_platform::WS_EX_TOOLWINDOW,
    )
    || (window.has_owner_window()
      && !window.has_window_style(wm_platform::WS_CAPTION))
  {
    return Ok(false);
  }
  let properties =
    crate::models::NativeWindowProperties::try_from(window)?;
  // A failed path read cannot prove that this is a work application.
  let path = wm_platform::window_executable_path(window)?;
  let Some((home, workspace)) = assigned_work_destination(
    &properties,
    &path,
    owner,
    &state.game_desktop,
    config,
  ) else {
    return Ok(false);
  };
  complete_work_return(&mut state.game_desktop, || {
    wm_platform::move_to_native_desktop(window, home).map_err(Into::into)
  })?;
  tracing::info!(hwnd = window.id().0, process = properties.process_name,
    workspace, desktop = %uuid::Uuid::from_u128(home),
    "Returned assigned application from games to work desktop");
  Ok(true)
}

fn assigned_work_destination(
  properties: &crate::models::NativeWindowProperties,
  path: &str,
  owner: Option<u128>,
  desktop: &GameDesktopState,
  config: &UserConfig,
) -> Option<(u128, String)> {
  let settings = &config.value.general.game_desktop;
  let home = desktop.home?;
  let games = desktop.games?;
  if !settings.enabled
    || home == games
    || owner != Some(games)
    || config.ignores_on_manage(properties)
    || matches_game_application(&properties.process_name, settings)
    || is_game(
      &properties.process_name,
      &properties.class_name,
      path,
      &settings.game_directories,
    )
  {
    return None;
  }
  let workspace = config.initial_workspace_name_for_window(properties)?;
  config
    .value
    .workspaces
    .iter()
    .any(|entry| entry.name == workspace)
    .then_some((home, workspace))
}

fn complete_work_return(
  desktop: &mut GameDesktopState,
  move_window: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
  // Only confirmed moves may schedule adoption by the normal manage/rule
  // path.
  move_window()?;
  desktop.needs_reconcile = true;
  Ok(())
}

/// Suppresses shell-hidden notifications for work windows while gaming.
pub fn suppress_event(
  event: &wm_platform::PlatformEvent,
  state: &mut WmState,
  config: &UserConfig,
) -> bool {
  if !config.value.general.game_desktop.enabled {
    return false;
  }
  if let Err(error) = state
    .game_desktop
    .refresh(&config.value.general.game_desktop)
  {
    state.game_desktop.report(&error);
    // Preserve the last known isolation state on temporary Explorer
    // failure.
  }
  if let Err(error) = sync_desktop_commands(state, config) {
    state.game_desktop.report(&error);
  }
  if matches!(event, wm_platform::PlatformEvent::Keybinding(_)) {
    return false;
  }
  if let wm_platform::PlatformEvent::Window(event) = event {
    if let Some(window) = event.window() {
      if matches!(event, wm_platform::WindowEvent::Focused { .. })
        && state.game_desktop.windows.contains_key(&window.id())
      {
        state.game_desktop.last_game = Some(window.id());
      }
      if matches!(
        event,
        wm_platform::WindowEvent::Shown { .. }
          | wm_platform::WindowEvent::Focused { .. }
          | wm_platform::WindowEvent::MovedOrResized { .. }
      ) {
        match route_window(window, state, config) {
          Ok(true) => return true,
          Err(error) => state.game_desktop.report(&error),
          _ => {}
        }
        if matches!(
          event,
          wm_platform::WindowEvent::Shown { .. }
            | wm_platform::WindowEvent::Focused { .. }
        ) {
          match route_assigned_work_window(window, state, config) {
            Ok(true) => return true,
            Err(error) => state.game_desktop.report(&error),
            _ => {}
          }
        }
      }
      if state.game_desktop.windows.contains_key(&window.id()) {
        return true;
      }
      if state.game_desktop.home.is_some_and(|home| {
        wm_platform::window_native_desktop(window)
          .is_ok_and(|owner| owner != home)
      }) {
        if let Some(managed) = state.window_from_native(window) {
          if let Err(error) =
            crate::commands::window::unmanage_window(managed, state)
          {
            state.game_desktop.report(&error);
          }
        }
        return true;
      }
    }
  }
  state.game_desktop.suspended
}

/// Runs infrequently; catches ignored games and reconciles a return to
/// work.
pub fn poll(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  if !config.value.general.game_desktop.enabled {
    state.game_desktop.suspended = false;
    sync_desktop_commands(state, config)?;
    return Ok(());
  }
  state
    .game_desktop
    .refresh(&config.value.general.game_desktop)?;
  crate::commands::general::run_deferred_reload_commands(state, config)?;
  if state.game_desktop.on_games || state.game_desktop.needs_reconcile {
    state.workspace_animation = None;
    state.drop_preview = None;
    // Also adopts minimized games when WM restarts on a different desktop.
    for window in state.dispatcher.visible_windows()? {
      match route_window(&window, state, config) {
        Ok(true) => continue,
        Err(error) => state.game_desktop.report(&error),
        _ => {}
      }
      if let Err(error) =
        route_assigned_work_window(&window, state, config)
      {
        state.game_desktop.report(&error);
      }
    }
  }
  sync_desktop_commands(state, config)?;
  activate_game(state)?;
  let had_games = !state.game_desktop.windows.is_empty();
  let closed: Vec<_> = state
    .game_desktop
    .windows
    .iter()
    .filter(|(_, g)| {
      !g.window.is_valid() || g.identity != g.window.process_identity()
    })
    .map(|(id, _)| *id)
    .collect();
  for id in closed {
    state.game_desktop.windows.remove(&id);
    state.ignored_windows.retain(|w| w.id() != id);
  }
  if had_games && state.game_desktop.windows.is_empty() {
    state.game_desktop.empty_since = Some(Instant::now());
  }
  if !state.game_desktop.windows.is_empty() {
    state.game_desktop.empty_since = None;
  }
  if state.game_desktop.on_games
    && state
      .game_desktop
      .empty_since
      .is_some_and(|time| time.elapsed() >= Duration::from_secs(1))
  {
    if let Some(home) = state.game_desktop.home {
      wm_platform::switch_native_desktop(home)?;
      state.game_desktop.empty_since = None;
      state
        .game_desktop
        .refresh(&config.value.general.game_desktop)?;
    }
  }
  if let Ok(foreground) = state.dispatcher.focused_window() {
    route_window(&foreground, state, config)?;
  }
  if state.game_desktop.needs_reconcile
    && !state.game_desktop.suspended
    && !state.is_paused
  {
    state.game_desktop.needs_reconcile = false;
    // Do not replay native cloak events from the desktop switch.
    for window in state.dispatcher.visible_windows()? {
      if state.window_from_native(&window).is_none()
        && !state.ignored_windows.contains(&window)
      {
        crate::commands::window::manage_window(
          window, None, state, config,
        )?;
      }
    }
    state
      .pending_sync
      .queue_container_to_redraw(state.root_container.clone());
    state.pending_sync.queue_focus_change();
    crate::commands::general::platform_sync(state, config)?;
  }
  Ok(())
}

/// Restores desktop UI if the window manager exits while the games bar is
/// hidden.
pub fn cleanup(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if let Some(home) = state.game_desktop.home {
    // Cleanup may show windows; do that on their owning desktop only.
    if wm_platform::current_native_desktop()? != home {
      wm_platform::switch_native_desktop(home)?;
    }
  }
  if state.game_desktop.shell_suspended == Some(true) {
    for command in &config.value.general.game_desktop.leave_commands {
      crate::commands::general::shell_exec(command, true, state)?;
    }
    state.game_desktop.shell_suspended = Some(false);
  }
  Ok(())
}

/// Only a standalone named-workspace focus may leave Games. In particular,
/// move-and-focus bindings must never act on a work window while gaming.
pub fn workspace_return_target(
  commands: &[wm_common::InvokeCommand],
) -> Option<&str> {
  match commands {
    [wm_common::InvokeCommand::Focus(args)] => args.workspace.as_deref(),
    _ => None,
  }
}

/// Returns to Work without toggling the games desktop or activating a
/// game. The caller selects the workspace before the next native layout
/// sync.
pub fn return_to_work(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  anyhow::ensure!(
    state.game_desktop.on_games,
    "Not on the games desktop."
  );
  let home = state.game_desktop.home.ok_or_else(|| {
    anyhow::anyhow!("No working Windows desktop is configured.")
  })?;
  state.workspace_animation = None;
  state.drop_preview = None;
  #[cfg(not(test))]
  {
    wm_platform::switch_native_desktop(home)?;
    state
      .game_desktop
      .refresh(&config.value.general.game_desktop)?;
    anyhow::ensure!(
      !state.game_desktop.suspended,
      "Windows has not confirmed the return to Work."
    );
    sync_desktop_commands(state, config)?;
  }
  #[cfg(test)]
  {
    let _ = config;
    state.game_desktop.observe_desktop(home);
  }
  state.game_desktop.activation = None;
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone());
  state.pending_sync.queue_focus_change();
  Ok(())
}

/// One global command works in either direction without changing Glaze
/// workspaces.
pub fn toggle(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let destination = state
    .game_desktop
    .destination(&config.value.general.game_desktop)?;
  let target = if state.game_desktop.on_games {
    let desktops = wm_platform::native_desktops()?;
    state
      .game_desktop
      .home
      .filter(|id| desktops.iter().any(|d| d.id == *id))
      .or_else(|| {
        desktops.iter().find(|d| d.id != destination).map(|d| d.id)
      })
      .ok_or_else(|| {
        anyhow::anyhow!("No working Windows desktop exists.")
      })?
  } else {
    destination
  };
  state.workspace_animation = None;
  state.drop_preview = None;
  wm_platform::switch_native_desktop(target)?;
  state
    .game_desktop
    .refresh(&config.value.general.game_desktop)?;
  sync_desktop_commands(state, config)?;
  if target == destination {
    state.game_desktop.request_activation();
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::traits::CommonGetters;

  fn assigned_application_fixture() -> (
    GameDesktopState,
    UserConfig,
    crate::models::NativeWindowProperties,
  ) {
    let (_, config, _, _, window, _) =
      crate::layout_integration_tests::fixture();
    let mut value = config.value.clone();
    value.general.game_desktop.enabled = true;
    value.window_rules = serde_yaml::from_str(
      "- commands: ['move --workspace 2']\n  match:\n    - window_process: {equals: ChatGPT}\n",
    ).unwrap();
    let mut desktop = GameDesktopState::default();
    desktop.home = Some(1);
    desktop.games = Some(2);
    desktop.observe_desktop(2);
    let mut properties = window.native_properties();
    properties.process_name = "ChatGPT".into();
    properties.class_name = "Chrome_WidgetWin_1".into();
    (desktop, UserConfig::for_tests(value), properties)
  }

  #[test]
  fn assigned_app_launched_on_games_returns_home_without_switching_or_activation(
  ) {
    let (mut desktop, config, properties) = assigned_application_fixture();
    desktop.needs_reconcile = false;
    assert_eq!(
      assigned_work_destination(
        &properties,
        "C:\\Apps\\ChatGPT.exe",
        Some(2),
        &desktop,
        &config
      ),
      Some((1, "2".into()))
    );
    let mut moves = 0;
    complete_work_return(&mut desktop, || {
      moves += 1;
      Ok(())
    })
    .unwrap();
    assert_eq!(moves, 1);
    assert!(desktop.needs_reconcile);
    assert!(desktop.on_games && desktop.suspended);
    assert!(desktop.activation.is_none());
    // The same orphan can be recovered after returning to Work/restarting.
    desktop.observe_desktop(1);
    assert_eq!(
      assigned_work_destination(
        &properties,
        "C:\\Apps\\ChatGPT.exe",
        Some(2),
        &desktop,
        &config
      ),
      Some((1, "2".into()))
    );
  }

  #[test]
  fn work_return_does_not_adopt_other_desktops_games_ignored_or_unassigned_apps(
  ) {
    let (desktop, config, mut properties) = assigned_application_fixture();
    for owner in [None, Some(1), Some(3)] {
      assert!(assigned_work_destination(
        &properties,
        "C:\\Apps\\ChatGPT.exe",
        owner,
        &desktop,
        &config
      )
      .is_none());
    }
    assert!(assigned_work_destination(
      &properties,
      "C:\\Games\\Game.exe",
      Some(2),
      &desktop,
      &config
    )
    .is_none());
    properties.process_name = "Unassigned".into();
    assert!(assigned_work_destination(
      &properties,
      "C:\\Apps\\App.exe",
      Some(2),
      &desktop,
      &config
    )
    .is_none());
    properties.process_name = "ChatGPT".into();
    let mut value = config.value.clone();
    value.general.game_desktop.game_processes = vec!["ChatGPT".into()];
    assert!(assigned_work_destination(
      &properties,
      "C:\\Apps\\ChatGPT.exe",
      Some(2),
      &desktop,
      &UserConfig::for_tests(value)
    )
    .is_none());
    let mut value = config.value.clone();
    value.window_rules.extend(serde_yaml::from_str::<Vec<wm_common::WindowRuleConfig>>(
      "- commands: ['ignore']\n  match:\n    - window_process: {equals: ChatGPT}\n",
    ).unwrap());
    assert!(assigned_work_destination(
      &properties,
      "C:\\Apps\\ChatGPT.exe",
      Some(2),
      &desktop,
      &UserConfig::for_tests(value)
    )
    .is_none());
    let mut value = config.value.clone();
    value.workspaces.clear();
    assert!(assigned_work_destination(
      &properties,
      "C:\\Apps\\ChatGPT.exe",
      Some(2),
      &desktop,
      &UserConfig::for_tests(value)
    )
    .is_none());
  }

  #[test]
  fn failed_native_move_does_not_schedule_adoption_or_change_desktop_state(
  ) {
    let (mut desktop, _, _) = assigned_application_fixture();
    desktop.needs_reconcile = false;
    assert!(complete_work_return(&mut desktop, || anyhow::bail!(
      "Shell rejected the move"
    ))
    .is_err());
    assert!(!desktop.needs_reconcile);
    assert!(desktop.on_games && desktop.suspended);
    assert_eq!(desktop.home, Some(1));
    assert_eq!(desktop.games, Some(2));
  }

  #[test]
  fn games_workspace_shortcut_returns_to_work_and_selects_requested_workspace(
  ) {
    let (mut state, mut config, _, _, _, _) =
      crate::layout_integration_tests::fixture();
    config.value.general.game_desktop.enabled = true;
    config.value.keybindings = serde_yaml::from_str(
      "- commands: ['focus --workspace 2']\n  bindings: ['lalt+2']\n",
    )
    .unwrap();
    state.game_desktop.home = Some(1);
    state.game_desktop.games = Some(2);
    state.game_desktop.observe_desktop(2);
    let mut wm = crate::layout_integration_tests::manager(state);
    let binding = config.value.keybindings[0].bindings[0].clone();
    wm.process_event(
      wm_platform::PlatformEvent::Keybinding(
        wm_platform::KeybindingEvent(binding),
      ),
      &mut config,
    )
    .unwrap();
    assert!(!wm.state.game_desktop.suspended);
    assert!(!wm.state.game_desktop.on_games);
    assert_eq!(
      wm.state
        .focused_container()
        .unwrap()
        .workspace()
        .unwrap()
        .config()
        .name,
      "2"
    );
    assert_eq!(wm.state.game_desktop.home, Some(1));
  }

  #[test]
  fn returning_to_same_workspace_does_not_toggle_to_recent_workspace() {
    let (mut state, mut config, one, _, _, _) =
      crate::layout_integration_tests::fixture();
    config.value.general.game_desktop.enabled = true;
    config.value.general.toggle_workspace_on_refocus = true;
    crate::commands::container::set_focused_descendant(&one.into(), None);
    state.recent_workspace_name = Some("2".into());
    state.game_desktop.home = Some(1);
    state.game_desktop.games = Some(2);
    state.game_desktop.observe_desktop(2);
    let mut wm = crate::layout_integration_tests::manager(state);
    let command = serde_yaml::from_str("'focus --workspace 1'").unwrap();
    wm.process_commands(&vec![command], None, &mut config)
      .unwrap();
    assert_eq!(
      wm.state
        .focused_container()
        .unwrap()
        .workspace()
        .unwrap()
        .config()
        .name,
      "1"
    );
    assert!(!wm.state.game_desktop.suspended);
  }

  #[test]
  fn unsafe_or_invalid_games_commands_do_not_switch_desktops_or_change_layout(
  ) {
    let (mut state, mut config, _, _, _, _) =
      crate::layout_integration_tests::fixture();
    config.value.general.game_desktop.enabled = true;
    state.game_desktop.home = Some(1);
    state.game_desktop.games = Some(2);
    state.game_desktop.observe_desktop(2);
    let mut wm = crate::layout_integration_tests::manager(state);
    let before = crate::layout_memory::LayoutSnapshot::capture(&wm.state);
    for yaml in [
      "['move --workspace 2', 'focus --workspace 2']",
      "['focus --direction left']",
      "['focus --workspace missing']",
    ] {
      let commands = serde_yaml::from_str(yaml).unwrap();
      assert!(wm.process_commands(&commands, None, &mut config).is_err());
      assert!(wm.state.game_desktop.on_games);
      assert!(wm.state.game_desktop.suspended);
      assert_eq!(
        crate::layout_memory::LayoutSnapshot::capture(&wm.state),
        before
      );
    }
    wm.state.game_desktop.observe_desktop(3);
    let commands =
      serde_yaml::from_str("['focus --workspace 2']").unwrap();
    assert!(wm.process_commands(&commands, None, &mut config).is_err());
    assert!(wm.state.game_desktop.suspended);
  }

  #[test]
  fn native_switches_never_reassign_the_work_desktop() {
    let mut state = GameDesktopState::default();
    state.home = Some(1);
    state.games = Some(2);
    for current in [1, 2, 3, 2, 1] {
      state.observe_desktop(current);
      assert_eq!(state.home, Some(1));
      assert_eq!(state.suspended, current != 1);
      assert_eq!(state.on_games, current == 2);
    }
    assert!(state.needs_reconcile);
  }

  #[test]
  fn entering_games_schedules_only_the_last_active_game() {
    let mut state = GameDesktopState::default();
    for id in [11, 12] {
      state.windows.insert(
        WindowId(id),
        RoutedGame {
          window: NativeWindow::mock_with_id(id),
          identity: Some(format!("process-{id}")),
        },
      );
    }
    state.last_game = Some(WindowId(12));
    state.request_activation();
    let activation = state.activation.as_ref().unwrap();
    assert_eq!(activation.window.id(), WindowId(12));
    assert_eq!(activation.attempts, 0);
    assert!(activation.deadline > Instant::now());
    state.windows.clear();
    state.request_activation();
    assert!(state.activation.is_none());
  }

  #[test]
  fn leaving_games_cancels_foreground_retries_without_touching_windows() {
    let (mut state, _, _, _, _, _) =
      crate::layout_integration_tests::fixture();
    state.game_desktop.activation = Some(GameActivation {
      window: NativeWindow::mock_with_id(11),
      deadline: Instant::now() + Duration::from_secs(1),
      next_attempt: Instant::now(),
      attempts: 0,
    });
    state.game_desktop.suspended = false;
    activate_game(&mut state).unwrap();
    assert!(state.game_desktop.activation.is_none());
  }

  #[test]
  fn fullscreen_browsers_and_launchers_are_not_games() {
    for process in [
      "brave",
      "zen",
      "firefox",
      "steamwebhelper",
      "EpicGamesLauncher",
      "Unity",
    ] {
      assert!(!is_game(
        process,
        "UnityWndClass",
        "C:\\Games\\App.exe",
        &[]
      ));
    }
  }

  #[test]
  fn manual_game_assignment_matches_only_the_selected_application() {
    let config: GameDesktopConfig = serde_yaml::from_str(
      "game_processes:\n  - 'Unusual Game.EXE'\n  - 'brave'\n",
    )
    .unwrap();
    assert!(matches_game_application("unusual game", &config));
    assert!(matches_game_application("BRAVE.exe", &config));
    assert!(!matches_game_application("Unusual Game Launcher", &config));
    assert!(!matches_game_application("", &config));
    assert!(!matches_game_application(
      "brave",
      &GameDesktopConfig::default()
    ));
  }

  #[test]
  fn game_detection_uses_installation_paths_or_engine_windows() {
    assert!(is_game("SKALD", "UnityWndClass", "", &[]));
    assert!(is_game(
      "Game",
      "custom",
      "D:\\Steam\\steamapps\\common\\Game\\game.exe",
      &[]
    ));
    assert!(is_game(
      "Wow",
      "custom",
      "D:\\Blizzard\\WoW\\Wow.exe",
      &["D:\\Blizzard".into()]
    ));
    assert!(!is_game(
      "Other",
      "custom",
      "D:\\BlizzardTools\\app.exe",
      &["D:\\Blizzard".into()]
    ));
    assert!(!is_game("Other", "custom", "C:\\Apps\\app.exe", &[]));
  }

  #[test]
  fn maximized_work_area_is_not_fullscreen() {
    let monitor = wm_platform::Rect::from_xy(-1920, 0, 1920, 1080);
    assert!(wm_platform::covers_native_monitor(&monitor, &monitor));
    assert!(!wm_platform::covers_native_monitor(
      &wm_platform::Rect::from_xy(-1920, 0, 1920, 1040),
      &monitor
    ));
    assert!(!wm_platform::covers_native_monitor(
      &wm_platform::Rect::from_xy(0, 0, 1920, 1080),
      &monitor
    ));
  }

  #[test]
  fn reconciliation_never_admits_windows_on_games() {
    let (state, mut config, _, _, _, _) =
      crate::layout_integration_tests::fixture();
    let mut wm = crate::layout_integration_tests::manager(state);
    wm.state.game_desktop.suspended = true;
    wm.reconcile_unmanaged_windows(
      vec![NativeWindow::mock_with_id(919_766)],
      &mut config,
      |_, _, _| panic!("Admission on the games desktop"),
    )
    .unwrap();
    assert_eq!(wm.state.windows().len(), 2);
  }

  #[test]
  fn suspended_desktop_prevents_native_sync_and_glaze_commands() {
    let (mut state, mut config, _, _, _, _) =
      crate::layout_integration_tests::fixture();
    config.value.general.game_desktop.enabled = true;
    state.game_desktop.suspended = true;
    let initial_calls = state.test_platform_sync.attempts;
    crate::commands::general::platform_sync(&mut state, &config).unwrap();
    assert_eq!(state.test_platform_sync.attempts, initial_calls);
    let mut wm = crate::layout_integration_tests::manager(state);
    let before = crate::layout_memory::LayoutSnapshot::capture(&wm.state);
    assert!(wm
      .process_commands(
        &vec![wm_common::InvokeCommand::WmRedraw],
        None,
        &mut config
      )
      .is_err());
    assert_eq!(
      crate::layout_memory::LayoutSnapshot::capture(&wm.state),
      before
    );
  }

  #[test]
  fn shell_hide_notifications_do_not_change_work_layout_on_games_desktop()
  {
    let (state, mut config, _, _, a, _) =
      crate::layout_integration_tests::fixture();
    config.value.general.game_desktop.enabled = true;
    let mut wm = crate::layout_integration_tests::manager(state);
    wm.state.game_desktop.suspended = true;
    let before = crate::layout_memory::LayoutSnapshot::capture(&wm.state);
    wm.process_event(
      wm_platform::PlatformEvent::Window(
        wm_platform::WindowEvent::Hidden {
          window: a.native().clone(),
          is_cloak_event: true,
          notification: wm_platform::WindowEventNotification(None),
        },
      ),
      &mut config,
    )
    .unwrap();
    assert_eq!(
      crate::layout_memory::LayoutSnapshot::capture(&wm.state),
      before
    );
    assert_eq!(wm.state.test_platform_sync.attempts, 0);
  }
}
