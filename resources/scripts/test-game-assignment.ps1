param([string]$CliPath = 'glazewm.exe')

$ErrorActionPreference = 'Stop'
$scriptPath = Join-Path $PSScriptRoot 'assign-focused-window.ps1'
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($scriptPath, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw ($errors | Out-String) }
# Load functions only: no dialog, native calls or live config writes.
$ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] }, $false) |
  ForEach-Object { Invoke-Expression $_.Extent.Text }
$fixtureDirectory = Join-Path ([IO.Path]::GetTempPath()) ('glazewm-assignment-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($fixtureDirectory)
$configPath = Join-Path $fixtureDirectory 'config.yaml'
try {
  $fixture = @'
general:
  game_desktop:
    enabled: true
    name: 'Gry'
    work_desktop: '00000000-0000-0000-0000-000000000001'
    game_directories: ['C:\TestGames']
  remember_window_layout: false
workspaces:
  - name: '1'
window_rules: []
'@
  [IO.File]::WriteAllText($configPath, $fixture)
  if (Test-GameAssignment 'custom game') { throw 'Unexpected initial game override.' }
  Update-GameAssignment 'custom game' $true
  Update-GameAssignment 'CUSTOM GAME.exe' $true
  if ((Get-GameAssignments).Processes.Count -ne 1) { throw 'Duplicate override after saving again.' }
  if (-not (Test-GameAssignment 'Custom Game.EXE')) { throw 'Assignment was not persisted.' }
  $special = 'Another "game" with ''quote'' and \backslash' + [char]0x142
  Update-GameAssignment $special $true
  if (-not (Test-GameAssignment $special)) { throw 'Application name did not round-trip.' }
  Update-GameAssignment 'custom game' $false
  if (Test-GameAssignment 'custom game') { throw 'Override was not removed.' }
  if (-not (Test-GameAssignment $special)) { throw 'Removing an override changed another app.' }
  Update-GameAssignment $special $false
  if ((Get-GameAssignments).Processes.Count) { throw 'Final list must be empty.' }
  $actual = Get-Content $configPath -Raw -Encoding UTF8
  if (($actual -replace '(?m)^    game_processes:.*\r?\n', '').TrimEnd() -cne $fixture.TrimEnd()) {
    throw 'Unrelated settings changed.'
  }
  $blockFixture = $fixture.Replace("    name: 'Gry'", "    name: 'Gry'`n    game_processes:`n      - 'A game'`n      - 'B''s game'")
  [IO.File]::WriteAllText($configPath, $blockFixture)
  Update-GameAssignment 'A game.exe' $false
  if ((Test-GameAssignment 'A game') -or -not (Test-GameAssignment "B's game")) {
    throw 'Multiline YAML list was not preserved.'
  }
  $flowFixture = $fixture.Replace("    name: 'Gry'", "    name: 'Gry'`n    game_processes: [unquoted, 'a game'] # keep")
  [IO.File]::WriteAllText($configPath, $flowFixture)
  Update-GameAssignment 'unquoted' $false
  if ((Test-GameAssignment 'unquoted') -or -not (Test-GameAssignment 'a game')) { throw 'YAML flow list was not preserved.' }
  if (-not ([IO.File]::ReadAllText($configPath).Contains('# keep'))) { throw 'Unrelated comment disappeared.' }

  $legacy = "workspaces:`n  - name: '1'`n"
  [IO.File]::WriteAllText($configPath, $legacy)
  Update-GameAssignment 'Missing' $false
  if ([IO.File]::ReadAllText($configPath) -cne $legacy) { throw 'Removing an absent assignment modified a legacy config.' }
  Update-GameAssignment 'Legacy game' $true
  if (-not (Test-GameAssignment 'Legacy game')) { throw 'Missing game section was not created.' }

  $assignable = "general:`n  game_desktop: {game_processes: [App, Other]}`nworkspaces:`n  - name: '1'`nwindow_rules:`n  # BEGIN USER WINDOW ASSIGNMENTS`n  # END USER WINDOW ASSIGNMENTS`n"
  $assignable = $assignable.Replace("  # BEGIN", "  - commands: [set-tiling]`n    match: [{window_process: {equals: Base}}]`n  # BEGIN")
  [IO.File]::WriteAllText($configPath, $assignable)
  $failed = $false
  try { Update-Assignment -ProcessName App -ClassName Test -WorkspaceName missing -IgnoreTiling $false -SetFloating $false } catch { $failed = $true }
  if (-not $failed -or [IO.File]::ReadAllText($configPath) -cne $assignable) { throw 'Invalid workspace edit changed the file or removed the game assignment.' }
  Update-Assignment -ProcessName App -ClassName Test -WorkspaceName '1' -IgnoreTiling $false -SetFloating $false
  if ((Test-GameAssignment 'App') -or -not (Test-GameAssignment 'Other')) { throw 'Workspace edit did not remove only its game override.' }
  if (-not ([IO.File]::ReadAllText($configPath).Contains('move --workspace 1'))) { throw 'Workspace rule missing after atomic update.' }
  Write-Output 'PASS: older configurations, YAML flow and block lists, quoting, atomic assignment and invalid edits.'
} finally {
  Get-ChildItem -LiteralPath $fixtureDirectory -File | Remove-Item
  Remove-Item -LiteralPath $fixtureDirectory
}
