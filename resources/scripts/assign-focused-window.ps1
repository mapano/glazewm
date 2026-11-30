$ErrorActionPreference = "Stop"

$configPath = Join-Path (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path "config.yaml"
$workspaceOptions = @(
  [pscustomobject]@{ Name = "1"; Label = "1 @ Web" },
  [pscustomobject]@{ Name = "2"; Label = "2 >_ Code" },
  [pscustomobject]@{ Name = "3"; Label = "3 :: Comms" },
  [pscustomobject]@{ Name = "4"; Label = "4 [] Docs" },
  [pscustomobject]@{ Name = "5"; Label = "5 ~ Media" },
  [pscustomobject]@{ Name = "6"; Label = "6 # Games" },
  [pscustomobject]@{ Name = "7"; Label = "7 * Scratch" },
  [pscustomobject]@{ Name = "8"; Label = "8 AI" }
)
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class AssignWindowNativeApi {
  [DllImport("user32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
  public static extern int GetClassName(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);
}
"@

function Escape-YamlDoubleQuoted {
  param([Parameter(Mandatory = $true)][string]$Value)
  return ($Value -replace "\\", "\\" -replace '"', '\"')
}

function Escape-YamlSingleQuoted {
  param([Parameter(Mandatory = $true)][string]$Value)
  return ($Value -replace "'", "''")
}

function Escape-RegexForYamlSingleQuoted {
  param([Parameter(Mandatory = $true)][string]$Value)
  return Escape-YamlSingleQuoted -Value ([regex]::Escape($Value))
}

function Get-StableClassMatcher {
  param([Parameter(Mandatory = $true)][string]$ClassName)

  if ($ClassName -match '^HwndWrapper\[(?<prefix>[^;]+);;[^\]]+\]$') {
    $prefix = Escape-RegexForYamlSingleQuoted -Value $Matches.prefix
    return "window_class: {regex: '^HwndWrapper\[$prefix;;.*\]$'}"
  }

  if ($ClassName -match '^[A-Za-z0-9_.-]+$') {
    return "window_class: {equals: ""$(Escape-YamlDoubleQuoted -Value $ClassName)""}"
  }

  $classRegex = Escape-RegexForYamlSingleQuoted -Value $ClassName
  return "window_class: {regex: '^$classRegex$'}"
}

function Get-NativeWindowClassName {
  param([Parameter(Mandatory = $true)]$Handle)

  if ([int64]$Handle -eq 0) {
    return ""
  }

  $className = [System.Text.StringBuilder]::new(256)
  [void][AssignWindowNativeApi]::GetClassName([IntPtr]$Handle, $className, $className.Capacity)
  return $className.ToString()
}

function Test-ClassMatcherForWindow {
  param(
    [Parameter(Mandatory = $true)][string]$BlockText,
    [Parameter(Mandatory = $true)][string]$ClassName
  )

  $escapedClass = Escape-YamlDoubleQuoted -Value $ClassName
  if ($BlockText -match [regex]::Escape("window_class: {equals: ""$escapedClass""}")) {
    return $true
  }

  $regexMatch = [regex]::Match($BlockText, "window_class: \{regex: (?:""([^""]+)""|'((?:[^']|'')+)')\}")
  if ($regexMatch.Success) {
    if ($regexMatch.Groups[1].Success) {
      $classRegex = $regexMatch.Groups[1].Value -replace '\\\\', '\'
    } else {
      $classRegex = $regexMatch.Groups[2].Value -replace "''", "'"
    }
    try {
      return ($ClassName -match $classRegex)
    } catch {
      return $false
    }
  }

  return $false
}

function Get-ConfigLines {
  $text = Get-Content -Raw -LiteralPath $configPath -Encoding UTF8
  $lineEnding = if ($text.Contains("`r`n")) { "`r`n" } else { "`n" }
  $lines = [System.Collections.Generic.List[string]]::new()
  $lines.AddRange([string[]]([regex]::Split($text, "\r\n|\n|\r")))

  return [pscustomobject]@{
    Lines = $lines
    LineEnding = $lineEnding
  }
}

function Save-ConfigLines {
  param([Parameter(Mandatory = $true)]$Config)

  $updated = ($Config.Lines -join $Config.LineEnding)
  $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
  Copy-Item -LiteralPath $configPath -Destination ($configPath + '.before-assignment-' + (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))
  [System.IO.File]::WriteAllText($configPath, $updated, $utf8NoBom)
}

function Get-GameAssignments {
  $config = Get-ConfigLines
  $start = $config.Lines.IndexOf('  game_desktop:')
  if ($start -lt 0) { throw 'Missing general.game_desktop configuration.' }
  $end = $start + 1
  while ($end -lt $config.Lines.Count -and $config.Lines[$end] -notmatch '^\S|^  \S') { $end++ }
  $field = -1
  $fieldEnd = -1
  $processes = @()
  for ($i = $start + 1; $i -lt $end; $i++) {
    if ($config.Lines[$i] -match '^    game_processes:\s*(.*)$') {
      $field = $i
      $inline = $Matches[1].Trim()
      $fieldEnd = $i + 1
      if ($inline.StartsWith('[')) {
        # Inline values written by this dialog are JSON, also valid YAML.
        $parsed = ConvertFrom-Json -InputObject $inline
        foreach ($entry in $parsed) {
          if ($entry -isnot [string]) { throw 'game_processes must contain application names only.' }
          $processes += [string]$entry
        }
      } elseif ($inline -and -not $inline.StartsWith('#')) {
        throw 'game_processes must be a list of application names.'
      } else {
        while ($fieldEnd -lt $end -and $config.Lines[$fieldEnd] -match '^      -\s+(.+?)\s*$') {
          $entry = $Matches[1]
          if ($entry.StartsWith('"')) { $entry = $entry | ConvertFrom-Json }
          elseif ($entry.StartsWith("'")) { $entry = $entry.Substring(1, $entry.Length - 2).Replace("''", "'") }
          $processes += [string]$entry
          $fieldEnd++
        }
      }
      break
    }
  }
  return [pscustomobject]@{ Config = $config; Start = $start; Field = $field; FieldEnd = $fieldEnd; Processes = @($processes) }
}

function Test-GameAssignment {
  param([string]$ProcessName)
  $normalized = $ProcessName -replace '(?i)\.exe$', ''
  return (@((Get-GameAssignments).Processes | Where-Object { ($_ -replace '(?i)\.exe$', '') -ieq $normalized }).Count -gt 0)
}

function Update-GameAssignment {
  param([string]$ProcessName, [bool]$IsGame)
  $saved = Get-GameAssignments
  $normalized = $ProcessName -replace '(?i)\.exe$', ''
  if ([string]::IsNullOrWhiteSpace($normalized)) { throw 'Missing application name.' }
  $processes = @($saved.Processes | Where-Object { ($_ -replace '(?i)\.exe$', '') -ine $normalized })
  if ($IsGame) { $processes += $normalized }
  $json = ConvertTo-Json -InputObject ([string[]]$processes) -Compress
  $line = "    game_processes: $json"
  if ($saved.Field -ge 0) {
    $saved.Config.Lines.RemoveRange($saved.Field, $saved.FieldEnd - $saved.Field)
    $saved.Config.Lines.Insert($saved.Field, $line)
  } else { $saved.Config.Lines.Insert($saved.Start + 1, $line) }
  Save-ConfigLines -Config $saved.Config
}

function Get-AssignableWindows {
  $response = glazewm.exe query windows | ConvertFrom-Json
  $windows = @($response.data.windows)
  $knownHandles = [System.Collections.Generic.HashSet[int64]]::new()
  foreach ($window in $windows) {
    [void]$knownHandles.Add([int64]$window.handle)
  }

  $glazeWindows = @($windows | ForEach-Object {
    $title = [string]$_.title
    if ($title.Length -gt 70) {
      $title = $title.Substring(0, 67) + "..."
    }

    $focusPrefix = if ($_.hasFocus) { "* " } else { "  " }
    $stateType = [string]$_.state.type
    $isIgnored = ($stateType -match '^ignor')
    $stateSuffix = if ($isIgnored) { "  [ignored layout]" } else { "" }
    [pscustomobject]@{
      Id = [string]$_.id
      Handle = [int64]$_.handle
      HasGlazeId = $true
      ProcessName = [string]$_.processName
      ClassName = [string]$_.className
      Title = [string]$_.title
      HasFocus = [bool]$_.hasFocus
      IsIgnored = $isIgnored
      Label = "$focusPrefix$($_.processName) | $title$stateSuffix"
      Raw = $_
    }
  })

  $nativeWindows = @(Get-Process | Where-Object {
    $_.MainWindowHandle -and
    [int64]$_.MainWindowHandle -ne 0 -and
    -not $knownHandles.Contains([int64]$_.MainWindowHandle)
  } | ForEach-Object {
    $title = [string]$_.MainWindowTitle
    if (-not [string]::IsNullOrWhiteSpace($title)) {
      $shortTitle = $title
      if ($shortTitle.Length -gt 70) {
        $shortTitle = $shortTitle.Substring(0, 67) + "..."
      }

      [pscustomobject]@{
        Id = ""
        Handle = [int64]$_.MainWindowHandle
        HasGlazeId = $false
        ProcessName = [string]$_.ProcessName
        ClassName = Get-NativeWindowClassName -Handle $_.MainWindowHandle
        Title = $title
        HasFocus = $false
        IsIgnored = $true
        Label = "  $($_.ProcessName) | $shortTitle  [ignored/outside GlazeWM]"
        Raw = $_
      }
    }
  })

  return @($glazeWindows + $nativeWindows)
}

function Find-WindowWorkspaceNode {
  param(
    [Parameter(Mandatory = $true)]$Node,
    [Parameter(Mandatory = $true)][string]$WindowId,
    [Parameter(Mandatory = $true)]$Workspace
  )

  if ($null -eq $Node) {
    return $null
  }

  if ($Node.type -eq "window" -and ([string]$Node.id) -eq $WindowId) {
    return $Workspace
  }

  if ($Node.PSObject.Properties.Name -contains "children") {
    foreach ($child in $Node.children) {
      $found = Find-WindowWorkspaceNode -Node $child -WindowId $WindowId -Workspace $Workspace
      if ($null -ne $found) {
        return $found
      }
    }
  }

  return $null
}

function Get-CurrentWorkspaceLabel {
  param(
    [AllowEmptyString()][Parameter(Mandatory = $true)][string]$WindowId,
    [Parameter(Mandatory = $true)]$Options
  )

  if ([string]::IsNullOrWhiteSpace($WindowId)) {
    return "outside GlazeWM"
  }

  try {
    $response = glazewm.exe query workspaces | ConvertFrom-Json
    foreach ($workspace in @($response.data.workspaces)) {
      $found = Find-WindowWorkspaceNode -Node $workspace -WindowId $WindowId -Workspace $workspace
      if ($null -ne $found) {
        $option = @($Options) | Where-Object { $_.Name -eq ([string]$found.name) } | Select-Object -First 1
        if ($null -ne $option) {
          return $option.Label
        }

        if ($found.displayName) {
          return "$($found.name) $($found.displayName)"
        }

        return [string]$found.name
      }
    }
  } catch {}

  return "unknown"
}

function Get-UserRuleState {
  param(
    [Parameter(Mandatory = $true)][string]$ProcessName,
    [Parameter(Mandatory = $true)][string]$ClassName,
    [Parameter(Mandatory = $true)]$Options
  )

  $begin = "  # BEGIN USER WINDOW ASSIGNMENTS"
  $end = "  # END USER WINDOW ASSIGNMENTS"
  $config = Get-ConfigLines
  $lines = $config.Lines
  $beginIndex = $lines.IndexOf($begin)
  $endIndex = $lines.IndexOf($end)

  if ($beginIndex -lt 0 -or $endIndex -lt 0 -or $endIndex -le $beginIndex) {
    return [pscustomobject]@{
      MarkerMissing = $true
      WorkspaceName = $null
      WorkspaceLabel = $null
      IgnoreTiling = $false
      Summary = "saved rule: marker missing"
    }
  }

  $escapedProcess = Escape-YamlDoubleQuoted -Value $ProcessName
  $workspaceName = $null
  $workspaceLabel = $null
  $ignoreTiling = $false
  $setFloating = $false
  $i = $beginIndex + 1
  while ($i -lt $endIndex) {
    if ($lines[$i] -match '^  - commands: ') {
      $blockEnd = $i + 1
      while ($blockEnd -lt $endIndex -and $lines[$blockEnd] -notmatch '^  - commands: ') {
        $blockEnd++
      }

      $blockText = ($lines.GetRange($i, $blockEnd - $i) -join "`n")
      if ($blockText -match [regex]::Escape("window_process: {equals: ""$escapedProcess""}")) {
        if ($blockText -match '"ignore"') {
          if (Test-ClassMatcherForWindow -BlockText $blockText -ClassName $ClassName) {
            $ignoreTiling = $true
          }
        }
        if ($blockText -match '"set-floating"') {
          if (Test-ClassMatcherForWindow -BlockText $blockText -ClassName $ClassName) {
            $setFloating = $true
          }
        }

        if ($blockText -match 'move --workspace ([^"]+)') {
          $workspaceName = [string]$Matches[1]
          $option = @($Options) | Where-Object { $_.Name -eq $workspaceName } | Select-Object -First 1
          if ($null -ne $option) {
            $workspaceLabel = $option.Label
          } else {
            $workspaceLabel = "workspace $workspaceName"
          }
        }
      }

      $i = $blockEnd
      continue
    }
    $i++
  }

  $parts = @()
  if ($workspaceLabel) { $parts += "assign: $workspaceLabel" }
  if ($ignoreTiling) { $parts += "ignore tiling: yes" }
  if ($setFloating) { $parts += "floating: yes" }
  if ($parts.Count -eq 0) { $parts += "none" }

  return [pscustomobject]@{
    MarkerMissing = $false
    WorkspaceName = $workspaceName
    WorkspaceLabel = $workspaceLabel
    IgnoreTiling = $ignoreTiling
    SetFloating = $setFloating
    Summary = "saved rule: $($parts -join '; ')"
  }
}

function Get-UserRuleSummary {
  param(
    [Parameter(Mandatory = $true)][string]$ProcessName,
    [Parameter(Mandatory = $true)][string]$ClassName,
    [Parameter(Mandatory = $true)]$Options
  )

  $state = Get-UserRuleState -ProcessName $ProcessName -ClassName $ClassName -Options $Options
  return $state.Summary
}

function Get-BaseRuleSummary {
  param(
    [Parameter(Mandatory = $true)][string]$ProcessName,
    [Parameter(Mandatory = $true)][string]$Title
  )

  if ($ProcessName -match 'brave|chrome|msedge|firefox|thorium|zen') { return "base rule: 1 @ Web" }
  if ($ProcessName -match 'Code|Cursor|devenv|Fork|[Uu]nity( [Hh]ub)?|unityhub') { return "base rule: 2 >_ Code" }
  if ($ProcessName -match 'Codex|claude') { return "base rule: 8 AI" }
  if ($ProcessName -match 'Discord|Slack|Teams|MSTeams|ms-teams|OUTLOOK|olk|HxOutlook|Mail|thunderbird') { return "base rule: 3 :: Comms" }
  if ($ProcessName -match 'Obsidian|WINWORD|EXCEL|POWERPNT|AcroRd32|Acrobat|SumatraPDF|notepad\+\+') { return "base rule: 4 [] Docs" }
  if ($ProcessName -match 'Spotify|SpotiFLAC.*') { return "base rule: 5 ~ Media" }
  if ($ProcessName -match 'steam|steamwebhelper') { return "base rule: 6 # Games" }

  return "base rule: none"
}

function Get-WindowInfoText {
  param(
    [Parameter(Mandatory = $true)]$WindowItem,
    [Parameter(Mandatory = $true)]$Options
  )

  $currentWorkspace = Get-CurrentWorkspaceLabel -WindowId $WindowItem.Id -Options $Options
  $userRule = Get-UserRuleSummary -ProcessName $WindowItem.ProcessName -ClassName $WindowItem.ClassName -Options $Options
  $baseRule = Get-BaseRuleSummary -ProcessName $WindowItem.ProcessName -Title $WindowItem.Title
  return "Process: $($WindowItem.ProcessName)`r`nClass: $($WindowItem.ClassName)`r`nCurrent: $currentWorkspace`r`n$userRule`r`n$baseRule`r`nTitle: $($WindowItem.Title)"
}

function Select-WindowAction {
  param(
    [Parameter(Mandatory = $true)]$Windows,
    [Parameter(Mandatory = $true)]$Options
  )

  $form = New-Object System.Windows.Forms.Form
  $form.Text = "Assign or ignore window"
  $form.StartPosition = "CenterScreen"
  $form.Size = New-Object System.Drawing.Size(760, 470)
  $form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::FixedDialog
  $form.MaximizeBox = $false
  $form.MinimizeBox = $false
  $form.TopMost = $true

  $windowLabel = New-Object System.Windows.Forms.Label
  $windowLabel.Location = New-Object System.Drawing.Point(16, 14)
  $windowLabel.Size = New-Object System.Drawing.Size(340, 18)
  $windowLabel.Text = "Window"
  $form.Controls.Add($windowLabel)

  $workspaceLabel = New-Object System.Windows.Forms.Label
  $workspaceLabel.Location = New-Object System.Drawing.Point(378, 14)
  $workspaceLabel.Size = New-Object System.Drawing.Size(340, 18)
  $workspaceLabel.Text = "Workspace"
  $form.Controls.Add($workspaceLabel)

  $windowList = New-Object System.Windows.Forms.ListBox
  $windowList.Location = New-Object System.Drawing.Point(16, 36)
  $windowList.Size = New-Object System.Drawing.Size(340, 200)
  $windowList.DisplayMember = "Label"
  foreach ($window in $Windows) {
    [void]$windowList.Items.Add($window)
  }
  $form.Controls.Add($windowList)

  $workspaceList = New-Object System.Windows.Forms.ListBox
  $workspaceList.Location = New-Object System.Drawing.Point(378, 36)
  $workspaceList.Size = New-Object System.Drawing.Size(340, 200)
  $workspaceList.DisplayMember = "Label"
  foreach ($option in $Options) {
    [void]$workspaceList.Items.Add($option)
  }
  $workspaceList.SelectedIndex = 0
  $form.Controls.Add($workspaceList)

  $info = New-Object System.Windows.Forms.Label
  $info.Location = New-Object System.Drawing.Point(16, 250)
  $info.Size = New-Object System.Drawing.Size(702, 84)
  $form.Controls.Add($info)

  $game = New-Object System.Windows.Forms.CheckBox
  $game.Location = New-Object System.Drawing.Point(16, 342)
  $game.Size = New-Object System.Drawing.Size(700, 24)
  $game.Text = "Game: Windows desktop Gry when fullscreen (remember for this app)"
  $form.Controls.Add($game)

  $ignoreTiling = New-Object System.Windows.Forms.CheckBox
  $ignoreTiling.Location = New-Object System.Drawing.Point(16, 388)
  $ignoreTiling.Size = New-Object System.Drawing.Size(220, 24)
  $ignoreTiling.Text = "Ignore tiling layout"
  $form.Controls.Add($ignoreTiling)

  $assign = New-Object System.Windows.Forms.Button
  $assign.Location = New-Object System.Drawing.Point(454, 390)
  $assign.Size = New-Object System.Drawing.Size(84, 30)
  $assign.Text = "Save"
  $form.AcceptButton = $assign
  $form.Controls.Add($assign)

  $cancel = New-Object System.Windows.Forms.Button
  $cancel.Location = New-Object System.Drawing.Point(634, 390)
  $cancel.Size = New-Object System.Drawing.Size(84, 30)
  $cancel.Text = "Cancel"
  $cancel.DialogResult = [System.Windows.Forms.DialogResult]::Cancel
  $form.CancelButton = $cancel
  $form.Controls.Add($cancel)

  $script:SelectedAction = $null
  $game.Add_CheckedChanged({
    $workspaceList.Enabled = -not $game.Checked
    $ignoreTiling.Enabled = -not $game.Checked
  })

  $updateInfo = {
    if ($null -ne $windowList.SelectedItem) {
      $info.Text = Get-WindowInfoText -WindowItem $windowList.SelectedItem -Options $Options
      $state = Get-UserRuleState -ProcessName $windowList.SelectedItem.ProcessName -ClassName $windowList.SelectedItem.ClassName -Options $Options
      if ($state.WorkspaceName) {
        for ($i = 0; $i -lt $workspaceList.Items.Count; $i++) {
          if ([string]$workspaceList.Items[$i].Name -eq [string]$state.WorkspaceName) {
            $workspaceList.SelectedIndex = $i
            break
          }
        }
      }
      $ignoreTiling.Checked = ([bool]$state.IgnoreTiling -or [bool]$state.SetFloating -or [bool]$windowList.SelectedItem.IsIgnored)
      $game.Checked = Test-GameAssignment -ProcessName $windowList.SelectedItem.ProcessName
    }
  }
  $windowList.Add_SelectedIndexChanged($updateInfo)

  $assign.Add_Click({
    if ($null -eq $windowList.SelectedItem -or $null -eq $workspaceList.SelectedItem) {
      return
    }

    $script:SelectedAction = [pscustomobject]@{
      Window = $windowList.SelectedItem
      Workspace = $workspaceList.SelectedItem
      IgnoreTiling = [bool]$ignoreTiling.Checked
      IsGame = [bool]$game.Checked
    }
    $form.DialogResult = [System.Windows.Forms.DialogResult]::OK
    $form.Close()
  })

  $focusedIndex = 0
  for ($i = 0; $i -lt $windowList.Items.Count; $i++) {
    if ($windowList.Items[$i].HasFocus) {
      $focusedIndex = $i
      break
    }
  }

  if ($windowList.Items.Count -gt 0) {
    $windowList.SelectedIndex = $focusedIndex
  }

  $result = $form.ShowDialog()
  if ($result -ne [System.Windows.Forms.DialogResult]::OK) {
    return $null
  }

  return $script:SelectedAction
}

function Remove-ExistingUserRule {
  param(
    [Parameter(Mandatory = $true)]$Lines,
    [Parameter(Mandatory = $true)][int]$BeginIndex,
    [Parameter(Mandatory = $true)][ref]$EndIndex,
    [Parameter(Mandatory = $true)][string]$Needle
  )

  $i = $BeginIndex + 1
  while ($i -lt $EndIndex.Value) {
    if ($Lines[$i] -match '^  - commands: ') {
      $blockEnd = $i + 1
      while ($blockEnd -lt $EndIndex.Value -and $Lines[$blockEnd] -notmatch '^  - commands: ') {
        $blockEnd++
      }

      $blockText = ($Lines.GetRange($i, $blockEnd - $i) -join "`n")
      if ($blockText -match [regex]::Escape($Needle)) {
        $Lines.RemoveRange($i, $blockEnd - $i)
        $EndIndex.Value -= ($blockEnd - $i)
        continue
      }
    }
    $i++
  }
}

function Update-UserRule {
  param(
    [Parameter(Mandatory = $true)][string[]]$RuleLines,
    [Parameter(Mandatory = $true)][string[]]$DedupNeedles
  )

  $begin = "  # BEGIN USER WINDOW ASSIGNMENTS"
  $end = "  # END USER WINDOW ASSIGNMENTS"
  $config = Get-ConfigLines
  $lines = $config.Lines

  $beginIndex = $lines.IndexOf($begin)
  $endIndex = $lines.IndexOf($end)
  if ($beginIndex -lt 0 -or $endIndex -lt 0 -or $endIndex -le $beginIndex) {
    throw "Missing user assignment markers in $configPath"
  }

  foreach ($needle in $DedupNeedles) {
    Remove-ExistingUserRule -Lines $lines -BeginIndex $beginIndex -EndIndex ([ref]$endIndex) -Needle $needle
  }
  $lines.InsertRange($endIndex, [string[]]$RuleLines)
  Save-ConfigLines -Config $config
}

function Update-Assignment {
  param(
    [Parameter(Mandatory = $true)][string]$ProcessName,
    [Parameter(Mandatory = $true)][string]$ClassName,
    [Parameter(Mandatory = $true)][string]$WorkspaceName,
    [Parameter(Mandatory = $true)][bool]$IgnoreTiling,
    [Parameter(Mandatory = $true)][bool]$SetFloating
  )

  $escapedProcess = Escape-YamlDoubleQuoted -Value $ProcessName
  $classMatcher = Get-StableClassMatcher -ClassName $ClassName
  $commands = @("""move --workspace $WorkspaceName""")
  if ($SetFloating) {
    $commands += """set-floating"""
  } elseif ($IgnoreTiling) {
    $commands += """ignore"""
  }

  $ruleLines = @(
    "  - commands: [$($commands -join ', ')]",
    "    match:",
    "      - window_process: {equals: ""$escapedProcess""}"
  )

  $ruleLines += "        $classMatcher"

  Update-UserRule -RuleLines $ruleLines -DedupNeedles @("window_process: {equals: ""$escapedProcess""}")
}

$windows = Get-AssignableWindows
if ($windows.Count -eq 0) {
  [System.Windows.Forms.MessageBox]::Show("No assignable GlazeWM windows found.", "Assign or ignore window") | Out-Null
  exit 1
}

$selectedAction = Select-WindowAction -Windows $windows -Options $workspaceOptions
if ($null -eq $selectedAction) {
  exit 0
}

$selectedWindow = $selectedAction.Window
Update-GameAssignment -ProcessName $selectedWindow.ProcessName -IsGame $selectedAction.IsGame
if ($selectedAction.IsGame) {
  glazewm.exe command wm-reload-config | Out-Null
  exit 0
}
$workspaceName = [string]$selectedAction.Workspace.Name
$ignoreTiling = [bool]$selectedAction.IgnoreTiling
$setFloating = ((-not $selectedWindow.HasGlazeId) -and $ignoreTiling)
$useIgnore = ($selectedWindow.HasGlazeId -and $ignoreTiling)
Update-Assignment -ProcessName $selectedWindow.ProcessName -ClassName $selectedWindow.ClassName -WorkspaceName $workspaceName -IgnoreTiling $useIgnore -SetFloating $setFloating

if ($selectedWindow.HasGlazeId -and $selectedWindow.IsIgnored) {
  glazewm.exe command --id $selectedWindow.Id set-tiling | Out-Null
}

if ($selectedWindow.HasGlazeId) {
  glazewm.exe command --id $selectedWindow.Id move --workspace $workspaceName | Out-Null
}
if ($selectedWindow.HasGlazeId -and $useIgnore) {
  glazewm.exe command --id $selectedWindow.Id ignore | Out-Null
}

glazewm.exe command wm-reload-config | Out-Null
if (-not $selectedWindow.HasGlazeId) {
  glazewm.exe command wm-redraw | Out-Null
}
