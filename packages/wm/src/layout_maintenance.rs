use std::time::{Duration, Instant};

use crate::{
  user_config::UserConfig, wm::WindowManager, wm_state::WmState,
};

const SAVE_DELAY: Duration = Duration::from_millis(750);
const MIN_RETRY_INTERVAL: Duration = Duration::from_millis(4);
#[cfg(target_os = "windows")]
const PREVIEW_INTERVAL: Duration = Duration::from_millis(32);

/// Schedules only work with a deadline. An idle window layout has no
/// timer.
#[derive(Default)]
pub(crate) struct LayoutMaintenance {
  retry_after: Option<Instant>,
  #[cfg(target_os = "windows")]
  preview_at: Option<Instant>,
}

impl LayoutMaintenance {
  pub(crate) fn next_wake(
    &self,
    wm: &WindowManager,
    config: &UserConfig,
    now: Instant,
  ) -> Option<Instant> {
    [
      wm.unmanaged_event_summary.next_flush_at(),
      self.retry_at(&wm.state),
      save_at(&wm.state),
      self.preview_at(&wm.state),
      animation_at(&wm.state, config, now),
    ]
    .into_iter()
    .flatten()
    .min()
  }

  #[cfg(target_os = "windows")]
  pub(crate) fn begin_preview(&mut self, now: Instant) {
    self.preview_at.get_or_insert(now + PREVIEW_INTERVAL);
  }

  pub(crate) fn run(
    &mut self,
    wm: &mut WindowManager,
    config: &UserConfig,
    now: Instant,
  ) {
    wm.unmanaged_event_summary.flush(now);
    if elapsed(animation_at(&wm.state, config, now), now) {
      #[cfg(target_os = "windows")]
      crate::commands::general::advance_workspace_animation(
        &mut wm.state,
        config,
      );
    }
    #[cfg(target_os = "windows")]
    if elapsed(self.preview_at(&wm.state), now) {
      let tracking =
        crate::events::update_drop_preview(&mut wm.state, config);
      self.preview_at = tracking.then_some(now + PREVIEW_INTERVAL);
    }
    if elapsed(self.retry_at(&wm.state), now) {
      self.retry_after = Some(now + MIN_RETRY_INTERVAL);
      if let Err(error) =
        crate::commands::general::retry_pending_sync(&mut wm.state, config)
      {
        wm.state.layout_memory.error = Some(error.to_string());
      }
    }
    if elapsed(save_at(&wm.state), now) {
      if let Err(error) = WindowManager::save_layout(&mut wm.state, config)
      {
        wm.state.layout_memory.error = Some(error.to_string());
        wm.state.layout_memory.dirty_since = None;
      }
    }
  }

  fn retry_at(&self, state: &WmState) -> Option<Instant> {
    if !native_layout_active(state) {
      return None;
    }
    let deadline = match &state.layout_memory.global_sync_failure {
      Some(failure) if failure.attempts < 5 => failure.next_attempt,
      Some(_) => return None,
      None => state.layout_memory.sync_tasks.next_due_at()?,
    };
    Some(
      self
        .retry_after
        .map_or(deadline, |earliest| earliest.max(deadline)),
    )
  }

  fn preview_at(&self, state: &WmState) -> Option<Instant> {
    #[cfg(target_os = "windows")]
    if native_layout_active(state) {
      return self.preview_at;
    }
    let _ = state;
    None
  }
}

pub(crate) async fn wait_until(deadline: Option<Instant>) {
  match deadline {
    Some(deadline) => {
      tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))
        .await
    }
    None => std::future::pending::<()>().await,
  }
}

fn native_layout_active(state: &WmState) -> bool {
  #[cfg(target_os = "windows")]
  if state.game_desktop.suspended {
    return false;
  }
  !state.is_paused
}

fn save_at(state: &WmState) -> Option<Instant> {
  if state.is_paused {
    return None;
  }
  state
    .layout_memory
    .dirty_since
    .map(|changed| changed + SAVE_DELAY)
}

fn animation_at(
  state: &WmState,
  config: &UserConfig,
  now: Instant,
) -> Option<Instant> {
  #[cfg(target_os = "windows")]
  return state.workspace_animation.as_ref()?.next_frame_at(
    native_layout_active(state)
      && config.value.general.workspace_switch_animation.enabled,
    now,
  );
  #[cfg(not(target_os = "windows"))]
  {
    let _ = (state, config, now);
    None
  }
}

