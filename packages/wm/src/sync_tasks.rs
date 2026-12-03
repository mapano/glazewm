//! Retry isolation for native operations. The caller supplies time and
//! effects, so scheduling tests never need real desktop handles.
use std::{
  collections::HashMap,
  time::{Duration, Instant},
};

use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Operation {
  ReloadReset,
  Geometry,
  Visibility,
  Focus,
  Minimize,
  ZOrder,
  Cursor,
}

#[derive(Clone, Debug)]
pub struct Failure {
  pub desired: String,
  pub attempts: u32,
  pub next_attempt: Instant,
  pub error: String,
  pub phase: Phase,
  pub generation: u64,
  pub started: Option<Instant>,
  pub last_read: Option<Instant>,
  pub deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
  Ready,
  Waiting,
  Confirmed,
  Exhausted,
  Superseded,
}

/// Whether the native setter ran or was deferred by a prerequisite.
pub enum NativeAttempt {
  Applied,
  Deferred,
}

#[derive(Clone, Debug)]
pub struct Completion {
  pub id: Uuid,
  pub operation: Operation,
  pub generation: u64,
  pub phase: Phase,
  pub attempts: u32,
}

#[derive(Clone, Default)]
pub struct SyncTasks {
  pub failures: HashMap<(Uuid, Operation), Failure>,
  pub recent: std::collections::VecDeque<Completion>,
  generation: u64,
}

impl SyncTasks {
  /// Applies an observation only when it belongs to the current
  /// generation.
  pub fn confirm(
    &mut self,
    id: Uuid,
    operation: Operation,
    generation: u64,
  ) -> bool {
    let key = (id, operation);
    if self
      .failures
      .get(&key)
      .is_some_and(|t| t.generation == generation)
    {
      self.complete(key, Phase::Confirmed);
      true
    } else {
      false
    }
  }
  /// Runs only eligible work. A changed desired value supersedes its
  /// failure; identical event bursts cannot reset its retry budget.
  pub fn execute(
    &mut self,
    id: Uuid,
    operation: Operation,
    desired: String,
    now: Instant,
    effect: impl FnOnce() -> anyhow::Result<()>,
  ) -> bool {
    let key = (id, operation);
    if self
      .failures
      .get(&key)
      .is_some_and(|f| f.desired != desired)
    {
      self.failures.remove(&key);
    }
    if self
      .failures
      .get(&key)
      .is_some_and(|f| f.attempts >= 5 || f.next_attempt > now)
    {
      return false;
    }
    match effect() {
      Ok(()) => {
        self.failures.remove(&key);
        true
      }
      Err(error) => {
        let previous = self.failures.get(&key).map_or(0, |f| f.attempts);
        tracing::warn!(%id, ?operation, %desired, attempt = previous + 1, error = %format!("{error:#}"), "Native synchronization failed");
        self.failures.insert(
          key,
          Failure {
            desired,
            attempts: previous + 1,
            next_attempt: now
              + Duration::from_millis(50 * 3u64.pow(previous.min(4))),
            error: format!("{error:#}"),
            phase: if previous >= 4 {
              Phase::Exhausted
            } else {
              Phase::Ready
            },
            generation: 0,
            started: None,
            last_read: None,
            deadline: None,
          },
        );
        false
      }
    }
  }

  /// Returns retry work whose delay has elapsed; exhausted tasks stay
  /// visible.
  pub fn due(&self, now: Instant) -> Vec<(Uuid, Operation)> {
    self
      .failures
      .iter()
      .filter(|(_, f)| {
        f.phase != Phase::Exhausted && f.next_attempt <= now
      })
      .map(|(key, _)| *key)
      .collect()
  }

  pub(crate) fn next_due_at(&self) -> Option<Instant> {
    self
      .failures
      .values()
      .filter(|task| task.phase != Phase::Exhausted)
      .map(|task| task.next_attempt)
      .min()
  }

  /// Cancels a superseded singleton target without affecting other
  /// operations.
  pub fn retain_target(&mut self, operation: Operation, target: Uuid) {
    let old = self
      .failures
      .keys()
      .filter(|(id, op)| *op == operation && *id != target)
      .copied()
      .collect::<Vec<_>>();
    for key in old {
      self.complete(key, Phase::Superseded);
    }
  }

