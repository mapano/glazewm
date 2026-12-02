use std::{fs, io::Write, path::Path};

use anyhow::{ensure, Context};
use serde::Deserialize;
use wm_common::{
  game_process_name, parse_config, replace_staged_file, ConfigCommand,
  StagedFile,
};

mod yaml_edit;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Edit {
  Game {
    process: String,
    assigned: bool,
  },
  Replace {
    original: String,
    candidate: String,
    remove_game_process: Option<String>,
  },
}

pub(super) fn run(
  file: &Path,
  command: ConfigCommand,
) -> anyhow::Result<()> {
  match command {
    ConfigCommand::Inspect => {
      let config = parse_config(&fs::read_to_string(file)?)?;
      println!(
        "{}",
        serde_json::json!({"gameProcesses": config.general.game_desktop.game_processes})
      );
    }
    ConfigCommand::Apply { edit } => {
      let edit = serde_json::from_slice(&fs::read(edit)?)?;
      let changed = apply_edit(file, edit)?;
      println!("{}", serde_json::json!({"changed": changed}));
    }
  }
  Ok(())
}

fn apply_edit(file: &Path, edit: Edit) -> anyhow::Result<bool> {
  let file = fs::canonicalize(file).with_context(|| {
    format!("Unable to resolve configuration {}.", file.display())
  })?;
  let update = || {
    let original = fs::read_to_string(&file)?;
    let candidate = match edit {
      Edit::Game { process, assigned } => {
        change_game_assignment(&original, &process, assigned)?
      }
      Edit::Replace {
        original: expected,
        candidate,
        remove_game_process,
      } => {
        unchanged(&original, &expected)?;
        match remove_game_process {
          Some(process) => {
            change_game_assignment(&candidate, &process, false)?
          }
          None => candidate,
        }
      }
    };
    save_with(&file, &original, &candidate, replace_staged_file)
  };
  #[cfg(target_os = "windows")]
  return wm_platform::with_file_edit_lock(&file, update)?;
  #[cfg(not(target_os = "windows"))]
  update()
}

fn change_game_assignment(
  text: &str,
  process: &str,
  assigned: bool,
) -> anyhow::Result<String> {
  let config = parse_config(text)?;
  let normalized = game_process_name(process);
  ensure!(!normalized.is_empty(), "Missing application name.");
  let original = config.general.game_desktop.game_processes;
  let mut entries = original
    .iter()
    .filter(|name| {
      !game_process_name(name).eq_ignore_ascii_case(normalized)
    })
    .cloned()
    .collect::<Vec<_>>();
  if assigned {
    entries.push(normalized.to_owned());
  }
  if entries == original {
    return Ok(text.to_owned());
  }
  yaml_edit::replace_game_processes(text, &entries)
}

fn unchanged(observed: &str, expected: &str) -> anyhow::Result<()> {
  ensure!(observed == expected, "The configuration changed while it was being edited. Reopen the assignment editor.");
  Ok(())
}

