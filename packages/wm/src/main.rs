// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(
  all(not(debug_assertions), target_os = "windows"),
  windows_subsystem = "windows"
)]
#![warn(clippy::all, clippy::pedantic)]
#![feature(iterator_try_collect)]

#[cfg(target_os = "macos")]
use std::io::IsTerminal;
use std::{env, path::PathBuf, process, time::Duration};

use anyhow::{Context, Error};
use tokio::{process::Command, signal};
use wm_common::{AppCommand, InvokeCommand, Verbosity, WmEvent};
#[cfg(target_os = "macos")]
use wm_platform::DispatcherExtMacOs;
use wm_platform::{
  Dispatcher, DisplayListener, EventLoop, KeybindingListener,
  MouseEventKind, MouseListener, PlatformEvent, SingleInstance,
  WindowListener,
};

use crate::{
  ipc_server::IpcServer, sys_tray::SystemTray, traits::CommonGetters,
  user_config::UserConfig, wm::WindowManager,
};

mod commands;
mod diagnostics;
#[cfg(test)]
mod event_performance_tests;
mod event_preparation;
mod events;
mod ipc_server;
mod ignored_windows;
mod layout;
mod layout_memory;
#[cfg(target_os = "windows")]
mod game_desktop;
mod models;
mod pending_sync;
mod shared;
mod sync_tasks;
mod sys_tray;
mod traits;
mod user_config;
mod wm;
mod wm_state;
mod worker_lifecycle;

#[cfg(all(test, target_os = "windows"))]
mod layout_integration_tests;
#[cfg(test)]
mod test_utils;

