# Launches a desktop-gpui build and reports, as JSON, what a Windows user sees:
# the PE subsystem, any console host the launch creates, the title-bar hit test,
# whether a title-bar drag moves the window, and whether a title-bar double-click maximizes.
param(
  [Parameter(Mandatory)] [string] $Exe,
  [Parameter(Mandatory)] [string] $OutDir,
  [string] $Label = "build"
)
$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class Probe {
  public delegate bool EnumProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lParam);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr hWnd);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder s, int n);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr hWnd, uint msg, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hWnd);
  public static List<IntPtr> TopLevel() {
    var list = new List<IntPtr>();
    EnumWindows((h, l) => { list.Add(h); return true; }, IntPtr.Zero);
    return list;
  }
  public static string Class(IntPtr h) { var s = new StringBuilder(256); GetClassName(h, s, 256); return s.ToString(); }
  public static uint Pid(IntPtr h) { uint p; GetWindowThreadProcessId(h, out p); return p; }
  public static IntPtr HitTest(IntPtr h, int x, int y) {
    return SendMessage(h, 0x0084, IntPtr.Zero, (IntPtr)((y << 16) | (x & 0xFFFF)));
  }
  public static void Drag(int x, int y, int dx, int dy) {
    SetCursorPos(x, y); System.Threading.Thread.Sleep(150);
    mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(150);
    for (int i = 1; i <= 20; i++) { SetCursorPos(x + dx * i / 20, y + dy * i / 20); System.Threading.Thread.Sleep(25); }
    System.Threading.Thread.Sleep(150);
    mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero); System.Threading.Thread.Sleep(500);
  }
  public static void DoubleClick(int x, int y) {
    SetCursorPos(x, y); System.Threading.Thread.Sleep(150);
    mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero); mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero);
    System.Threading.Thread.Sleep(80);
    mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero); mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero);
    System.Threading.Thread.Sleep(1000);
  }
}
"@

