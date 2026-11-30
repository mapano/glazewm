$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class WmGeometryRead {
 [StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left,Top,Right,Bottom; }
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out Rect r);
 [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
 [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int attr, out Rect r, int size);
}
'@
$previousDpi = [WmGeometryRead]::SetThreadDpiAwarenessContext([IntPtr](-4))
try {
  $windows = (& 'C:\Program Files\glzr.io\GlazeWM\cli\glazewm.exe' query windows | ConvertFrom-Json).data.windows
  $results = foreach ($window in $windows) {
    $outer = New-Object WmGeometryRead+Rect
    $frame = New-Object WmGeometryRead+Rect
    $ok = [WmGeometryRead]::GetWindowRect([IntPtr]$window.handle, [ref]$outer)
    $hr = [WmGeometryRead]::DwmGetWindowAttribute([IntPtr]$window.handle, 9, [ref]$frame, 16)
    [pscustomobject]@{
      Process = $window.processName
      RectOk = $ok
      DwmResult = $hr
      OuterRect = $outer
      VisibleFrame = $frame
      Layout = @($window.x, $window.y, $window.width, $window.height)
      Minimized = [WmGeometryRead]::IsIconic([IntPtr]$window.handle)
    }
  }
  $results | ConvertTo-Json -Depth 4
} finally {
  [void][WmGeometryRead]::SetThreadDpiAwarenessContext($previousDpi)
}
