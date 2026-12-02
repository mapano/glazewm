use std::{
  fs::{self, File, OpenOptions},
  path::{Path, PathBuf},
};

use anyhow::Context;
use uuid::Uuid;

/// Owns an adjacent, flushed file until it is renamed or discarded.
pub struct StagedFile {
  path: PathBuf,
}

impl StagedFile {
  pub fn create(
    destination: &Path,
    write: impl FnOnce(&mut File) -> anyhow::Result<()>,
  ) -> anyhow::Result<Self> {
    let mut name = destination
      .file_name()
      .context("Missing file name.")?
      .to_owned();
    name.push(format!(".{}.tmp", Uuid::new_v4()));
    let path = destination.with_file_name(name);
    let mut file = OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&path)?;
    let staged = Self { path };
    // Close the handle before the staged path can be replaced or removed.
    let result = write(&mut file).and_then(|()| Ok(file.sync_all()?));
    drop(file);
    result?;
    Ok(staged)
  }

  #[must_use]
  pub fn path(&self) -> &Path {
    &self.path
  }
}

impl Drop for StagedFile {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.path);
  }
}

pub fn replace_staged_file(
  source: &Path,
  destination: &Path,
) -> anyhow::Result<()> {
  #[cfg(target_os = "windows")]
  wm_platform::replace_file(source, destination)?;
  #[cfg(not(target_os = "windows"))]
  fs::rename(source, destination)?;
  Ok(())
}