/// Main entry point for the application.
///
/// Conditionally starts the WM or runs a CLI command based on the given
/// subcommand.
fn main() -> anyhow::Result<()> {
  let args = std::env::args().collect::<Vec<_>>();
  let app_command = AppCommand::parse_with_default(&args);

  if let AppCommand::Start {
    config_path,
    verbosity,
  } = app_command
  {
    // Acquire exclusivity before opening the shared log files.
    let _single_instance = SingleInstance::new()?;
    let _logging = diagnostics::setup_logging(&verbosity)?;
    let rt = tokio::runtime::Runtime::new()?;
    let (event_loop, dispatcher) = EventLoop::new()?;

    let (completion_tx, completion_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
      .name("glazewm-worker".into())
      .spawn(move || {
        let completion = worker_lifecycle::run(
          || {
            // Keep runtime shutdown inside the fatal boundary. Background
            // blocking work must not hold process shutdown indefinitely.
            let result = std::panic::catch_unwind(
              std::panic::AssertUnwindSafe(|| {
                rt.block_on(start_wm(config_path, verbosity, &dispatcher))
              }),
            );
            rt.shutdown_timeout(Duration::from_secs(1));
            match result {
              Ok(result) => result,
              Err(payload) => std::panic::resume_unwind(payload),
            }
          },
          || dispatcher.stop_event_loop().map_err(Into::into),
        );
        if completion.stop_failed {
          process::exit(1);
        }
        let _ = completion_tx.send(completion.result);
      })?;

    // Run event loop (blocks until shutdown). This must be on the main
    // thread for macOS compatibility.
    let loop_result = event_loop.run();
    // If the native loop exits first, dispatcher calls in the worker may
    // no longer complete. Never join that worker without a deadline.
    match completion_rx.recv_timeout(Duration::from_secs(5)) {
      Ok(result) => {
        loop_result?;
        result
      }
      Err(error) => {
        tracing::error!("Event loop ended without WM completion: {error}; loop result: {loop_result:?}");
        process::exit(1);
      }
    }
  } else {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(wm_cli::start(args))
  }
}

#[allow(clippy::too_many_lines)]
async fn start_wm(
  config_path: Option<PathBuf>,
  verbosity: Verbosity,
  dispatcher: &Dispatcher,
) -> anyhow::Result<()> {
  let _ = verbosity;

  #[cfg(target_os = "macos")]
  {
    if !dispatcher.has_ax_permission(true) {
      anyhow::bail!(
        "Accessibility permissions are not granted. In System Preferences, \
         go to Privacy & Security > Accessibility and enable GlazeWM."
      );
    }
  }

  // Parse and validate user config.
  let mut config = UserConfig::new(config_path)?;
  tracing::info!(config = %config.path.display(), "Loaded configuration");

  // Add application icon to system tray.
  let mut tray = SystemTray::new(&config.path, dispatcher.clone())?;

  // Subscribe before population so initial cloak/show acknowledgements
  // cannot be lost during native synchronization.
  let mut window_listener = WindowListener::new(dispatcher)?;
  let mut display_listener = DisplayListener::new(dispatcher)?;
  let mut wm = WindowManager::new(&mut config, dispatcher.clone())?;

  let mut ipc_server = IpcServer::start().await?;

  // On Windows, start watcher process for restoring hidden windows on
  // crash. macOS' hidden windows are always accessible.
  #[cfg(target_os = "windows")]
  if let Err(err) = start_watcher_process() {
    tracing::warn!(
      "Failed to start watcher process: {err}{}",
      cfg!(debug_assertions)
        .then_some(".\n Run `cargo build -p wm-watcher` to build it.")
        .unwrap_or_default()
    );
  }

  // On macOS, update the current process' PATH variable so that
  // `shell-exec` can resolve programs defined in the shell's PATH. Skip if
  // running via a terminal.
  #[cfg(target_os = "macos")]
  if !std::io::stdin().is_terminal() {
    update_path_env();
  }

  // Start listening for platform events after populating initial state.
  let mut mouse_listener = MouseListener::new(
    if config.value.general.focus_follows_cursor {
      &[MouseEventKind::Move, MouseEventKind::LeftButtonUp]
    } else {
      &[MouseEventKind::LeftButtonUp]
    },
    dispatcher,
  )?;
  let mut keybinding_listener = KeybindingListener::new(
    &config
      .active_keybinding_configs(&[], false)
      .flat_map(|kb| kb.bindings)
      .collect::<Vec<_>>(),
    dispatcher,
  )?;

  // Run user's startup commands.
  if let Err(err) = wm.process_commands(
    &config.value.general.startup_commands.clone(),
    None,
    &mut config,
  ) {
    tracing::error!("{:?}", err);
    dispatcher.show_error_dialog("Non-fatal error", &err.to_string());
  }

  // Create an interval for periodically cleaning up invalid windows.
  let mut cleanup_interval = tokio::time::interval(Duration::from_secs(5));
  cleanup_interval
    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
  let mut layout_tick = tokio::time::interval(Duration::from_millis(4));
  #[cfg(target_os = "windows")]
  let mut game_desktop_tick = tokio::time::interval(Duration::from_millis(250));
  #[cfg(target_os = "windows")]
  let mut last_preview = std::time::Instant::now();
  layout_tick
    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

  loop {
    let res = tokio::select! {
      _ = layout_tick.tick() => {
        wm.unmanaged_event_summary.flush(std::time::Instant::now());
        #[cfg(target_os = "windows")]
        crate::commands::general::advance_workspace_animation(&mut wm.state);
        #[cfg(target_os = "windows")]
        if !wm.state.is_paused && !wm.state.game_desktop.suspended && last_preview.elapsed() >= Duration::from_millis(32) {
          crate::events::update_drop_preview(&mut wm.state, &config);
          last_preview = std::time::Instant::now();
        }
        if !wm.state.is_paused {
          let due = wm.state.layout_memory.sync_tasks.due(std::time::Instant::now());
          for (id, operation) in &due {
            if let Some(container) = wm.state.container_by_id(*id) {
              match operation {
                crate::sync_tasks::Operation::Focus => { wm.state.pending_sync.queue_focus_retry(); },
                crate::sync_tasks::Operation::Cursor => { wm.state.pending_sync.queue_cursor_jump(); },
                crate::sync_tasks::Operation::Minimize => {},
                crate::sync_tasks::Operation::ZOrder => {
                  if let Some(workspace) = container.workspace() {
                    wm.state.pending_sync.queue_workspace_to_reorder(workspace);
                  }
                },
                _ => { wm.state.pending_sync.queue_container_to_redraw(container); },
              }
            } else {
              wm.state.layout_memory.sync_tasks.failures.remove(&(*id, *operation));
            }
          }
          let retry = wm.state.layout_memory.sync_failures.iter()
            .filter(|(_, failure)| failure.attempts < 5 && failure.next_attempt <= std::time::Instant::now())
            .map(|(id, _)| *id).collect::<Vec<_>>();
          for id in &retry {
            if let Some(window) = wm.state.container_by_id(*id) { wm.state.pending_sync.queue_container_to_redraw(window); }
            else { wm.state.layout_memory.sync_failures.remove(id); }
          }
          let global_retry = wm.state.layout_memory.global_sync_failure.as_ref().is_some_and(|f| f.attempts < 5 && f.next_attempt <= std::time::Instant::now());
          if !retry.is_empty() || !due.is_empty() || global_retry {
            if let Err(error) = crate::commands::general::platform_sync(&mut wm.state, &config) {
              wm.state.layout_memory.error = Some(error.to_string());
            }
          }
        }
        if !wm.state.is_paused && wm.state.layout_memory.dirty_since
          .is_some_and(|time| time.elapsed() >= Duration::from_millis(750)) {
          if let Err(error) = WindowManager::save_layout(&mut wm.state, &config) {
            wm.state.layout_memory.error = Some(error.to_string());
            wm.state.layout_memory.dirty_since = None;
          }
        }
        Ok(())
      },
      _ = async {
        #[cfg(target_os = "windows")]
        game_desktop_tick.tick().await;
        #[cfg(not(target_os = "windows"))]
        std::future::pending::<()>().await;
      } => {
        #[cfg(target_os = "windows")]
        if let Err(error) = crate::game_desktop::poll(&mut wm.state, &mut config) {
          wm.state.game_desktop.report(&error);
        }
        Ok(())
      },
      _ = signal::ctrl_c() => {
        tracing::info!("Received SIGINT signal.");
        break;
      },
      Some(()) = wm.exit_rx.recv() => {
        tracing::info!("Exiting through WM command.");
        break;
      },
      Some(()) = tray.exit_rx.recv() => {
        tracing::info!("Exiting through system tray.");
        break;
      },
      Some(event) = mouse_listener.next_event() => {
        tracing::trace!("Received mouse event: {:?}", event);
        wm.process_event(PlatformEvent::Mouse(event), &mut config)
      },
      Some(event) = window_listener.next_event() => {
        if !matches!(event, wm_platform::WindowEvent::MovedOrResized { .. }) {
          tracing::debug!("Received window event: {:?}", event);
        }
        wm.unmanaged_event_summary.flush(std::time::Instant::now());
        wm.process_event(PlatformEvent::Window(event), &mut config)
      },
      Some(()) = display_listener.next_event() => {
        tracing::debug!("Received display settings changed event.");
        wm.process_event(PlatformEvent::DisplaySettingsChanged, &mut config)
      },
      Some(event) = keybinding_listener.next_event() => {
        tracing::debug!("Received keyboard event: {:?}", event);
        wm.process_event(PlatformEvent::Keybinding(event), &mut config)
      }
      _ = cleanup_interval.tick() => {
        if wm.state.is_paused {
          Ok(())
        } else {
          wm.cleanup_invalid_windows(&mut config)
        }
      },
      Some((
        message,
        response_tx,
        disconnection_tx
      )) = ipc_server.message_rx.recv() => {
        tracing::info!("Received IPC message: {:?}", message);

        if let Err(err) = ipc_server.process_message(
          message,
          &response_tx,
          &disconnection_tx,
          &mut wm,
          &mut config,
        ) {
          tracing::error!("{:?}", err);
        }

        Ok(())
      },
      Some(wm_event) = wm.event_rx.recv() => {
        tracing::debug!("Received WM event: {:?}", wm_event);

        // Disable mouse listener when the WM is paused.
        if let WmEvent::PauseChanged { is_paused } = wm_event {
          let _ = mouse_listener.enable(!is_paused);
        }

        // Update keybinding and mouse listeners on config changes.
        if matches!(
          wm_event,
          WmEvent::UserConfigChanged { .. }
            | WmEvent::BindingModesChanged { .. }
            | WmEvent::PauseChanged { .. }
        ) {
          keybinding_listener.update(
            &config
              .active_keybinding_configs(&wm.state.binding_modes, wm.state.is_paused)
              .flat_map(|kb| kb.bindings)
              .collect::<Vec<_>>(),
          );

          mouse_listener.set_enabled_events(
            if config.value.general.focus_follows_cursor {
              &[MouseEventKind::Move, MouseEventKind::LeftButtonUp]
            } else {
              &[MouseEventKind::LeftButtonUp]
            },
          )?;
        }

        if let Err(err) = ipc_server.process_event(wm_event) {
          tracing::error!("{:?}", err);
        }

        Ok(())
      },
      Some(()) = tray.config_reload_rx.recv() => {
        wm.process_commands(
          &vec![InvokeCommand::WmReloadConfig],
          None,
          &mut config,
        ).map(|_| ())
      },
    };

    if let Err(err) = res {
      tracing::error!("{:?}", err);
      // A modal dialog for an asynchronous window error steals focus and
      // blocks the event loop, producing another burst of stale events.
      // Keep the failure visible through layout-status and the error log.
      wm.state.layout_memory.error = Some(format!("{err:#}"));
    }
  }

  tracing::info!("Window manager shutting down.");
  wm.cleanup(&mut config, &mut ipc_server);

  Ok(())
}

/// Launches watcher binary (Windows-only). This is a separate process that
/// is responsible for restoring hidden windows in case the main WM process
/// crashes.
///
/// This assumes the watcher binary exists in the same directory as the
/// WM binary.
#[allow(unused)]
fn start_watcher_process() -> anyhow::Result<tokio::process::Child, Error>
{
  let watcher_path = env::current_exe()?
    .parent()
    .context("Failed to resolve path to the watcher process.")?
    .join("glazewm-watcher");

  Command::new(&watcher_path)
    .spawn()
    .context("Failed to start watcher process.")
}

/// Updates the current process' PATH by querying the login shell.
///
/// Apps launched outside a terminal (Spotlight, Finder, login items)
/// inherit a PATH that only contains `/usr/bin:/bin:/usr/sbin:/sbin`. This
/// causes `shell-exec` to fail for binaries that aren't in the system
/// PATH.
#[cfg(target_os = "macos")]
fn update_path_env() {
  let shell =
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());

  // Use `-l` and `-i` (login + interactive) so that both profile and rc
  // files are sourced.
  let path_var = match std::process::Command::new(&shell)
    .args(["-lic", "printf '%s' \"$PATH\""])
    .output()
  {
    Ok(output) if output.status.success() => {
      String::from_utf8(output.stdout)
        .ok()
        .filter(|path| !path.is_empty())
    }
    _ => None,
  };

  if let Some(path) = path_var {
    std::env::set_var("PATH", path);
  } else {
    tracing::warn!(
      "Failed to query login shell for PATH. Keeping existing PATH."
    );
  }
}
