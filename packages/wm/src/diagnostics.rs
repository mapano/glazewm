//! Bounded diagnostic logs, written off the window-management thread.
use std::{
  fs::{self, File, OpenOptions},
  io::{self, Write},
  path::{Path, PathBuf},
};

use anyhow::Context;
use tracing_subscriber::{
  filter::LevelFilter,
  fmt::{self, writer::MakeWriterExt},
  layer::SubscriberExt,
  Layer,
};
use wm_common::Verbosity;

/// Bounded summary of movement notifications for unmanaged windows.
#[derive(Default)]
pub struct UnmanagedEventSummary {
  started: Option<std::time::Instant>,
  count: u64,
  samples: Vec<wm_platform::WindowId>,
}

impl UnmanagedEventSummary {
  pub(crate) fn next_flush_at(&self) -> Option<std::time::Instant> {
    self
      .started
      .map(|at| at + std::time::Duration::from_secs(30))
  }

  /// Counts an ignored event without allocating per-event or per-window
  /// state.
  pub fn record(
    &mut self,
    id: wm_platform::WindowId,
    now: std::time::Instant,
  ) {
    self.flush(now);
    self.started.get_or_insert(now);
    self.count = self.count.saturating_add(1);
    if self.samples.len() < 16 && !self.samples.contains(&id) {
      self.samples.push(id);
    }
  }

  /// Emits at most one summary every thirty seconds, including idle
  /// periods.
  pub fn flush(&mut self, now: std::time::Instant) {
    if self.next_flush_at().is_some_and(|at| now >= at) {
      tracing::debug!(count = self.count, handles = ?self.samples,
        "Ignored unmanaged window movement notifications");
      self.started = None;
      self.count = 0;
      self.samples.clear();
    }
  }
}

struct RotatingWriter {
  path: PathBuf,
  file: Option<File>,
  bytes: u64,
  limit: u64,
  backups: usize,
}

impl RotatingWriter {
  /// Opens an append-only log, preserving earlier sessions until rotation.
  fn new(path: PathBuf, limit: u64, backups: usize) -> io::Result<Self> {
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    let bytes = file.metadata()?.len();
    Ok(Self {
      path,
      file: Some(file),
      bytes,
      limit,
      backups,
    })
  }

  /// Names archives without changing the base log's extension.
  fn archive(&self, index: usize) -> PathBuf {
    let mut name = self.path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    name.into()
  }

  /// Closes the handle before renaming files, as required on Windows.
  fn rotate(&mut self) -> io::Result<()> {
    if let Some(mut file) = self.file.take() {
      file.flush()?;
    }
    let result = (|| {
      let oldest = self.archive(self.backups);
      if oldest.exists() {
        fs::remove_file(oldest)?;
      }
      for index in (1..self.backups).rev() {
        let source = self.archive(index);
        if source.exists() {
          fs::rename(source, self.archive(index + 1))?;
        }
      }
      fs::rename(&self.path, self.archive(1))
    })();
    // Reopen even after a failed rename so subsequent writes can recover.
    let file = OpenOptions::new()
      .create(true)
      .append(true)
      .open(&self.path)?;
    self.bytes = file.metadata()?.len();
    self.file = Some(file);
    result
  }
}

impl Write for RotatingWriter {
  fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
    // Split unusually large events too, keeping a strict per-file bound.
    let mut remaining = buffer;
    while !remaining.is_empty() {
      if self.bytes >= self.limit {
        self.rotate()?;
      }
      let length = remaining.len().min((self.limit - self.bytes) as usize);
      self
        .file
        .as_mut()
        .ok_or_else(|| io::Error::other("Log is closed"))?
        .write_all(&remaining[..length])?;
      self.bytes += length as u64;
      remaining = &remaining[length..];
    }
    Ok(buffer.len())
  }

  fn flush(&mut self) -> io::Result<()> {
    self
      .file
      .as_mut()
      .ok_or_else(|| io::Error::other("Log is closed"))?
      .flush()
  }
}

/// Installs session metadata, panic diagnostics and bounded file writers.
/// The guard stays in main until worker completion, including fatal exits.
pub fn setup_logging(
  verbosity: &Verbosity,
) -> anyhow::Result<tracing_appender::non_blocking::WorkerGuard> {
  if let Some(directory) =
    std::env::var_os("GLAZEWM_LOG_DIR").filter(|path| !path.is_empty())
  {
    return setup_in(Path::new(&directory), verbosity);
  }
  let directory = home::home_dir()
    .context("Unable to get home directory")?
    .join(".glzr/glazewm");
  setup_in(&directory, verbosity)
}