  /// Removes work made obsolete by a new native/window state.
  pub fn cancel(&mut self, id: Uuid, operation: Operation) {
    self.complete((id, operation), Phase::Superseded);
  }

  /// An observed foreground target confirms itself and supersedes older
  /// focus.
  pub fn acknowledge_focus(&mut self, id: Uuid) {
    self.retain_target(Operation::Focus, id);
    self.complete((id, Operation::Focus), Phase::Confirmed);
  }

  /// Schedules an event-triggered observation without exceeding 62.5
  /// reads/s.
  pub fn nudge(&mut self, id: Uuid, operation: Operation, now: Instant) {
    if let Some(task) = self.failures.get_mut(&(id, operation)) {
      if task.phase == Phase::Waiting
        && task.last_read.is_none_or(|read| {
          now.saturating_duration_since(read) >= Duration::from_millis(16)
        })
      {
        task.next_attempt = task.next_attempt.min(now);
      }
    }
  }

  /// Records terminal phases without retaining an unbounded per-window
  /// ledger.
  fn complete(&mut self, key: (Uuid, Operation), phase: Phase) {
    if let Some(task) = self.failures.remove(&key) {
      self.recent.push_back(Completion {
        id: key.0,
        operation: key.1,
        generation: task.generation,
        phase,
        attempts: task.attempts,
      });
      while self.recent.len() > 200 {
        self.recent.pop_front();
      }
    }
  }

  /// Advances one async task. A successful setter is never reissued while
  /// awaiting acknowledgement; observation failures remain unknown.
  #[cfg(test)]
  pub fn drive(
    &mut self,
    id: Uuid,
    operation: Operation,
    desired: String,
    now: Instant,
    timeout: Duration,
    observe: impl FnOnce() -> anyhow::Result<bool>,
    set: impl FnOnce() -> anyhow::Result<()>,
  ) -> bool {
    self.drive_guarded(
      id,
      operation,
      desired,
      now,
      timeout,
      observe,
      || true,
      || set().map(|()| NativeAttempt::Applied),
    )
  }

