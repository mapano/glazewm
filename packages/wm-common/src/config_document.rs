use std::collections::HashSet;

use anyhow::Context;

use crate::{InvokeCommand, MatchType, ParsedConfig};

/// Parses the persisted YAML and validates the same references for
/// startup, reload and local configuration edits.
pub fn parse_config(text: &str) -> anyhow::Result<ParsedConfig> {
  let text = text.strip_prefix('\u{feff}').unwrap_or(text);
  let value: ParsedConfig = serde_yaml::from_str(text)?;
  validate_value(&value)?;
  let supplied: serde_yaml::Value = serde_yaml::from_str(text)?;
  let known = serde_yaml::to_value(&value)?;
  warn_unknown_fields(&supplied, &known, "");
  Ok(value)
}

/// Validates references before atomically replacing the active
/// configuration.
fn validate_value(value: &ParsedConfig) -> anyhow::Result<()> {
  anyhow::ensure!(
    !value
      .general
      .config_reload_commands
      .contains(&InvokeCommand::WmReloadConfig),
    "config_reload_commands cannot reload the configuration recursively."
  );
  if let Some(id) = &value.general.game_desktop.work_desktop {
    uuid::Uuid::parse_str(id)
      .context("Invalid game_desktop.work_desktop GUID.")?;
  }
  anyhow::ensure!(
    !value.general.game_desktop.enabled
      || !value.general.game_desktop.name.trim().is_empty(),
    "Game desktop name must not be empty."
  );
  let mut names = HashSet::new();
  anyhow::ensure!(
    !value.workspaces.is_empty(),
    "At least one workspace must be configured."
  );
  for workspace in &value.workspaces {
    anyhow::ensure!(
      !workspace.name.trim().is_empty() && names.insert(&workspace.name),
      "Workspace names must be nonempty and unique."
    );
  }
  for rule in &value.window_rules {
    for command in &rule.commands {
      if let InvokeCommand::Move(args) = command {
        if let Some(name) = &args.workspace {
          anyhow::ensure!(
            names.contains(name),
            "Window rule references unknown workspace {name}."
          );
        }
      }
    }
    for matcher in &rule.match_window {
      for field in [
        &matcher.window_process,
        &matcher.window_class,
        &matcher.window_title,
      ]
      .into_iter()
      .flatten()
      {
        match field {
          MatchType::Regex { regex }
          | MatchType::NotRegex { not_regex: regex } => {
            regex::Regex::new(regex)
              .context("Invalid window rule regex.")?;
          }
          _ => {}
        }
      }
    }
  }
  for (index, rule) in value.window_rules.iter().enumerate() {
    for other in &value.window_rules[index + 1..] {
      if rule.match_window == other.match_window
        && rule.commands != other.commands
      {
        tracing::warn!("Multiple different rules have the same matcher; they execute in configuration order.");
      }
    }
  }
  Ok(())
}

/// Warns about unknown mapping fields while preserving forward
/// compatibility.
fn warn_unknown_fields(
  supplied: &serde_yaml::Value,
  known: &serde_yaml::Value,
  path: &str,
) {
  // Process names are user-defined dictionary keys, not config fields.
  if path == "general.hide_method_overrides." {
    return;
  }
  fn snake(value: &str) -> String {
    value
      .chars()
      .flat_map(|c| {
        if c.is_uppercase() {
          vec!['_', c.to_ascii_lowercase()]
        } else {
          vec![c]
        }
      })
      .collect()
  }
  match (supplied, known) {
    (
      serde_yaml::Value::Mapping(input),
      serde_yaml::Value::Mapping(schema),
    ) => {
      for (key, value) in input {
        let Some(key) = key.as_str() else { continue };
        let nested = format!("{path}{key}.");
        if let Some((_, expected)) = schema
          .iter()
          .find(|(k, _)| k.as_str().is_some_and(|k| snake(k) == key))
        {
          warn_unknown_fields(value, expected, &nested);
        } else {
          tracing::warn!("Unknown configuration field: {path}{key}");
        }
      }
    }
    (
      serde_yaml::Value::Sequence(input),
      serde_yaml::Value::Sequence(schema),
    ) => {
      for (index, value) in input.iter().enumerate() {
        if let Some(expected) = schema.get(index) {
          warn_unknown_fields(value, expected, path);
        }
      }
    }
    _ => {}
  }
}
