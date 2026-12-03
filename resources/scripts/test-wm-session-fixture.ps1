param(
  [Parameter(Mandatory)][string]$CliPath
)

$ErrorActionPreference = 'Stop'
$runner = Join-Path $PSScriptRoot 'verify-wm-session.ps1'
$root = Join-Path $PSScriptRoot ('../../out/wm-session-tests/self-test-' + [guid]::NewGuid().ToString('N'))
$root = [IO.Path]::GetFullPath($root)

foreach ($scenario in 'DelayedAdmission', 'GameDesktop', 'WatcherRecovery') {
  $reportPath = & $runner -Scenario $scenario -CliPath $CliPath -ReportRoot $root -PrepareOnly
  $report = Get-Content -LiteralPath $reportPath -Raw | ConvertFrom-Json
  $directory = Split-Path -Parent $reportPath
  $name = 'GlazeWm' + $scenario + 'Fixture'
  $config = Get-Content -LiteralPath (Join-Path $directory 'config.yaml') -Raw
  if (-not $report.passed -or $report.mode -ne 'prepare' -or $report.scenario -ne $scenario -or
      -not $report.checks.prepared -or -not $report.finishedUtc) {
    throw "Preparation did not succeed for $scenario."
  }
  if (-not (Test-Path -LiteralPath (Join-Path $directory "$name.exe") -PathType Leaf) -or
      (Test-Path -LiteralPath (Join-Path $directory 'wm.stdout.log'))) {
    throw "Unexpected fixture files for $scenario."
  }
  $gameEnabled = ($scenario -eq 'GameDesktop').ToString().ToLowerInvariant()
  if (-not $config.Contains("enabled: $gameEnabled") -or
      -not $config.Contains("not_equals: '$name'") -or
      -not $config.Contains('remember_window_layout: false')) {
    throw "Fixture configuration was not isolated for $scenario."
  }
}

function Assert-FailedRun([string]$OutputDirectory, [string]$ExpectedError, [hashtable]$Arguments) {
  $failed = $false
  try {
    $null = & $runner -Scenario DelayedAdmission -ReportRoot $OutputDirectory @Arguments
  } catch {
    $failed = $true
  }
  $reportFile = @(Get-ChildItem -LiteralPath $OutputDirectory -Filter result.json -File -Recurse)
  if (-not $failed -or $reportFile.Count -ne 1) { throw 'Expected a failing run with one report.' }
  $report = Get-Content -LiteralPath $reportFile[0].FullName -Raw | ConvertFrom-Json
  if ($report.passed -or -not $report.finishedUtc -or $report.error -notlike "*$ExpectedError*" -or
      (Test-Path -LiteralPath (Join-Path $reportFile[0].DirectoryName 'wm.stdout.log'))) {
    throw "Unexpected failure report. Expected: $ExpectedError"
  }
}

Assert-FailedRun (Join-Path $root 'refused') '-IsolatedSession' @{ CliPath = $CliPath }
Assert-FailedRun (Join-Path $root 'missing-binary') 'missing-glazewm-cli.exe' @{
  CliPath = (Join-Path $root 'missing-glazewm-cli.exe')
  PrepareOnly = $true
}
if (Get-Process -Name glazewm,glazewm-watcher -ErrorAction SilentlyContinue) {
  Assert-FailedRun (Join-Path $root 'with-existing-wm') 'existing GlazeWM or watcher' @{
    CliPath = $CliPath
    IsolatedSession = $true
  }
}

Write-Output "PASS: three preparations and refusal reports. Evidence: $root"
