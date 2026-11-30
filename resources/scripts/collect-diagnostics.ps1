param(
  [string]$Description = 'Problem z oknem',
  [string]$CliPath = 'C:\Program Files\glzr.io\GlazeWM\cli\glazewm.exe',
  [string]$ConfigPath = (Join-Path $env:USERPROFILE '.glzr\glazewm\config.yaml'),
  [string]$OutputDirectory = (Join-Path $PSScriptRoot '..\..\out\reports')
)
$ErrorActionPreference = 'Stop'
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$report = Join-Path $OutputDirectory ("glazewm-report-$stamp-" + [guid]::NewGuid().ToString('N').Substring(0,8))
New-Item -ItemType Directory -Path $report -Force | Out-Null
$issues = [System.Collections.Generic.List[string]]::new()
@{
  description = $Description
  capturedAt = (Get-Date).ToString('o')
  capturedUtc = [DateTime]::UtcNow.ToString('o')
  timezone = [TimeZoneInfo]::Local.Id
  cliPath = $CliPath
  configPath = $ConfigPath
  os = [Environment]::OSVersion.VersionString
  processes = @(Get-Process glazewm* -ErrorAction SilentlyContinue | Select-Object Id,Path,StartTime,CPU,WorkingSet64)
} | ConvertTo-Json -Depth 5 | Set-Content (Join-Path $report 'report.json') -Encoding UTF8
# Separate processes with a deadline also produce useful reports when IPC hangs.
foreach ($query in @('app-metadata','windows','focused','workspaces','monitors','layout-status','layout-history','paused')) {
  try {
    $stdout = Join-Path $report "$query.json"
    $stderr = Join-Path $report "$query.stderr.txt"
    $process = Start-Process -FilePath $CliPath -ArgumentList @('query', $query) -PassThru -WindowStyle Hidden -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    if (-not $process.WaitForExit(5000)) {
      $process.Kill()
      $process.WaitForExit()
      $issues.Add("Query $query timed out after 5 seconds")
    } elseif ($process.ExitCode -ne 0) {
      $issues.Add("Query $query failed: exit $($process.ExitCode)")
    }
    $process.Dispose()
  } catch { $issues.Add("Query ${query}: $_") }
}
# Collect native state independently of IPC, including unmanaged windows.
try {
  if (-not ('GlazeDiagnosticNative' -as [type])) {
    Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Text;
using System.Runtime.InteropServices;
public static class GlazeDiagnosticNative {
 public delegate bool Callback(IntPtr hwnd, IntPtr data);
 [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left, Top, Right, Bottom; }
 public class Window { public long Handle; public uint ProcessId; public string Title, Class; public bool Visible, Minimized, Maximized, Foreground, RectOk; public int Cloaked, DwmResult; public Rect Outer, Frame; }
 [DllImport("user32.dll")] static extern bool EnumWindows(Callback cb, IntPtr data);
 [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int size);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr hwnd, StringBuilder text, int size);
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
 [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
 [DllImport("user32.dll")] static extern bool IsIconic(IntPtr hwnd);
 [DllImport("user32.dll")] static extern bool IsZoomed(IntPtr hwnd);
 [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
 [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr hwnd, int attr, out Rect rect, int size);
 [DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr hwnd, int attr, out int value, int size);
 public static Window[] Capture() {
  var result = new List<Window>();
  var previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
  try {
   var foreground = GetForegroundWindow();
   if (!EnumWindows((hwnd, data) => {
    var title = new StringBuilder(4096); var cls = new StringBuilder(512);
    GetWindowText(hwnd, title, title.Capacity); GetClassName(hwnd, cls, cls.Capacity);
    var w = new Window { Handle=hwnd.ToInt64(), Title=title.ToString(), Class=cls.ToString(), Visible=IsWindowVisible(hwnd), Minimized=IsIconic(hwnd), Maximized=IsZoomed(hwnd), Foreground=hwnd==foreground };
    GetWindowThreadProcessId(hwnd, out w.ProcessId);
    w.RectOk=GetWindowRect(hwnd, out w.Outer);
    w.DwmResult=DwmGetWindowAttribute(hwnd, 9, out w.Frame, 16);
    DwmGetWindowAttribute(hwnd, 14, out w.Cloaked, 4);
    result.Add(w); return true;
   }, IntPtr.Zero)) throw new Exception("EnumWindows failed");
   return result.ToArray();
  } finally { if(previous != IntPtr.Zero) SetThreadDpiAwarenessContext(previous); }
 }
}
"@
  }
  $nativeWindows = @([GlazeDiagnosticNative]::Capture())
  $nativeWindows | ConvertTo-Json -Depth 5 | Set-Content (Join-Path $report 'native-windows.json') -Encoding UTF8
  $managed = Get-Content (Join-Path $report 'windows.json') -Raw | ConvertFrom-Json
  $missing = @($managed.data.windows | Where-Object { $_.handle -notin $nativeWindows.Handle })
  if ($missing.Count -gt 0) {
    $issues.Add("Native snapshot cannot see $($missing.Count) managed windows. Windows may have closed during capture, or collection is running on an isolated desktop/sandbox. Run this script in a normal PowerShell on your desktop.")
  }
} catch { $issues.Add("Native windows: $_") }
$logDirectory = Join-Path $env:USERPROFILE '.glzr\glazewm'
foreach ($file in @(Get-ChildItem -LiteralPath $logDirectory -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -match '^(diagnostics|errors)\.log(\.\d+)?$' })) {
  try { Copy-Item -LiteralPath $file.FullName -Destination $report } catch { $issues.Add("Copy $($file.Name): $_") }
}
foreach ($file in @($ConfigPath, [IO.Path]::ChangeExtension($ConfigPath, 'layout.json'))) {
  if (Test-Path -LiteralPath $file) {
    try { Copy-Item -LiteralPath $file -Destination $report } catch { $issues.Add("Copy ${file}: $_") }
  }
}
if (-not (Test-Path -LiteralPath (Join-Path $report 'diagnostics.log'))) {
  $issues.Add('diagnostics.log is missing. Start GlazeWM 0.0.18 or newer to record detailed events.')
}
[string]::Join([Environment]::NewLine, $issues) | Set-Content (Join-Path $report 'collection-errors.txt') -Encoding UTF8
$zip = "$report.zip"
Compress-Archive -Path (Join-Path $report '*') -DestinationPath $zip
Write-Output "Raport: $([IO.Path]::GetFullPath($zip))"
