/// Retains the legacy spelling for simple arguments and quotes values
/// that would otherwise be split by the text protocol.
#[must_use]
pub fn encode_ipc_args(args: &[String]) -> String {
  let words: Vec<_> = args.iter().map(String::as_str).collect();
  let shell = shell_command_index(&words, true);
  let mut result = String::new();
  for (index, word) in words.iter().enumerate() {
    if index != 0 {
      result.push(' ');
    }
    // ShellExec also accepts an explicitly composed Windows command line.
    // Existing callers supply its own quotes as part of the argument.
    if shell.is_some_and(|shell| index > shell) && word.contains('"') {
      result.push_str(word);
    } else {
      quote(&mut result, word);
    }
  }
  result
}

pub(crate) fn decode(text: &str, top_level: bool) -> Vec<String> {
  let plain: Vec<_> = text.split_whitespace().collect();
  if let Some(shell) = shell_command_index(&plain, top_level) {
    let mut end = shell + 1;
    if plain.get(end) == Some(&"--hide-window") {
      end += 1;
    }
    if plain.get(end) == Some(&"--") {
      end += 1;
    }
    if plain.get(end).is_some_and(|word| !word.starts_with('-')) {
      let tail = plain[..end]
        .iter()
        .fold(text, |text, part| &text.trim_start()[part.len()..]);
      let mut args: Vec<_> =
        plain[..end].iter().map(ToString::to_string).collect();
      let payload = tail.trim();
      if plain[end..].join(" ") == payload {
        args.extend(plain[end..].iter().map(ToString::to_string));
      } else {
        args.push(payload.to_owned());
      }
      return args;
    }
    // Leave help and invalid flags to the existing Clap parser.
    return plain.into_iter().map(ToOwned::to_owned).collect();
  }
  split_quoted(text).unwrap_or_else(|| {
    // Retain legacy support for names with a literal unmatched quote.
    plain.into_iter().map(ToOwned::to_owned).collect()
  })
}

fn shell_command_index(args: &[&str], top_level: bool) -> Option<usize> {
  let mut index = 0;
  if top_level {
    if !matches!(args.first(), Some(&("command" | "c"))) {
      return None;
    }
    index = match args.get(1) {
      Some(&"--id") => 3,
      Some(arg) if arg.starts_with("--id=") => 2,
      _ => 1,
    };
  }
  (args.get(index) == Some(&"shell-exec")).then_some(index)
}

fn quote(output: &mut String, word: &str) {
  if !word.is_empty()
    && !word.chars().any(|c| c.is_whitespace() || c == '"')
    && !word.starts_with('\'')
    && !word.contains("='")
  {
    output.push_str(word);
    return;
  }
  output.push('"');
  let mut slashes = 0;
  for part in word.chars() {
    if part == '\\' {
      slashes += 1;
    } else {
      output.extend(std::iter::repeat_n('\\', slashes));
      if part == '"' {
        output.extend(std::iter::repeat_n('\\', slashes + 1));
      }
      output.push(part);
      slashes = 0;
    }
  }
  output.extend(std::iter::repeat_n('\\', slashes * 2));
  output.push('"');
}

fn split_quoted(text: &str) -> Option<Vec<String>> {
  let mut chars = text.chars().peekable();
  let mut args = Vec::new();
  while chars.peek().is_some() {
    while chars.next_if(|c| c.is_whitespace()).is_some() {}
    if chars.peek().is_none() {
      break;
    }
    let mut word = String::new();
    let mut delimiter = None;
    while let Some(c) = chars.next() {
      match (delimiter, c) {
        (None, c) if c.is_whitespace() => break,
        (None, c @ ('"' | '\''))
          if word.is_empty() || word.ends_with('=') =>
        {
          delimiter = Some(c);
        }
        (Some(end), c) if end == c => delimiter = None,
        (Some('"'), '\\') => {
          let mut count = 1;
          while chars.next_if_eq(&'\\').is_some() {
            count += 1;
          }
          if chars.next_if_eq(&'"').is_some() {
            word.extend(std::iter::repeat_n('\\', count / 2));
            if count % 2 == 0 {
              delimiter = None;
            } else {
              word.push('"');
            }
          } else {
            word.extend(std::iter::repeat_n('\\', count));
          }
        }
        _ => word.push(c),
      }
    }
    if delimiter.is_some() {
      return None;
    }
    args.push(word);
  }
  Some(args)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ipc_argument_encoding_preserves_empty_values_spaces_quotes_and_slashes(
  ) {
    let args = [
      "command",
      "focus",
      "--workspace",
      "",
      "Dwa  słowa",
      r#"C:\path with spaces\"#,
      r#"quote "inside""#,
      "O'Brien",
      "'leading",
      "--a='x",
    ]
    .map(str::to_owned);
    assert_eq!(decode(&encode_ipc_args(&args), true), args);
    assert_eq!(
      encode_ipc_args(&["q".into(), "windows".into()]),
      "q windows"
    );
  }

  #[test]
  fn legacy_alias_and_quoted_flag_value_share_the_same_text_protocol() {
    let text = r#"c move --workspace="Praca  domowa""#;
    assert!(matches!(crate::AppCommand::parse_ipc(text).unwrap(),
      crate::AppCommand::Command { command: crate::InvokeCommand::Move(args), .. }
        if args.workspace.as_deref() == Some("Praca  domowa")));
    assert_eq!(
      decode("c move --workspace O'Brien", true).last().unwrap(),
      "O'Brien"
    );
    assert_eq!(
      decode("command focus --workspace='Program Files'", true)
        .last()
        .unwrap(),
      "--workspace=Program Files"
    );
  }

  #[test]
  fn shell_payload_keeps_windows_quoting_and_internal_whitespace() {
    let payload = r#""C:\Program Files\demo.exe" --label "two  words""#;
    for (text, top_level) in [
      (format!("c --id=00000000-0000-0000-0000-000000000001 shell-exec --hide-window {payload}"), true),
      (format!("shell-exec --hide-window {payload}"), false),
    ] {
      assert_eq!(decode(&text, top_level).last().unwrap(), payload);
    }
    let args = [
      "command",
      "shell-exec",
      r"C:\Program Files\demo.exe",
      "--label",
      "two  words",
    ]
    .map(str::to_owned);
    assert_eq!(
      decode(&encode_ipc_args(&args), true).last().unwrap(),
      payload
    );
  }
}
