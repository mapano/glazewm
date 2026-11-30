//! Fatal worker boundary. A failed WM is terminated, never resumed with
//! potentially inconsistent state. No desktop APIs are used here.
use std::panic::{catch_unwind, AssertUnwindSafe};

pub struct Completion {
  pub result: anyhow::Result<()>,
  pub stop_failed: bool,
}

/// Turns an unwinding panic into a diagnostic at a process boundary.
/// AssertUnwindSafe is appropriate only because no state is reused.
fn catch_failure(
  work: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
  catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|payload| {
    let message = payload
      .downcast_ref::<String>()
      .map(String::as_str)
      .or_else(|| payload.downcast_ref::<&str>().copied())
      .unwrap_or("non-string panic payload");
    Err(anyhow::anyhow!("WM worker panicked: {message}"))
  })
}

/// Requests event-loop termination on normal return, error and panic.
/// Reports a failed stop separately so the process can exit immediately.
pub fn run(
  work: impl FnOnce() -> anyhow::Result<()>,
  stop: impl FnOnce() -> anyhow::Result<()>,
) -> Completion {
  let result = catch_failure(work);
  if let Err(error) = &result {
    tracing::error!("Fatal WM failure: {error:#}");
  }
  match catch_failure(stop) {
    Ok(()) => Completion {
      result,
      stop_failed: false,
    },
    Err(stop_error) => {
      let error = match result {
        Ok(()) => stop_error.context("Failed to stop event loop"),
        Err(error) => error
          .context(format!("Failed to stop event loop: {stop_error:#}")),
      };
      tracing::error!("{error:#}");
      Completion {
        result: Err(error),
        stop_failed: true,
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::{cell::Cell, sync::mpsc, time::Duration};

  use super::*;

  #[test]
  fn success_error_and_panic_all_stop_once_after_unwinding() {
    for mode in 0..3 {
      let dropped = Cell::new(false);
      let stops = Cell::new(0);
      struct Guard<'a>(&'a Cell<bool>);
      impl Drop for Guard<'_> {
        fn drop(&mut self) {
          self.0.set(true);
        }
      }
      let completion = run(
        || {
          let _guard = Guard(&dropped);
          match mode {
            1 => anyhow::bail!("startup failed"),
            2 => panic!("worker failed"),
            _ => Ok(()),
          }
        },
        || {
          assert!(dropped.get());
          stops.set(stops.get() + 1);
          Ok(())
        },
      );
      assert_eq!(stops.get(), 1);
      assert_eq!(completion.result.is_ok(), mode == 0);
      assert!(!completion.stop_failed);
    }
  }

  #[test]
  fn worker_panic_releases_waiting_fake_event_loop() {
    let (stop_tx, stop_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
      run(
        || panic!("injected worker panic"),
        || {
          stop_tx.send(()).unwrap();
          Ok(())
        },
      )
    });
    stop_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let result = worker.join().unwrap();
    assert!(result
      .result
      .unwrap_err()
      .to_string()
      .contains("injected worker panic"));
  }

  #[test]
  fn failed_or_panicking_stop_requires_process_exit() {
    for panics in [false, true] {
      let completion = run(
        || anyhow::bail!("original failure"),
        || {
          if panics {
            panic!("stop panic");
          }
          anyhow::bail!("stop refused")
        },
      );
      assert!(completion.stop_failed);
      assert!(format!("{:#}", completion.result.unwrap_err())
        .contains("original failure"));
    }
  }

  #[test]
  fn non_string_panic_is_reported_without_another_panic() {
    let completion = run(|| std::panic::panic_any(42u32), || Ok(()));
    assert!(completion
      .result
      .unwrap_err()
      .to_string()
      .contains("non-string"));
  }
}