/// Initializes log files under the supplied directory.
fn setup_in(
  directory: &Path,
  verbosity: &Verbosity,
) -> anyhow::Result<tracing_appender::non_blocking::WorkerGuard> {
  fs::create_dir_all(directory)?;
  let (writer, guard) =
    tracing_appender::non_blocking(RotatingWriter::new(
      directory.join("diagnostics.log"),
      8 * 1024 * 1024,
      7,
    )?);
  let dropped = writer.error_counter();
  // Errors are synchronous so a hard process exit preserves fatal reports.
  let errors = std::sync::Mutex::new(RotatingWriter::new(
    directory.join("errors.log"),
    2 * 1024 * 1024,
    2,
  )?);
  let subscriber = tracing_subscriber::registry()
    .with(
      fmt::layer()
        .with_writer(std::io::stdout.with_max_level(verbosity.level()))
        .with_filter(LevelFilter::from_level(verbosity.level())),
    )
    .with(
      fmt::layer()
        .with_ansi(false)
        .with_thread_names(true)
        .with_writer(writer)
        .with_filter(LevelFilter::DEBUG),
    )
    .with(
      fmt::layer()
        .with_ansi(false)
        .with_writer(errors)
        .with_filter(LevelFilter::WARN),
    );
  tracing::subscriber::set_global_default(subscriber)?;
  let previous_hook = std::panic::take_hook();
  std::panic::set_hook(Box::new(move |panic| {
    tracing::error!(panic = %panic, backtrace = %std::backtrace::Backtrace::force_capture(), "Process panicked");
    previous_hook(panic);
  }));
  std::thread::Builder::new()
    .name("log-health".into())
    .spawn(move || {
      let mut previous = 0;
      loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
        let count = dropped.dropped_lines();
        if count != previous {
          tracing::warn!(
            dropped_lines = count,
            "Diagnostic queue overflow; some events were lost"
          );
          previous = count;
        }
      }
    })?;
  tracing::info!(session = %uuid::Uuid::new_v4(), pid = std::process::id(),
    version = env!("VERSION_NUMBER"), build = env!("WM_BUILD_ID"),
    executable = ?std::env::current_exe(), os = std::env::consts::OS,
    "Diagnostic session started; timestamps are UTC");
  Ok(guard)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn unmanaged_event_storm_has_bounded_samples_and_periodic_reset() {
    let now = std::time::Instant::now();
    let mut summary = UnmanagedEventSummary::default();
    for id in 0..100_000 {
      summary.record(wm_platform::WindowId(id), now);
    }
    assert_eq!(summary.count, 100_000);
    assert_eq!(summary.samples.len(), 16);
    summary.flush(now + std::time::Duration::from_secs(29));
    assert_eq!(summary.count, 100_000);
    summary.flush(now + std::time::Duration::from_secs(30));
    assert_eq!(summary.count, 0);
    assert!(summary.samples.is_empty());
    assert!(summary.started.is_none());
  }

  #[test]
  fn rotation_bounds_size_retains_order_and_appends_after_restart(
  ) -> io::Result<()> {
    let directory = std::env::temp_dir()
      .join(format!("wm-logs-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&directory)?;
    let path = directory.join("diagnostics.log");
    let mut writer = RotatingWriter::new(path.clone(), 4, 2)?;
    writer.write_all(b"abcdefghijklmnop")?;
    writer.flush()?;
    assert_eq!(fs::read(writer.archive(2))?, b"efgh");
    assert_eq!(fs::read(writer.archive(1))?, b"ijkl");
    assert_eq!(fs::read(&path)?, b"mnop");
    assert!(!writer.archive(3).exists());
    drop(writer);
    let mut writer = RotatingWriter::new(path.clone(), 4, 2)?;
    writer.write_all(b"qr")?;
    writer.flush()?;
    assert_eq!(fs::read(writer.archive(1))?, b"mnop");
    assert_eq!(fs::read(&path)?, b"qr");
    drop(writer);
    fs::remove_dir_all(directory)
  }
}