fn save_with(
  file: &Path,
  original: &str,
  candidate: &str,
  mut replace: impl FnMut(&Path, &Path) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
  parse_config(candidate)
    .context("The edited configuration is invalid.")?;
  unchanged(&fs::read_to_string(file)?, original)?;
  if candidate == original {
    return Ok(false);
  }
  let staged = StagedFile::create(file, |file| {
    Ok(file.write_all(candidate.as_bytes())?)
  })?;
  let mut backup_name = file
    .file_name()
    .context("Missing configuration file name.")?
    .to_owned();
  backup_name.push(format!(".before-assignment-{}", uuid::Uuid::new_v4()));
  let backup = file.with_file_name(backup_name);
  let staged_backup = StagedFile::create(&backup, |file| {
    Ok(file.write_all(original.as_bytes())?)
  })?;
  replace(staged_backup.path(), &backup)
    .context("Unable to save the previous configuration.")?;
  unchanged(&fs::read_to_string(file)?, original)?;
  replace(staged.path(), file)
    .context("Unable to replace the configuration.")?;
  Ok(true)
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;

  const WORKSPACES: &str = "workspaces:\n  - name: '1'\n";

  struct Profile(PathBuf);

  impl Profile {
    fn new(text: &str) -> Self {
      let directory = std::env::temp_dir()
        .join(format!("glazewm-config-edit-{}", uuid::Uuid::new_v4()));
      fs::create_dir(&directory).unwrap();
      fs::write(directory.join("config.yaml"), text).unwrap();
      Self(directory)
    }

    fn file(&self) -> PathBuf {
      self.0.join("config.yaml")
    }
  }

  impl Drop for Profile {
    fn drop(&mut self) {
      for entry in fs::read_dir(&self.0).into_iter().flatten().flatten() {
        let _ = fs::remove_file(entry.path());
      }
      let _ = fs::remove_dir(&self.0);
    }
  }

  #[test]
  fn adding_a_game_to_legacy_yaml_preserves_unrelated_text_and_keeps_games_disabled(
  ) {
    for original in [
      format!("# Łódź\n{WORKSPACES}"),
      format!(
        "\u{feff}general: {{focus_follows_cursor: true}} # retain\r\n{}",
        WORKSPACES.replace('\n', "\r\n")
      ),
      format!("general:\n  focus_follows_cursor: true\n{WORKSPACES}"),
      format!("general:\n  game_desktop: {{}} # retain\n{WORKSPACES}"),
    ] {
      assert_eq!(
        change_game_assignment(&original, "missing.exe", false).unwrap(),
        original
      );
      let changed =
        change_game_assignment(&original, "  Łódź.EXE ", true).unwrap();
      let config = parse_config(&changed).unwrap();
      assert!(!config.general.game_desktop.enabled);
      assert_eq!(config.general.game_desktop.game_processes, ["Łódź"]);
      assert!(
        changed.contains(&WORKSPACES[..WORKSPACES.find('\n').unwrap()])
      );
      assert_eq!(
        changed.starts_with('\u{feff}'),
        original.starts_with('\u{feff}')
      );
      for marker in ["# Łódź", "# retain", "focus_follows_cursor: true"]
      {
        assert_eq!(changed.contains(marker), original.contains(marker));
      }
    }
  }

  #[test]
  fn game_editor_reads_yaml_flow_and_block_lists_and_keeps_neighbouring_comments(
  ) {
    for list in [
      "    game_processes: [foo.exe, 'bar''s game'] # preserve\n",
      "    game_processes:\n      - foo.exe\n      - 'bar''s game' # preserve\n",
      "    game_processes:\n    - foo.exe\n    - 'bar''s game' # preserve\n",
    ] {
      let original = format!("general:\n  game_desktop:\n    enabled: true\n{list}    name: Gry\n{WORKSPACES}");
      let changed = change_game_assignment(&original, "FOO", false).unwrap();
      let config = parse_config(&changed).unwrap();
      assert!(config.general.game_desktop.enabled);
      assert_eq!(config.general.game_desktop.game_processes, ["bar's game"]);
      assert!(changed.contains("# preserve\n    name: Gry"));
      let changed = change_game_assignment(&changed, r#"Window "with" a \path"#, true).unwrap();
      assert_eq!(parse_config(&changed).unwrap().general.game_desktop.game_processes, ["bar's game", r#"Window "with" a \path"#]);
    }
  }

  #[test]
  fn alias_edit_that_could_affect_another_setting_keeps_the_source() {
    let original = format!("general:\n  game_desktop:\n    game_processes: &shared [foo]\nother: *shared\n{WORKSPACES}");
    assert!(parse_config(&original).is_ok());
    assert!(change_game_assignment(&original, "foo", false).is_err());
  }

  #[test]
  fn invalid_or_outdated_edit_cannot_replace_the_active_file() {
    let profile = Profile::new(WORKSPACES);
    let path = profile.file();
    assert!(save_with(&path, WORKSPACES, "workspaces: [", |_, _| panic!(
      "invalid YAML reached replacement"
    ))
    .is_err());
    let changed =
      format!("general: {{focus_follows_cursor: true}}\n{WORKSPACES}");
    fs::write(&path, &changed).unwrap();
    assert!(save_with(&path, WORKSPACES, WORKSPACES, |_, _| panic!(
      "old edit reached replacement"
    ))
    .is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), changed);
    assert_eq!(fs::read_dir(&profile.0).unwrap().count(), 1);
  }

  #[test]
  fn failed_atomic_replacement_keeps_previous_bytes_and_discards_temporary_files(
  ) {
    let profile = Profile::new(WORKSPACES);
    let path = profile.file();
    let changed =
      format!("general: {{focus_follows_cursor: true}}\n{WORKSPACES}");
    let error =
      save_with(&path, WORKSPACES, &changed, |source, destination| {
        if destination == path {
          assert_eq!(fs::read_to_string(source)?, changed);
          anyhow::bail!("Injected failure at final replacement");
        }
        replace_staged_file(source, destination)
      })
      .unwrap_err();
    assert!(format!("{error:#}").contains("Injected failure"));
    assert_eq!(fs::read_to_string(&path).unwrap(), WORKSPACES);
    let backup = fs::read_dir(&profile.0)
      .unwrap()
      .map(|entry| entry.unwrap().path())
      .filter(|entry| entry != &path)
      .collect::<Vec<_>>();
    assert_eq!(backup.len(), 1);
    assert!(backup[0]
      .file_name()
      .unwrap()
      .to_string_lossy()
      .contains(".before-assignment-"));
    assert_eq!(fs::read_to_string(&backup[0]).unwrap(), WORKSPACES);
    assert!(
      save_with(&path, WORKSPACES, &changed, replace_staged_file).unwrap()
    );
    assert_eq!(fs::read_to_string(path).unwrap(), changed);
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn simultaneous_game_assignments_preserve_both_edits() {
    let profile = Profile::new(WORKSPACES);
    let path = profile.file();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
      for process in ["first", "second"] {
        let start = &start;
        let path = &path;
        scope.spawn(move || {
          start.wait();
          assert!(apply_edit(
            path,
            Edit::Game {
              process: process.into(),
              assigned: true
            }
          )
          .unwrap());
        });
      }
    });
    let mut processes = parse_config(&fs::read_to_string(path).unwrap())
      .unwrap()
      .general
      .game_desktop
      .game_processes;
    processes.sort();
    assert_eq!(processes, ["first", "second"]);
  }
}