function Shot($name) {
  $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
  $bmp.Save((Join-Path $OutDir "$Label-$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
  $g.Dispose(); $bmp.Dispose()
}
Add-Type -AssemblyName System.Windows.Forms

function Rect($h) { $r = New-Object Probe+RECT; [void][Probe]::GetWindowRect($h, [ref]$r); $r }
function Descendants($root) {
  $all = Get-CimInstance Win32_Process
  $ids = @($root); $found = @()
  do {
    $next = @($all | Where-Object { $ids -contains $_.ParentProcessId -and -not ($found.ProcessId -contains $_.ProcessId) })
    $found += $next; $ids = @($next.ProcessId)
  } while ($next.Count -gt 0)
  $found
}

$report = [ordered]@{ label = $Label; exe = $Exe }

$bytes = [System.IO.File]::ReadAllBytes($Exe)
$pe = [BitConverter]::ToInt32($bytes, 0x3c)
$sub = [BitConverter]::ToUInt16($bytes, $pe + 24 + 68)
$report.pe_subsystem = @{ 2 = "WINDOWS_GUI"; 3 = "WINDOWS_CUI" }[[int]$sub]

$profileDir = Join-Path $env:RUNNER_TEMP "probe-profile-$Label"
New-Item -ItemType Directory -Force -Path $profileDir | Out-Null
$env:ANARLOG_DISABLE_SENTRY = "1"
function VisibleWindows {
  $list = @()
  foreach ($h in [Probe]::TopLevel()) {
    if (-not [Probe]::IsWindowVisible($h)) { continue }
    $ownerPid = [Probe]::Pid($h)
    $name = (Get-Process -Id $ownerPid -ErrorAction SilentlyContinue).ProcessName
    $list += [pscustomobject]@{ handle = [int64]$h; class = [Probe]::Class($h); process = $name; pid = $ownerPid }
  }
  $list
}
$windowsBefore = @(VisibleWindows)
# ShellExecute, as Explorer and the Start menu launch it.
$proc = Start-Process -FilePath $Exe -ArgumentList @("--profile", "`"$profileDir`"") -PassThru

$main = [IntPtr]::Zero
for ($i = 0; $i -lt 90 -and $main -eq [IntPtr]::Zero; $i++) {
  Start-Sleep -Seconds 1
  foreach ($h in [Probe]::TopLevel()) {
    if ([Probe]::Pid($h) -eq $proc.Id -and [Probe]::IsWindowVisible($h)) {
      $r = Rect $h
      if (($r.Right - $r.Left) -gt 300 -and ($r.Bottom - $r.Top) -gt 300) { $main = $h }
    }
  }
}
Start-Sleep -Seconds 10
$report.main_window_found = ($main -ne [IntPtr]::Zero)

$children = @(Descendants $proc.Id)
$report.child_processes = @($children | ForEach-Object { $_.Name })
$conhosts = @($children | Where-Object { $_.Name -in @("conhost.exe", "OpenConsole.exe", "WindowsTerminal.exe") })
$report.console_host_children = $conhosts.Count
$consoleWindows = @()
foreach ($h in [Probe]::TopLevel()) {
  $c = [Probe]::Class($h)
  if (($c -eq "ConsoleWindowClass" -or $c -eq "CASCADIA_HOSTING_WINDOW_CLASS") -and [Probe]::IsWindowVisible($h)) {
    $owner = [Probe]::Pid($h)
    if ($owner -eq $proc.Id -or ($conhosts.ProcessId -contains $owner)) { $consoleWindows += $h }
  }
}
$report.visible_console_windows = $consoleWindows.Count
$newWindows = @(VisibleWindows | Where-Object { $windowsBefore.handle -notcontains $_.handle })
$report.new_windows = @($newWindows | ForEach-Object { "$($_.process): $($_.class)" })
foreach ($w in $newWindows) {
  if ($w.class -eq "CASCADIA_HOSTING_WINDOW_CLASS" -or $w.class -eq "ConsoleWindowClass") { $consoleWindows += [IntPtr]$w.handle }
}
$consoleWindows = @($consoleWindows | Select-Object -Unique)
$report.new_console_windows = $consoleWindows.Count
Shot "launch"

if ($main -ne [IntPtr]::Zero) {
  [void][Probe]::SetForegroundWindow($main)
  Start-Sleep -Milliseconds 500
  $scale = [Probe]::GetDpiForWindow($main) / 96.0
  $before = Rect $main
  $report.window_before = "$($before.Left),$($before.Top) $($before.Right - $before.Left)x$($before.Bottom - $before.Top)"
  # The empty title-bar strip: right of the menus, left of the three 46px window buttons.
  $x = [int]($before.Right - 220 * $scale)
  $y = [int]($before.Top + 20 * $scale)
  $codes = @{ 0 = "HTNOWHERE"; 1 = "HTCLIENT"; 2 = "HTCAPTION" }
  $hit = [int][Probe]::HitTest($main, $x, $y)
  $report.title_strip_hit_test = if ($codes.ContainsKey($hit)) { $codes[$hit] } else { "$hit" }
  [Probe]::Drag($x, $y, [int](160 * $scale), [int](120 * $scale))
  $after = Rect $main
  $report.window_after_drag = "$($after.Left),$($after.Top)"
  $report.drag_moved_window = ($after.Left -ne $before.Left -or $after.Top -ne $before.Top)
  Shot "after-drag"
  $nx = [int]($after.Right - 220 * $scale); $ny = [int]($after.Top + 20 * $scale)
  [Probe]::DoubleClick($nx, $ny)
  $report.double_click_maximized = [Probe]::IsZoomed($main)
  Shot "after-double-click"
  if ($report.double_click_maximized) {
    $m = Rect $main
    [Probe]::DoubleClick([int]($m.Right - 220 * $scale), [int]([Math]::Max($m.Top, 0) + 20 * $scale))
    $report.second_double_click_restored = -not [Probe]::IsZoomed($main)
  }
}

if ($consoleWindows.Count -gt 0) {
  # What happens when a user closes the stray console window.
  [void][Probe]::PostMessage($consoleWindows[0], 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
  Start-Sleep -Seconds 8
  $report.app_alive_after_console_closed = $null -ne (Get-Process -Id $proc.Id -ErrorAction SilentlyContinue)
}

Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
$json = $report | ConvertTo-Json -Depth 4
$json | Set-Content -Path (Join-Path $OutDir "$Label-report.json")
Write-Output $json
