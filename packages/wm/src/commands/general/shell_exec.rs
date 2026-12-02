use std::path::Path;

#[cfg(target_os = "windows")]
use anyhow::Context;
#[cfg(target_os = "macos")]
use shell_util::{CommandOptions, Shell};
#[cfg(target_os = "windows")]
use wm_platform::DispatcherExtWindows;

use crate::wm_state::WmState;

pub fn shell_exec(
  command: &str,
  // LINT: `hide_window` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  hide_window: bool,
  state: &WmState,
) -> anyhow::Result<()> {
  let (program, args) = parse_command(command, state)?;
  tracing::info!(
    "Parsed command program: '{}', args: '{}'.",
    program,
    args
  );

  // NOTE: The standard library's `Command::new` is not used because it
  // launches the program as a subprocess. This prevents cleanup of handles
  // held by our process (e.g. the IPC server port) until the subprocess
  // exits.
  let result = {
    #[cfg(target_os = "macos")]
    {
      Shell::spawn(
        &program,
        args.split_whitespace(),
        &CommandOptions::default(),
      )
    }
    #[cfg(target_os = "windows")]
    {
      let home_dir =
        home::home_dir().context("Unable to get home directory.")?;

      // TODO: Use `Shell::spawn` instead. `ShellExecuteExW` is still used
      // to be able to launch programs from the App Paths registry
      // (`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths`), like
      // `chrome` without it being in $PATH.
      state.dispatcher.shell_execute_ex(
        &program,
        &args,
        &home_dir,
        hide_window,
      )
    }
  };

  result.map_err(|err| {
    anyhow::anyhow!(
      "Shell exec failed for '{command}'. Make sure the program exists and is \
      accessible from your shell. Error: {err}",
    )
  })?;

  Ok(())
}

/// Parses a command string into a program name/path and arguments. This
/// also expands any environment variables found in the command string if
/// they are wrapped in `%` characters. If the command string is a path,
/// a file extension is required.
///
/// This is similar to the `SHEvaluateSystemCommandTemplate` Win32
/// function. It also parses program name/path and arguments, but can't
/// handle `/` as file path delimiters and it errors for certain programs
/// (e.g. `code`).
///
/// Returns a tuple containing the program name/path and arguments.
///
/// # Examples
///
/// ```ignore
/// let (prog, args) = parse_command("code .")?;
/// assert_eq!(prog, "code");
/// assert_eq!(args, ".");
///
/// let (prog, args) = parse_command(
///   r#"C:\Program Files\Git\git-bash --cd=C:\Users\larsb\.glaze-wm"#,
/// )?;
/// assert_eq!(prog, r#"C:\Program Files\Git\git-bash"#);
/// assert_eq!(args, r#"--cd=C:\Users\larsb\.glaze-wm"#);
/// ```
fn parse_command(
  command: &str,
  // LINT: `state` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  state: &WmState,
) -> anyhow::Result<(String, String)> {
  // Expand environment variables in the command string.
  let expanded_command = {
    #[cfg(target_os = "windows")]
    {
      state.dispatcher.expand_env_strings(command)?
    }
    #[cfg(target_os = "macos")]
    {
      // TODO: Expand env variables on macOS.
      command.to_string()
    }
  };

  split_command(&expanded_command)
}

/// Splits an expanded command into the program and its arguments.
fn split_command(command: &str) -> anyhow::Result<(String, String)> {
  let command = command.trim_start();

  // If the command starts with double quotes, then the program name/path
  // is wrapped in double quotes (e.g. `"C:\path\to\app.exe" --flag`).
  if let Some(quoted) = command.strip_prefix('"') {
    let (program, args) = quoted.split_once('"').ok_or_else(|| {
      anyhow::anyhow!(
        "Shell exec failed for '{command}': missing closing quote."
      )
    })?;
    anyhow::ensure!(!program.is_empty(), "Shell exec program is empty.");
    return Ok((program.to_string(), args.trim().to_string()));
  }

  // The first part is the program name if it doesn't contain a slash or
  // backslash.
  let (first, args) = command
    .split_once(char::is_whitespace)
    .unwrap_or((command, ""));
  if !first.is_empty() && !first.contains(&['/', '\\'][..]) {
    return Ok((first.to_owned(), args.trim().to_owned()));
  }

  // Lastly, iterate over the command until a valid file path is found.
  let mut remaining = command;
  for part in command.split_whitespace() {
    remaining = &remaining.trim_start()[part.len()..];
    let path = &command[..command.len() - remaining.len()];
    if Path::new(path).is_file() {
      return Ok((path.to_owned(), remaining.trim().to_owned()));
    }
  }

  anyhow::bail!(
    "Shell exec failed for '{command}': program path is not valid."
  )
}

#[cfg(test)]
mod tests {
  use super::split_command;

  #[test]
  fn quoted_program_preserves_quoted_arguments() -> anyhow::Result<()> {
    for (command, expected_args) in [
      (r#""C:\Program Files\Example\app.exe""#, ""),
      (
        r#""C:\Program Files\Example\app.exe" --label "two words""#,
        r#"--label "two words""#,
      ),
    ] {
      let (program, args) = split_command(command)?;
      assert_eq!(program, r"C:\Program Files\Example\app.exe");
      assert_eq!(args, expected_args);
    }
    Ok(())
  }

  #[test]
  fn incomplete_or_empty_quoted_program_is_rejected() {
    for command in [r#""C:\Program Files\Example\app.exe"#, r#""" --flag"#]
    {
      assert!(split_command(command).is_err());
    }
  }

  #[test]
  fn unquoted_program_keeps_the_quoted_arguments_unchanged(
  ) -> anyhow::Result<()> {
    let args = r#"--label "two  words" --other="""#;
    let (program, parameters) =
      split_command(&format!("demo.exe {args}"))?;
    assert_eq!(program, "demo.exe");
    assert_eq!(parameters, args);
    Ok(())
  }
}
