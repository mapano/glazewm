//! Reads and atomically replaces a layout file and its backup.
use std::{
  fs::{self, File, OpenOptions},
  io::{self, Read},
  path::{Path, PathBuf},
};

use anyhow::{ensure, Context};
use uuid::Uuid;

use super::schema::LayoutSnapshot;

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Loads a saved layout, with a bound on the amount read before parsing.
pub(super) fn read_snapshot(
  path: &Path,
) -> anyhow::Result<Option<LayoutSnapshot>> {
  let file = match File::open(path) {
    Ok(file) => file,
    Err(error) if error.kind() == io::ErrorKind::NotFound => {
      return Ok(None)
    }
    Err(error) => return Err(error.into()),
  };
  let mut bytes = Vec::new();
  file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
  ensure!(
    bytes.len() as u64 <= MAX_FILE_BYTES,
    "Layout file too large."
  );
  let snapshot: LayoutSnapshot = serde_json::from_slice(&bytes)?;
  snapshot.validate()?;
  Ok(Some(snapshot))
}

/// Flushes the snapshot and backup before placing either at its final
/// path.
pub fn write_snapshot(
  path: &Path,
  snapshot: &LayoutSnapshot,
) -> anyhow::Result<()> {
  #[cfg(target_os = "windows")]
  let replace = |source: &Path, destination: &Path| {
    wm_platform::replace_file(source, destination)?;
    Ok(())
  };
  #[cfg(not(target_os = "windows"))]
  let replace = |source: &Path, destination: &Path| {
    fs::rename(source, destination)?;
    Ok(())
  };
  write_with(path, snapshot, replace)
}

/// Places a staged backup first so failure leaves the main file intact.
fn write_with(
  path: &Path,
  snapshot: &LayoutSnapshot,
  mut replace: impl FnMut(&Path, &Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
  snapshot.validate()?;
  let bytes = serde_json::to_vec_pretty(snapshot)?;
  ensure!(
    bytes.len() as u64 <= MAX_FILE_BYTES,
    "Layout file too large."
  );
  let staged = StagedFile::create(path, |file| {
    use std::io::Write as _;
    file.write_all(&bytes)?;
    Ok(())
  })?;
  match File::open(path) {
    Ok(mut previous) => {
      let backup = path.with_extension("json.bak");
      let staged_backup = StagedFile::create(&backup, |file| {
        io::copy(&mut previous, file)?;
        Ok(())
      })?;
      drop(previous);
      replace(&staged_backup.path, &backup)?;
    }
    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
    Err(error) => return Err(error.into()),
  }
  replace(&staged.path, path)
}

/// Owns an adjacent temporary file and removes it if replacement fails.
struct StagedFile {
  path: PathBuf,
}

impl StagedFile {
  /// Closes the flushed file before it can be renamed.
  fn create(
    destination: &Path,
    write: impl FnOnce(&mut File) -> anyhow::Result<()>,
  ) -> anyhow::Result<Self> {
    let mut name = destination
      .file_name()
      .context("Missing layout file name.")?
      .to_owned();
    name.push(format!(".{}.tmp", Uuid::new_v4()));
    let path = destination.with_file_name(name);
    let file = OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&path)?;
    let staged = Self { path };
    {
      let mut file = file;
      write(&mut file)?;
      file.sync_all()?;
    }
    Ok(staged)
  }
}

impl Drop for StagedFile {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.path);
  }
}

#[cfg(test)]
mod tests {
  use super::{read_snapshot, write_snapshot, write_with};
  use crate::{
    commands::container::resize_tiling_container,
    layout_integration_tests::fixture, layout_memory::LayoutSnapshot,
  };

  #[test]
  fn failure_at_replacement_keeps_the_previous_layout_and_cleans_up(
  ) -> anyhow::Result<()> {
    let directory = std::env::temp_dir()
      .join(format!("glazewm-write-layout-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory)?;
    let path = directory.join("wm.layout.json");
    let backup = path.with_extension("json.bak");
    let (state, _, _, _, window, _) = fixture();
    let previous = LayoutSnapshot::capture(&state);
    write_snapshot(&path, &previous)?;
    let previous_bytes = std::fs::read(&path)?;
    resize_tiling_container(&window.into(), 0.7);
    let new = LayoutSnapshot::capture(&state);
    assert_ne!(previous, new);

    let error = write_with(&path, &new, |source, destination| {
      if destination == path {
        assert_eq!(read_snapshot(source)?.as_ref(), Some(&new));
        anyhow::bail!("Injected failure before replacing the main layout");
      }
      std::fs::rename(source, destination)?;
      Ok(())
    })
    .unwrap_err();
    assert!(error.to_string().contains("Injected failure"));
    assert_eq!(std::fs::read(&path)?, previous_bytes);
    assert_eq!(read_snapshot(&backup)?, Some(previous));
    assert_eq!(std::fs::read_dir(&directory)?.count(), 2);

    write_snapshot(&path, &new)?;
    assert_eq!(read_snapshot(&path)?, Some(new));
    std::fs::remove_file(path)?;
    std::fs::remove_file(backup)?;
    std::fs::remove_dir(directory)?;
    Ok(())
  }
}
