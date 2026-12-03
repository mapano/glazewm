param(
  [Parameter(Mandatory)][ValidateSet('DelayedAdmission', 'GameDesktop', 'WatcherRecovery')][string]$Scenario,
  [Parameter(Mandatory)][string]$CliPath,
  [string]$ReportRoot = (Join-Path $PSScriptRoot '../../out/wm-session-tests'),
  [switch]$IsolatedSession,
  [switch]$PrepareOnly
)

$ErrorActionPreference = 'Stop'
$directory = [IO.Path]::GetFullPath((Join-Path $ReportRoot ($Scenario + '-' + [guid]::NewGuid().ToString('N'))))
[void][IO.Directory]::CreateDirectory($directory)
$reportPath = Join-Path $directory 'result.json'
$configPath = Join-Path $directory 'config.yaml'
$layoutPath = Join-Path $directory 'config.layout.json'
$wmLog = Join-Path $directory 'wm.stdout.log'
$ipcPort = 6123
$gameName = 'GlazeWM Fixture Games'
$wm = $fixture = $watcher = $null
$result = [ordered]@{
  scenario = $Scenario
  startedUtc = [DateTime]::UtcNow.ToString('o')
  mode = $(if ($PrepareOnly) { 'prepare' } else { 'native' })
  passed = $false
  checks = [ordered]@{}
  error = $null
  cleanupErrors = @()
}

function Wait-For([string]$Description, [scriptblock]$Check, [int]$Seconds = 20) {
  $timer = [Diagnostics.Stopwatch]::StartNew()
  do {
    $value = & $Check
    if ($value) { return $value }
    Start-Sleep -Milliseconds 200
  } while ($timer.Elapsed.TotalSeconds -lt $Seconds)
  throw "Timed out waiting for $Description."
}