fn elapsed(deadline: Option<Instant>, now: Instant) -> bool {
  deadline.is_some_and(|deadline| deadline <= now)
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
  use super::*;
  use crate::{
    layout_integration_tests::{fixture, manager},
    layout_memory::SyncFailure,
    sync_tasks::Operation,
    traits::CommonGetters,
  };

  #[test]
  fn idle_layout_waits_until_its_first_deadline() {
    let (state, config, _, _, _, _) = fixture();
    let mut wm = manager(state);
    let maintenance = LayoutMaintenance::default();
    let now = Instant::now();
    assert_eq!(maintenance.next_wake(&wm, &config, now), None);
    wm.unmanaged_event_summary
      .record(wm_platform::WindowId(22), now);
    assert_eq!(
      maintenance.next_wake(&wm, &config, now),
      Some(now + Duration::from_secs(30))
    );
    wm.state.layout_memory.dirty_since = Some(now);
    assert_eq!(
      maintenance.next_wake(&wm, &config, now),
      Some(now + SAVE_DELAY)
    );
    wm.state.is_paused = true;
    assert_eq!(
      maintenance.next_wake(&wm, &config, now),
      Some(now + Duration::from_secs(30))
    );
  }

  #[test]
  fn retry_deadline_honors_global_backoff_and_games_suspension() {
    let (state, config, _, _, window, _) = fixture();
    let mut wm = manager(state);
    let maintenance = LayoutMaintenance::default();
    let now = Instant::now();
    wm.state.layout_memory.sync_tasks.execute(
      window.id(),
      Operation::ZOrder,
      "test".into(),
      now,
      || {
        anyhow::bail!("Native operation unavailable");
      },
    );
    let retry = wm.state.layout_memory.sync_tasks.next_due_at().unwrap();
    assert_eq!(maintenance.next_wake(&wm, &config, now), Some(retry));
    let next_attempt = retry + Duration::from_millis(100);
    wm.state.layout_memory.global_sync_failure = Some(SyncFailure {
      attempts: 2,
      next_attempt,
      error: "test".into(),
    });
    assert_eq!(
      maintenance.next_wake(&wm, &config, now),
      Some(next_attempt)
    );
    wm.state.game_desktop.suspended = true;
    assert_eq!(maintenance.next_wake(&wm, &config, now), None);
    wm.state.game_desktop.suspended = false;
    wm.state
      .layout_memory
      .global_sync_failure
      .as_mut()
      .unwrap()
      .attempts = 5;
    assert_eq!(maintenance.next_wake(&wm, &config, now), None);
  }

  #[test]
  fn a_spurious_drag_start_does_not_leave_an_idle_preview_timer() {
    let (state, config, _, _, _, _) = fixture();
    let mut wm = manager(state);
    let mut maintenance = LayoutMaintenance::default();
    let now = Instant::now();
    maintenance.begin_preview(now);
    let deadline = now + PREVIEW_INTERVAL;
    assert_eq!(maintenance.next_wake(&wm, &config, now), Some(deadline));
    maintenance.run(&mut wm, &config, deadline);
    assert_eq!(maintenance.next_wake(&wm, &config, deadline), None);
    assert_eq!(wm.state.test_platform_sync.attempts, 0);
  }

  #[tokio::test]
  #[ignore = "release-only isolated performance measurement"]
  async fn idle_layout_release_benchmark() {
    assert!(!cfg!(debug_assertions), "run with --release");
    let (state, config, _, _, _, _) = fixture();
    let mut wm = manager(state);
    let period = Duration::from_secs(1);
    let mut legacy_ticks = tokio::time::interval(Duration::from_millis(4));
    legacy_ticks
      .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let end = tokio::time::sleep(period);
    tokio::pin!(end);
    let (mut legacy_wakes, mut legacy_work) = (0, Duration::ZERO);
    let mut preview_updated = Instant::now();
    loop {
      tokio::select! {
        () = &mut end => break,
        _ = legacy_ticks.tick() => {
          let start = Instant::now();
          wm.unmanaged_event_summary.flush(start);
          if start.saturating_duration_since(preview_updated) >= PREVIEW_INTERVAL {
            std::hint::black_box(crate::events::update_drop_preview(&mut wm.state, &config));
            preview_updated = start;
          }
          crate::commands::general::retry_pending_sync(&mut wm.state, &config).unwrap();
          legacy_wakes += 1;
          legacy_work += start.elapsed();
        }
      }
    }

    let end = tokio::time::sleep(period);
    tokio::pin!(end);
    let mut maintenance = LayoutMaintenance::default();
    let (mut scheduled_wakes, mut scheduled_work) = (0, Duration::ZERO);
    loop {
      let wake_at = maintenance.next_wake(&wm, &config, Instant::now());
      tokio::select! {
        () = &mut end => break,
        () = wait_until(wake_at) => {
          let start = Instant::now();
          maintenance.run(&mut wm, &config, start);
          scheduled_wakes += 1;
          scheduled_work += start.elapsed();
        }
      }
    }
    println!("IDLE duration_ms=1000 legacy_wakes={legacy_wakes} scheduled_wakes={scheduled_wakes} legacy_work_ns={} scheduled_work_ns={} native_sync_attempts={}", legacy_work.as_nanos(), scheduled_work.as_nanos(), wm.state.test_platform_sync.attempts);
    assert!(legacy_wakes > 0);
    assert_eq!(scheduled_wakes, 0);
    assert_eq!(wm.state.test_platform_sync.attempts, 0);
  }
}
