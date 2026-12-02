use std::{collections::HashMap, env, fs, path::PathBuf};

use anyhow::{Context, Result};
use wm_common::{
  InvokeCommand, KeybindingConfig, MatchType, ParsedConfig,
  WindowMatchConfig, WindowRuleConfig, WindowRuleEvent, WorkspaceConfig,
};

use crate::{
  models::{Monitor, NativeWindowProperties, WindowContainer, Workspace},
  traits::{CommonGetters, WindowGetters},
};

/// Resource string for the sample config file.
const SAMPLE_CONFIG: &str =
  include_str!("../../../resources/assets/sample-config.yaml");

#[derive(Clone, Debug)]
pub struct UserConfig {
  data: crate::shared::Shared<UserConfigData>,
}

impl std::ops::Deref for UserConfig {
  type Target = UserConfigData;
  fn deref(&self) -> &Self::Target {
    &self.data
  }
}
impl std::ops::DerefMut for UserConfig {
  fn deref_mut(&mut self) -> &mut Self::Target {
    &mut self.data
  }
}

#[derive(Clone, Debug)]
pub struct UserConfigData {
  /// Path to the user config file.
  pub path: PathBuf,

  /// Parsed user config value.
  pub value: ParsedConfig,

  /// Unparsed user config string.
  pub value_str: String,

  /// Hashmap of window rule event types (e.g. `WindowRuleEvent::Manage`)
  /// and the corresponding window rules of that type.
  window_rules_by_event: HashMap<WindowRuleEvent, Vec<WindowRuleConfig>>,
}

impl UserConfig {
  /// Resolves a per-process hiding override for a managed window.
  pub fn hide_method_for(
    &self,
    window: &WindowContainer,
  ) -> wm_common::HideMethod {
    self
      .value
      .general
      .hide_method_for_process(&window.native_properties().process_name)
  }
  /// Constructs a test configuration without reading or creating any
  /// files.
  #[cfg(test)]
  pub fn for_tests(value: ParsedConfig) -> Self {
    Self {
      data: UserConfigData {
        path: PathBuf::from("layout-test.yaml"),
        value_str: String::new(),
        window_rules_by_event: Self::window_rules_by_event(&value),
        value,
      }
      .into(),
    }
  }
  /// Creates an instance of `UserConfig`. Reads and validates the user
  /// config from the given path.
  ///
  /// Creates a new config file from sample if it doesn't exist.
  pub fn new(config_path: Option<PathBuf>) -> anyhow::Result<Self> {
    let default_config_path = home::home_dir()
      .context("Unable to get home directory.")?
      .join(".glzr/glazewm/config.yaml");

    let config_path = config_path
      .or_else(|| env::var("GLAZEWM_CONFIG_PATH").ok().map(PathBuf::from))
      .unwrap_or(default_config_path);

    let (config_value, config_str) = Self::read(&config_path)?;

    let window_rules_by_event = Self::window_rules_by_event(&config_value);

    Ok(Self {
      data: UserConfigData {
        path: config_path,
        value: config_value,
        value_str: config_str,
        window_rules_by_event,
      }
      .into(),
    })
  }

  /// Reads and validates the user config from the given path.
  ///
  /// Creates a new config file from sample if it doesn't exist.
  fn read(
    config_path: &PathBuf,
  ) -> anyhow::Result<(ParsedConfig, String)> {
    if !config_path.exists() {
      Self::create_sample(config_path)?;
    }

    let config_str = fs::read_to_string(config_path)
      .context("Unable to read config file.")?;

    // TODO: Improve error formatting of serde_yaml errors. Something
    // similar to https://github.com/AlexanderThaller/format_serde_error
    let config_value: ParsedConfig = serde_yaml::from_str(&config_str)?;
    Self::validate_value(&config_value)?;
    let supplied: serde_yaml::Value = serde_yaml::from_str(&config_str)?;
    let known = serde_yaml::to_value(&config_value)?;
    Self::warn_unknown_fields(&supplied, &known, "");

    Ok((config_value, config_str))
  }