function Assert-IsolatedSession {
  if (-not $IsolatedSession) {
    throw 'Use -IsolatedSession in a disposable interactive Windows session.'
  }
  if (-not [Environment]::UserInteractive) {
    throw 'An interactive Windows desktop is required.'
  }
  if (Get-Process -Name glazewm,glazewm-watcher -ErrorAction SilentlyContinue) {
    throw 'An existing GlazeWM or watcher is running. Use a disposable Windows VM.'
  }
  $listeners = [Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetActiveTcpListeners()
  if ($ipcPort -in $listeners.Port) {
    throw "The GlazeWM IPC port $ipcPort is already in use."
  }
}

function Test-FixtureIpc {
  if (-not $wm -or $wm.HasExited) { return $false }
  # Match the listening socket by endpoint and PID without requiring CIM.
  $listener = '^\s*TCP\s+127\.0\.0\.1:' + $ipcPort + '\s+0\.0\.0\.0:0\s+\S+\s+' + $wm.Id + '\s*$'
  return [bool](netstat.exe -ano -p TCP | Select-String -Pattern $listener -Quiet)
}

function Invoke-FixtureCli([string[]]$Arguments) {
  if (-not (Test-FixtureIpc)) { throw 'IPC does not belong to the fixture WM.' }
  $stdout = Join-Path $directory 'cli.stdout.log'
  $stderr = Join-Path $directory 'cli.stderr.log'
  $client = Start-Process -FilePath $cli -ArgumentList $Arguments -PassThru -WindowStyle Hidden -RedirectStandardOutput $stdout -RedirectStandardError $stderr
  try {
    if (-not $client.WaitForExit(5000)) {
      $client.Kill()
      [void]$client.WaitForExit(3000)
      throw "CLI timed out: $($Arguments -join ' ')."
    }
    if ($client.ExitCode -ne 0) {
      throw "CLI exited with $($client.ExitCode): $(Get-Content -LiteralPath $stderr -Raw)"
    }
    return Get-Content -LiteralPath $stdout -Raw | ConvertFrom-Json -ErrorAction Stop
  } finally {
    $client.Dispose()
  }
}

function Invoke-FixtureCommand([string[]]$Command) {
  $response = Invoke-FixtureCli (@('command') + $Command)
  if (-not $response.success) { throw $response.error }
}

function Get-FixtureState([string]$Query) {
  $response = Invoke-FixtureCli @('query', $Query)
  if (-not $response.success) { throw $response.error }
  return $response.data
}

function Get-FixtureWatcher {
  if (-not $wm -or -not (Test-Path -LiteralPath $wmLog)) { return }
  $entry = Select-String -LiteralPath $wmLog -Pattern 'GlazeWM watcher started \(PID (\d+)\)' | Select-Object -First 1
  if (-not $entry) { return }
  $child = Get-Process -Id ([int]$entry.Matches[0].Groups[1].Value) -ErrorAction SilentlyContinue
  if ($child -and $child.Path -ieq $watcherPath -and $child.StartTime -ge $wm.StartTime) {
    [void]$child.Handle
    $child
  }
}

function Stop-FixtureProcess([Diagnostics.Process]$Process, [int]$GraceMs) {
  if ($Process -and -not $Process.WaitForExit($GraceMs)) {
    $Process.Kill()
    if (-not $Process.WaitForExit(3000)) { throw "Fixture process $($Process.Id) did not exit." }
    throw "Fixture process $($Process.Id) required forced cleanup."
  }
}

function Write-FixtureConfig([string]$ProcessName) {
  $gameEnabled = ($Scenario -eq 'GameDesktop').ToString().ToLowerInvariant()
  $target = if ($Scenario -eq 'DelayedAdmission') { '2' } else { '1' }
  $command = if ($Scenario -eq 'GameDesktop') { 'set-floating --centered' } else { "move --workspace $target" }
  $config = @"
general:
  remember_window_layout: false
  hide_method: hide
  game_desktop:
    enabled: $gameEnabled
    name: '$gameName'
    game_processes: ['$ProcessName']
workspaces:
  - name: '1'
    bind_to_monitor: 0
    keep_alive: true
  - name: '2'
    bind_to_monitor: 0
    keep_alive: true
window_rules:
  - commands: ['ignore']
    match:
      - window_process: { not_equals: '$ProcessName' }
  - commands: ['$command']
    on: ['manage']
    match:
      - window_process: { equals: '$ProcessName' }
"@
  [IO.File]::WriteAllText($configPath, $config)
}

function Start-FixtureWm {
  $previousLogDir = $env:GLAZEWM_LOG_DIR
  try {
    $env:GLAZEWM_LOG_DIR = $directory
    $options = @{
      FilePath = $wmPath
      ArgumentList = @('start', '--config', ('"{0}"' -f $configPath))
      PassThru = $true
      WindowStyle = 'Hidden'
      RedirectStandardOutput = $wmLog
      RedirectStandardError = (Join-Path $directory 'wm.stderr.log')
    }
    Start-Process @options
  } finally {
    $env:GLAZEWM_LOG_DIR = $previousLogDir
  }
}

function Start-FixtureWindow {
  Start-Process -FilePath $fixturePath -ArgumentList ('"{0}"' -f $directory) -PassThru -WindowStyle Hidden
}

function Get-FixtureWindowHandle {
  Wait-For 'fixture window' {
    if ($fixture.HasExited) { throw 'The fixture process exited before creating its window.' }
    $handlePath = Join-Path $directory 'handle.txt'
    if (Test-Path -LiteralPath $handlePath) {
      $handleValue = 0L
      if ([long]::TryParse((Get-Content -LiteralPath $handlePath -Raw), [ref]$handleValue) -and
          [GlazeWMFixtureWindow]::Owner([IntPtr]$handleValue) -eq $fixture.Id) { $handleValue }
    }
  }
}

function Send-FixtureSignal([string]$Signal) {
  [IO.File]::WriteAllText((Join-Path $directory $Signal), '')
}

function Test-TreeHandle($Container, [long]$Handle) {
  if ($Container.handle -eq $Handle) { return $true }
  foreach ($child in $Container.children) {
    if (Test-TreeHandle $child $Handle) { return $true }
  }
  return $false
}

try {
  if ([Environment]::OSVersion.Platform -ne 'Win32NT') { throw 'The window fixture requires Windows.' }
  if (-not $PrepareOnly) { Assert-IsolatedSession }

  $cli = (Get-Item -LiteralPath $CliPath).FullName
  $binDirectory = Split-Path -Parent $cli
  $wmPath = Join-Path $binDirectory 'glazewm.exe'
  $watcherPath = Join-Path $binDirectory 'glazewm-watcher.exe'
  foreach ($binary in $cli, $wmPath, $watcherPath) {
    if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) {
      throw "Missing built binary: $binary. Run cargo build --workspace --locked."
    }
  }

  $fixtureName = 'GlazeWm' + $Scenario + 'Fixture'
  $fixturePath = Join-Path $directory ($fixtureName + '.exe')
  $source = if ($Scenario -eq 'DelayedAdmission') { 'DelayedAdmissionFixture.cs' } else { 'GameDesktopFixture.cs' }
  $compiler = Join-Path $env:WINDIR 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'
  $compileOutput = & $compiler /nologo /target:winexe /reference:System.Windows.Forms.dll /reference:System.Drawing.dll "/out:$fixturePath" (Join-Path $PSScriptRoot $source)
  if ($LASTEXITCODE -ne 0) { throw "Fixture compilation failed: $compileOutput" }
  Write-FixtureConfig $fixtureName
  $result.checks.prepared = $true

  if ($PrepareOnly) {
    $result.passed = $true
    return
  }

  Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class GlazeWMFixtureWindow {
  [DllImport("user32.dll")]
  public static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll")]
  private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint process);
  public static uint Owner(IntPtr hwnd) {
    uint process;
    GetWindowThreadProcessId(hwnd, out process);
    return process;
  }
}
'@

  if ($Scenario -eq 'WatcherRecovery') {
    # The watcher snapshots windows after WM population.
    $fixture = Start-FixtureWindow
    $handle = Get-FixtureWindowHandle
  }

  $wm = Start-FixtureWm
  [void](Wait-For 'the fixture WM listener' {
    if ($wm.HasExited) { throw "Fixture WM exited with $($wm.ExitCode)." }
    Test-FixtureIpc
  })
  $reportedLayoutPath = (Get-FixtureState 'layout-status').layoutStatus.savePath
  if ($reportedLayoutPath -ine $layoutPath) { throw 'WM did not load the fixture profile.' }
  $result.checks.usesFixtureProfile = $true
  $watcher = Wait-For 'the watcher started by the fixture WM' { Get-FixtureWatcher }

  if ($Scenario -ne 'WatcherRecovery') {
    $fixture = Start-FixtureWindow
    $handle = Get-FixtureWindowHandle
  }
  $result.handle = $handle

  switch ($Scenario) {
    'DelayedAdmission' {
      # Keep the original tool window through at least one cleanup cycle.
      $timer = [Diagnostics.Stopwatch]::StartNew()
      do {
        if ($handle -in (Get-FixtureState 'windows').windows.handle) {
          throw 'The tool window was managed before becoming eligible.'
        }
        Start-Sleep -Milliseconds 250
      } while ($timer.Elapsed.TotalSeconds -lt 6)
      $result.checks.initiallyExcluded = $true
      Send-FixtureSignal 'admit'
      [void](Wait-For 'recovery of the eligible window' {
        $handle -in (Get-FixtureState 'windows').windows.handle
      })
      if ([long](Get-Content -LiteralPath (Join-Path $directory 'eligible.txt')) -ne $handle) {
        throw 'The fixture did not retain the original HWND.'
      }
      $workspace = @((Get-FixtureState 'workspaces').workspaces | Where-Object { Test-TreeHandle $_ $handle })
      if ($workspace.Count -ne 1 -or $workspace[0].name -ne '2') {
        throw 'The recovered window was not assigned to workspace 2.'
      }
      $result.checks.sameHandleOnAssignedWorkspace = $true
    }
    'GameDesktop' {
      $initial = (Get-FixtureState 'game-desktop').gameDesktop
      if (-not $initial.enabled -or $initial.suspended -or -not $initial.returnDesktopId) {
        throw 'Start from a work desktop in an interactive Windows session.'
      }
      [void](Wait-For 'management of the windowed fixture' {
        $handle -in (Get-FixtureState 'windows').windows.handle
      })
      $result.checks.windowedManaged = $true
      Send-FixtureSignal 'fullscreen'
      $routed = Wait-For 'fullscreen routing to the games desktop' {
        $state = (Get-FixtureState 'game-desktop').gameDesktop
        if ($state.onGamesDesktop -and $handle -in $state.windows) { $state }
      }
      if (-not $routed.suspended -or -not $routed.desktopId -or $routed.desktopId -eq $initial.returnDesktopId -or
          $handle -in (Get-FixtureState 'windows').windows.handle) {
        throw 'The fixture was not isolated from the work layout.'
      }
      $blocked = Invoke-FixtureCli @('command', 'wm-redraw')
      if ($blocked.success) { throw 'WM redraw was accepted on the games desktop.' }
      $result.checks.isolatedOnGames = $true
      Invoke-FixtureCommand @('wm-toggle-game-desktop')
      [void](Wait-For 'return to the original work desktop' {
        $state = (Get-FixtureState 'game-desktop').gameDesktop
        -not $state.suspended -and $state.returnDesktopId -eq $initial.returnDesktopId
      })
      Invoke-FixtureCommand @('wm-toggle-game-desktop')
      [void](Wait-For 'reuse of the same games desktop' {
        $state = (Get-FixtureState 'game-desktop').gameDesktop
        $state.onGamesDesktop -and $state.desktopId -eq $routed.desktopId
      })
      Send-FixtureSignal 'close'
      [void](Wait-For 'automatic return after the last game closes' {
        $state = (Get-FixtureState 'game-desktop').gameDesktop
        $fixture.HasExited -and -not $state.suspended -and $state.windows.Count -eq 0
      })
      $result.checks.returnedAndReusedDesktop = $true
      if (Test-Path -LiteralPath $layoutPath) { throw 'Layout history was written despite being disabled.' }
      $result.checks.layoutMemoryDisabled = $true
    }
    'WatcherRecovery' {
      [void](Wait-For 'the watcher initial recovery snapshot' {
        if ($watcher.HasExited) { throw "Fixture watcher exited with $($watcher.ExitCode)." }
        [bool](Select-String -LiteralPath $wmLog -SimpleMatch 'Watcher recovery snapshot ready' -Quiet)
      })
      if ($handle -notin (Get-FixtureState 'windows').windows.handle -or
          -not [GlazeWMFixtureWindow]::IsWindowVisible([IntPtr]$handle)) {
        throw 'The watcher fixture was not visible and managed at startup.'
      }
      Invoke-FixtureCommand @('focus', '--workspace', '2')
      [void](Wait-For 'the fixture hidden on the other workspace' {
        -not [GlazeWMFixtureWindow]::IsWindowVisible([IntPtr]$handle) -and
          $handle -in (Get-FixtureState 'windows').windows.handle
      })
      $result.checks.hiddenBeforeCrash = $true
      # Only stop the process this run launched.
      $wm.Kill()
      if (-not $wm.WaitForExit(5000)) { throw 'Failed to stop the fixture WM.' }
      [void](Wait-For 'the watcher restoring the same window' {
        [GlazeWMFixtureWindow]::Owner([IntPtr]$handle) -eq $fixture.Id -and
          [GlazeWMFixtureWindow]::IsWindowVisible([IntPtr]$handle)
      })
      if (-not $watcher.WaitForExit(5000) -or $watcher.ExitCode -ne 0) {
        throw 'The watcher did not exit successfully after recovery.'
      }
      $result.checks.recoveredSameHandle = $true
    }
  }

  $result.passed = $true
} catch {
  $result.error = $_.Exception.Message
  throw
} finally {
  try {
    if ($fixture -and -not $fixture.HasExited) { Send-FixtureSignal 'close' }
  } catch { $result.cleanupErrors += $_.Exception.Message }
  try { Stop-FixtureProcess $fixture 3000 } catch { $result.cleanupErrors += $_.Exception.Message }

  try {
    if ($wm -and -not $watcher) { $watcher = Get-FixtureWatcher }
    if ($wm -and -not $wm.HasExited) {
      if (Test-FixtureIpc) {
        try { Invoke-FixtureCommand @('wm-exit') } catch {
          # A graceful shutdown may close the socket before the reply.
          if (-not $wm.WaitForExit(6000)) { throw }
        }
      }
    }
  } catch { $result.cleanupErrors += $_.Exception.Message }

  try { Stop-FixtureProcess $wm 6000 } catch { $result.cleanupErrors += $_.Exception.Message }
  try { Stop-FixtureProcess $watcher 6000 } catch { $result.cleanupErrors += $_.Exception.Message }

  if ($result.cleanupErrors.Count) { $result.passed = $false }
  $result.finishedUtc = [DateTime]::UtcNow.ToString('o')
  $result | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $reportPath -Encoding utf8
  Write-Output $reportPath
}
if ($result.cleanupErrors.Count) {
  throw "Fixture cleanup failed. See $reportPath."
}
