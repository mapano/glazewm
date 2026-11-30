use std::process::Command;

#[test]
fn help_lists_query_and_subscription_without_a_running_manager(
) -> anyhow::Result<()> {
  let output = Command::new(env!("CARGO_BIN_EXE_glazewm-cli"))
    .arg("--help")
    .output()?;
  assert!(output.status.success());
  let stdout = String::from_utf8(output.stdout)?;
  assert!(stdout.contains("query"));
  assert!(stdout.contains("sub"));
  Ok(())
}

#[test]
fn invalid_query_fails_during_argument_parsing() -> anyhow::Result<()> {
  let output = Command::new(env!("CARGO_BIN_EXE_glazewm-cli"))
    .args(["query", "invalid-query-for-test"])
    .output()?;
  assert_eq!(output.status.code(), Some(2));
  let stderr = String::from_utf8(output.stderr)?;
  assert!(stderr.contains("invalid-query-for-test"));
  Ok(())
}