  /// Validates references before atomically replacing the active
  /// configuration.
  fn validate_value(value: &ParsedConfig) -> anyhow::Result<()> {
    if let Some(id) = &value.general.game_desktop.work_desktop {
      uuid::Uuid::parse_str(id)
        .context("Invalid game_desktop.work_desktop GUID.")?;
    }
    anyhow::ensure!(
      !value.general.game_desktop.enabled
        || !value.general.game_desktop.name.trim().is_empty(),
      "Game desktop name must not be empty."
    );
    let mut names = std::collections::HashSet::new();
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
            Self::warn_unknown_fields(value, expected, &nested);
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
            Self::warn_unknown_fields(value, expected, path);
          }
        }
      }
      _ => {}
    }
  }

  /// Initializes a new config file from the sample config resource.
  fn create_sample(config_path: &PathBuf) -> Result<()> {
    let parent_dir =
      config_path.parent().context("Invalid config path.")?;

    fs::create_dir_all(parent_dir).with_context(|| {
      format!("Unable to create directory {}.", &config_path.display())
    })?;

    fs::write(config_path, SAMPLE_CONFIG).with_context(|| {
      format!("Unable to write to {}.", config_path.display())
    })?;

    Ok(())
  }

  pub fn reload(&mut self) -> anyhow::Result<()> {
    let (config_value, config_str) = Self::read(&self.path)?;

    self.window_rules_by_event =
      Self::window_rules_by_event(&config_value);
    self.value = config_value;
    self.value_str = config_str;

    Ok(())
  }

  fn default_window_rules(
    config_value: &ParsedConfig,
  ) -> Vec<WindowRuleConfig> {
    let mut window_rules = Vec::new();

    let floating_defaults =
      &config_value.window_behavior.state_defaults.floating;

    // Default float rules.
    window_rules.push(WindowRuleConfig {
      commands: vec![InvokeCommand::SetFloating {
        centered: Some(floating_defaults.centered),
        shown_on_top: Some(floating_defaults.shown_on_top),
        x_pos: None,
        y_pos: None,
        width: None,
        height: None,
      }],
      match_window: vec![
        WindowMatchConfig {
          window_class: Some(MatchType::Equals { equals:
          // W10/W11 system dialog shown when moving and deleting files.
          "OperationStatusWindow".to_string(),
        }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_class: Some(MatchType::Equals { equals:
          // W10/W11 system dialogs (e.g. File Explorer save/open dialog).
          "#32770".to_string(),
        }),
          ..WindowMatchConfig::default()
        },
      ],
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    });

    // Default ignore rules.
    window_rules.push(WindowRuleConfig {
      commands: vec![InvokeCommand::Ignore],
      match_window: vec![
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "SearchApp".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "SearchHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "ShellExperienceHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // W10/11 start menu.
            equals: "StartMenuExperienceHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // W10/11 screen snipping tool.
            equals: "ScreenClippingHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // W11 lock screen.
            equals: "LockApp".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
      ],
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    });

    window_rules
  }

  fn window_rules_by_event(
    config_value: &ParsedConfig,
  ) -> HashMap<WindowRuleEvent, Vec<WindowRuleConfig>> {
    let mut window_rules_by_event = HashMap::new();

    // Combine user-defined window rules with the default ones.
    let default_window_rules = Self::default_window_rules(config_value);
    let all_window_rules = config_value
      .window_rules
      .iter()
      .chain(default_window_rules.iter());

    for window_rule in all_window_rules {
      for event_type in &window_rule.on {
        window_rules_by_event
          .entry(event_type.clone())
          .or_insert_with(Vec::new)
          .push(window_rule.clone());
      }
    }

    window_rules_by_event
  }

  /// Window rules that should be applied to the window when the given
  /// event occurs.
  pub fn pending_window_rules(
    &self,
    window: &WindowContainer,
    event: &WindowRuleEvent,
  ) -> Vec<WindowRuleConfig> {
    let native_properties = window.native_properties();

    let pending_window_rules = self
      .window_rules_by_event
      .get(event)
      .unwrap_or(&Vec::new())
      .iter()
      .filter(|rule| {
        // Skip if window has already ran the rule.
        if window.done_window_rules().contains(rule) {
          return false;
        }

        // Check if the window matches the rule.
        rule.match_window.iter().any(|match_config| {
          Self::matches_window_config(&native_properties, match_config)
        })
      })
      .cloned()
      .collect::<Vec<_>>();

    pending_window_rules
  }

  pub fn initial_workspace_name_for_window(
    &self,
    native_properties: &NativeWindowProperties,
  ) -> Option<String> {
    self
      .window_rules_by_event
      .get(&WindowRuleEvent::Manage)?
      .iter()
      .filter(|rule| {
        rule.match_window.iter().any(|match_config| {
          Self::matches_window_config(native_properties, match_config)
        })
      })
      .find_map(|rule| {
        rule.commands.iter().find_map(|command| match command {
          InvokeCommand::Move(args) => args.workspace.clone(),
          _ => None,
        })
      })
  }

  /// Recognizes exclusion before creating or altering a native window.
  /// Manage rules terminate at `ignore`, so later rules cannot undo it.
  pub fn ignores_on_manage(
    &self,
    native_properties: &NativeWindowProperties,
  ) -> bool {
    self
      .window_rules_by_event
      .get(&WindowRuleEvent::Manage)
      .is_some_and(|rules| {
        rules.iter().any(|rule| {
          rule.commands.contains(&InvokeCommand::Ignore)
            && rule.match_window.iter().any(|matcher| {
              Self::matches_window_config(native_properties, matcher)
            })
        })
      })
  }

  fn matches_window_config(
    native_properties: &NativeWindowProperties,
    match_config: &WindowMatchConfig,
  ) -> bool {
    let window_title = native_properties.title.clone();
    #[cfg(target_os = "windows")]
    let window_class = native_properties.class_name.clone();
    let window_process = native_properties.process_name.clone();

    let is_process_match = match_config
      .window_process
      .as_ref()
      .is_none_or(|match_type| {
        // TODO: Temp fix for matching Zebar on both platforms with
        // the same process name. Consider using lowercase for every
        // `equals` match type.
        if window_process == "Zebar" {
          match_type.is_match("Zebar") || match_type.is_match("zebar")
        } else {
          match_type.is_match(&window_process)
        }
      });

    let is_class_match = {
      #[cfg(target_os = "windows")]
      {
        match_config
          .window_class
          .as_ref()
          .is_none_or(|match_type| match_type.is_match(&window_class))
      }
      #[cfg(not(target_os = "windows"))]
      {
        match_config.window_class.is_none()
      }
    };

    let is_title_match = match_config
      .window_title
      .as_ref()
      .is_none_or(|match_type| match_type.is_match(&window_title));

    is_process_match && is_class_match && is_title_match
  }

  pub fn inactive_workspace_configs(
    &self,
    active_workspaces: &[Workspace],
  ) -> Vec<&WorkspaceConfig> {
    self
      .value
      .workspaces
      .iter()
      .filter(|config| {
        !active_workspaces
          .iter()
          .any(|workspace| workspace.config().name == config.name)
      })
      .collect()
  }

  pub fn workspace_config_for_monitor(
    &self,
    monitor: &Monitor,
    active_workspaces: &[Workspace],
  ) -> Option<&WorkspaceConfig> {
    let inactive_configs =
      self.inactive_workspace_configs(active_workspaces);

    inactive_configs.into_iter().find(|&config| {
      config
        .bind_to_monitor
        .as_ref()
        .is_some_and(|monitor_index| {
          monitor.index() == *monitor_index as usize
        })
    })
  }

  /// Gets the first inactive workspace config, prioritizing configs that
  /// don't have a monitor binding.
  pub fn next_inactive_workspace_config(
    &self,
    active_workspaces: &[Workspace],
  ) -> Option<&WorkspaceConfig> {
    let inactive_configs =
      self.inactive_workspace_configs(active_workspaces);

    inactive_configs
      .iter()
      .find(|config| config.bind_to_monitor.is_none())
      .or(inactive_configs.first())
      .copied()
  }

  pub fn workspace_config_index(
    &self,
    workspace_name: &str,
  ) -> Option<usize> {
    self
      .value
      .workspaces
      .iter()
      .position(|config| config.name == workspace_name)
  }

  pub fn sort_workspaces(&self, workspaces: &mut [Workspace]) {
    workspaces.sort_by_key(|workspace| {
      self.workspace_config_index(&workspace.config().name)
    });
  }

  /// Keybinding configs that should be active for the current binding mode
  /// and pause state.
  ///
  /// When paused, only the configs with `InvokeCommand::WmTogglePause` are
  /// returned so that unpausing remains possible.
  pub fn active_keybinding_configs(
    &self,
    binding_modes: &[wm_common::BindingModeConfig],
    is_paused: bool,
  ) -> impl Iterator<Item = KeybindingConfig> {
    let mut source_configs =
      if let Some(first_mode) = binding_modes.first() {
        &first_mode.keybindings
      } else {
        &self.value.keybindings
      }
      .clone();
    // The global escape hatch remains available inside every binding mode.
    for binding in &self.value.keybindings {
      if binding.commands.contains(&InvokeCommand::WmTogglePause) {
        source_configs.retain(|b| b.bindings != binding.bindings);
        source_configs.push(binding.clone());
      }
    }

    source_configs.into_iter().filter(move |kb| {
      if is_paused {
        kb.commands
          .contains(&wm_common::InvokeCommand::WmTogglePause)
      } else {
        true
      }
    })
  }
}