  /// Confirms or attempts a request only while its desktop still permits
  /// native effects. Deferring a setter preserves its retry budget.
  #[allow(clippy::too_many_arguments)]
  pub fn drive_guarded(
    &mut self,
    id: Uuid,
    operation: Operation,
    desired: String,
    now: Instant,
    timeout: Duration,
    observe: impl FnOnce() -> anyhow::Result<bool>,
    still_allowed: impl FnOnce() -> bool,
    set: impl FnOnce() -> anyhow::Result<NativeAttempt>,
  ) -> bool {
    let key = (id, operation);
    if self
      .failures
      .get(&key)
      .is_some_and(|task| task.desired != desired)
    {
      self.complete(key, Phase::Superseded);
    }
    if !self.failures.contains_key(&key) {
      self.generation = self.generation.wrapping_add(1);
      self.failures.insert(
        key,
        Failure {
          desired,
          attempts: 0,
          next_attempt: now,
          error: String::new(),
          phase: Phase::Ready,
          generation: self.generation,
          started: None,
          last_read: None,
          deadline: None,
        },
      );
    }
    let Some(task) = self.failures.get_mut(&key) else {
      return false;
    };
    if task.phase != Phase::Exhausted && task.next_attempt > now {
      return false;
    }
    if let Some(last) = task.last_read {
      if now.saturating_duration_since(last) < Duration::from_millis(16) {
        task.next_attempt = last + Duration::from_millis(16);
        return false;
      }
    }
    task.last_read = Some(now);
    let observed = observe();
    if !still_allowed() {
      task.error =
        "Native access deferred until the work desktop is available"
          .into();
      task.next_attempt = now + Duration::from_millis(50);
      return false;
    }
    match observed {
      Ok(true) => {
        self.complete(key, Phase::Confirmed);
        return true;
      }
      Ok(false) => task.error = "Desired state not yet observed".into(),
      Err(error) => task.error = format!("Observation failed: {error:#}"),
    }
    // Exhaustion stops setters/timer polling, not a later verified success
    // observed while processing a new event.
    if task.phase == Phase::Exhausted {
      return false;
    }
    if task.phase == Phase::Waiting {
      if task.deadline.is_some_and(|deadline| now < deadline) {
        let start = task.started.unwrap_or(now);
        task.next_attempt = [16, 50, 100, 250, 500]
          .into_iter()
          .map(|ms| start + Duration::from_millis(ms))
          .find(|at| *at > now)
          .unwrap_or(now + Duration::from_millis(16))
          .min(task.deadline.unwrap_or(now));
        return false;
      }
      task.phase = if task.attempts >= 5 {
        Phase::Exhausted
      } else {
        Phase::Ready
      };
      task.next_attempt = now
        + Duration::from_millis(
          50 * 3u64.pow(task.attempts.saturating_sub(1).min(3)),
        );
      return false;
    }
    match set() {
      Ok(NativeAttempt::Deferred) => {
        task.next_attempt = now + Duration::from_millis(50);
      }
      Ok(NativeAttempt::Applied) => {
        task.attempts += 1;
        task.phase = Phase::Waiting;
        task.started = Some(now);
        task.deadline = Some(now + timeout);
        task.next_attempt = now + Duration::from_millis(16);
      }
      Err(error) => {
        task.attempts += 1;
        task.error = format!("Setter failed: {error:#}");
        task.phase = if task.attempts >= 5 {
          Phase::Exhausted
        } else {
          Phase::Ready
        };
        task.next_attempt = now
          + Duration::from_millis(
            50 * 3u64.pow(task.attempts.saturating_sub(1).min(3)),
          );
        tracing::warn!(%id, ?operation, generation=task.generation, attempt=task.attempts, error=%task.error, "Native setter failed");
      }
    }
    false
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn async_setter_waits_for_ack_and_observation_errors_never_confirm() {
    let mut tasks = SyncTasks::default();
    let id = Uuid::new_v4();
    let now = Instant::now();
    let calls = std::cell::Cell::new(0);
    let reads = std::cell::Cell::new(0);
    for ms in 0..250 {
      tasks.drive(
        id,
        Operation::Visibility,
        "hide".into(),
        now + Duration::from_millis(ms),
        Duration::from_millis(250),
        || {
          reads.set(reads.get() + 1);
          anyhow::bail!("read unavailable")
        },
        || {
          calls.set(calls.get() + 1);
          Ok(())
        },
      );
    }
    assert_eq!(calls.get(), 1);
    assert_eq!(reads.get(), 4); // Initial, 16, 50, 100 ms.
    assert_eq!(
      tasks.failures[&(id, Operation::Visibility)].phase,
      Phase::Waiting
    );
    assert!(tasks.drive(
      id,
      Operation::Visibility,
      "hide".into(),
      now + Duration::from_millis(250),
      Duration::from_millis(250),
      || Ok(true),
      || panic!("already completed")
    ));
    assert_eq!(tasks.recent.back().unwrap().phase, Phase::Confirmed);
    assert_eq!(tasks.recent.back().unwrap().attempts, 1);
  }

  #[test]
  fn five_missing_acknowledgements_exhaust_only_the_failing_task() {
    let mut tasks = SyncTasks::default();
    let id = Uuid::new_v4();
    let now = Instant::now();
    let setters = std::cell::Cell::new(0);
    for ms in 0..6000 {
      tasks.drive(
        id,
        Operation::Geometry,
        "rect".into(),
        now + Duration::from_millis(ms),
        Duration::from_millis(500),
        || Ok(false),
        || {
          setters.set(setters.get() + 1);
          Ok(())
        },
      );
    }
    assert_eq!(setters.get(), 5);
    assert_eq!(
      tasks.failures[&(id, Operation::Geometry)].phase,
      Phase::Exhausted
    );
    assert!(tasks.due(now + Duration::from_secs(10)).is_empty());
    assert!(tasks.drive(
      id,
      Operation::Geometry,
      "rect".into(),
      now + Duration::from_secs(10),
      Duration::from_millis(500),
      || Ok(true),
      || panic!("exhausted setter must not run")
    ));
    assert_eq!(tasks.recent.back().unwrap().attempts, 5);
    assert!(tasks.drive(
      Uuid::new_v4(),
      Operation::Geometry,
      "rect".into(),
      now,
      Duration::from_millis(500),
      || Ok(true),
      || panic!("already correct")
    ));
  }

  #[test]
  fn newer_target_rejects_old_acknowledgement_and_starts_fresh_budget() {
    let mut tasks = SyncTasks::default();
    let id = Uuid::new_v4();
    let now = Instant::now();
    tasks.drive(
      id,
      Operation::Visibility,
      "hide".into(),
      now,
      Duration::from_millis(250),
      || Ok(false),
      || Ok(()),
    );
    let old = tasks.failures[&(id, Operation::Visibility)].generation;
    tasks.drive(
      id,
      Operation::Visibility,
      "show".into(),
      now,
      Duration::from_millis(250),
      || Ok(false),
      || Ok(()),
    );
    assert!(!tasks.confirm(id, Operation::Visibility, old));
    assert_eq!(tasks.failures[&(id, Operation::Visibility)].attempts, 1);
    assert_eq!(tasks.recent.back().unwrap().phase, Phase::Superseded);
    let new = tasks.failures[&(id, Operation::Visibility)].generation;
    assert!(tasks.confirm(id, Operation::Visibility, new));
  }

  #[test]
  fn new_focus_cancels_only_old_focus_and_retry_recovers() {
    let mut tasks = SyncTasks::default();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let now = Instant::now();
    tasks.execute(a, Operation::Focus, "a".into(), now, || {
      anyhow::bail!("focus")
    });
    tasks.execute(a, Operation::Visibility, "hide".into(), now, || {
      anyhow::bail!("hide")
    });
    tasks.retain_target(Operation::Focus, b);
    assert!(!tasks.failures.contains_key(&(a, Operation::Focus)));
    assert!(tasks.failures.contains_key(&(a, Operation::Visibility)));
    let due = tasks.failures[&(a, Operation::Visibility)].next_attempt;
    assert!(!tasks.execute(
      a,
      Operation::Visibility,
      "hide".into(),
      due - Duration::from_millis(1),
      || panic!("too early")
    ));
    assert!(tasks.execute(
      a,
      Operation::Visibility,
      "hide".into(),
      due,
      || Ok(())
    ));
    assert!(tasks.failures.is_empty());
  }

  #[test]
  fn acknowledging_minimize_does_not_acknowledge_failed_focus() {
    use crate::{
      models::TilingWindow, pending_sync::PendingSync,
      traits::CommonGetters,
    };
    let window: crate::models::WindowContainer =
      TilingWindow::mock().call().into();
    let mut pending = PendingSync::default();
    pending.queue_minimize(window.clone());
    pending.queue_focus_change();
    pending.acknowledge_minimize(window.id());
    pending.acknowledge_effects();
    assert_eq!(pending.windows_to_minimize().count(), 0);
    assert!(pending.needs_focus_update());
  }

  #[test]
  fn failing_focus_does_not_block_geometry_or_visibility() {
    let mut tasks = SyncTasks::default();
    let now = Instant::now();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    assert!(!tasks.execute(
      a,
      Operation::Focus,
      "a".into(),
      now,
      || anyhow::bail!("denied")
    ));
    let mut calls = Vec::new();
    assert!(tasks.execute(
      b,
      Operation::Geometry,
      "rect".into(),
      now,
      || {
        calls.push("move b");
        Ok(())
      }
    ));
    assert!(tasks.execute(
      a,
      Operation::Visibility,
      "hide".into(),
      now,
      || {
        calls.push("hide a");
        Ok(())
      }
    ));
    assert_eq!(calls, ["move b", "hide a"]);
  }

  #[test]
  fn event_bursts_and_target_changes_preserve_independent_budgets() {
    let mut tasks = SyncTasks::default();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let mut now = Instant::now();
    let mut calls = 0;
    for attempt in 1..=5 {
      for _ in 0..1000 {
        tasks.execute(a, Operation::Geometry, "old".into(), now, || {
          calls += 1;
          anyhow::bail!("denied")
        });
      }
      assert_eq!(calls, attempt);
      now = tasks.failures[&(a, Operation::Geometry)].next_attempt;
    }
    assert!(tasks.due(now).is_empty());
    assert!(tasks.execute(
      b,
      Operation::Geometry,
      "new".into(),
      now,
      || Ok(())
    ));
    assert!(!tasks.execute(
      a,
      Operation::Geometry,
      "old".into(),
      now,
      || panic!("exhausted")
    ));
    assert!(tasks.execute(
      a,
      Operation::Geometry,
      "new".into(),
      now,
      || Ok(())
    ));
    assert!(tasks.failures.is_empty());
  }
}
