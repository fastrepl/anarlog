param(
  [Parameter(Mandatory)][string]$Installer,
  [Parameter(Mandatory)][string]$Product,
  [Parameter(Mandatory)][string]$Exe,
  [Parameter(Mandatory)][string]$Out
)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Out | Out-Null
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class W {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int attr, out RECT r, int size);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr SendMessageTimeout(IntPtr h, uint msg, UIntPtr w, string l, uint flags, uint timeout, out UIntPtr res);
  public static List<IntPtr> All() { var l = new List<IntPtr>(); EnumWindows((h, p) => { l.Add(h); return true; }, IntPtr.Zero); return l; }
  public static string Cls(IntPtr h) { var s = new StringBuilder(256); GetClassName(h, s, 256); return s.ToString(); }
  public static string Txt(IntPtr h) { var s = new StringBuilder(512); GetWindowText(h, s, 512); return s.ToString(); }
  public static uint Pid(IntPtr h) { uint p; GetWindowThreadProcessId(h, out p); return p; }
  public static RECT Bounds(IntPtr h) { RECT r; if (DwmGetWindowAttribute(h, 9, out r, Marshal.SizeOf(typeof(RECT))) != 0) GetWindowRect(h, out r); return r; }
  public static void MoveTo(int x, int y) {
    int w = GetSystemMetrics(0), hgt = GetSystemMetrics(1);
    mouse_event(0x8001, (int)((x * 65535L) / (w - 1)), (int)((y * 65535L) / (hgt - 1)), 0, UIntPtr.Zero);
  }
}
'@

$consoleClasses = 'ConsoleWindowClass', 'CASCADIA_HOSTING_WINDOW_CLASS', 'PseudoConsoleWindow'
function Shot($name) {
  $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
  $bmp.Save((Join-Path $Out "$name.png"))
  $g.Dispose(); $bmp.Dispose()
}
function Describe-Window($h) {
  $r = [W]::Bounds($h)
  $procId = [W]::Pid($h)
  $name = (Get-Process -Id $procId -ErrorAction SilentlyContinue).ProcessName
  [ordered]@{ hwnd = $h.ToInt64(); class = [W]::Cls($h); title = [W]::Txt($h); visible = [W]::IsWindowVisible($h); pid = $procId; process = $name; rect = "$($r.L),$($r.T),$($r.R),$($r.B)" }
}
function Console-Windows { @([W]::All() | Where-Object { [W]::Cls($_) -in $consoleClasses } | ForEach-Object { Describe-Window $_ }) }
function Process-Tree($roots) {
  $all = @(Get-CimInstance Win32_Process)
  $set = [System.Collections.Generic.HashSet[uint32]]::new()
  foreach ($r in $roots) { [void]$set.Add([uint32]$r) }
  do {
    $added = $false
    foreach ($p in $all) {
      if ($set.Contains([uint32]$p.ParentProcessId) -and -not $set.Contains([uint32]$p.ProcessId)) { [void]$set.Add([uint32]$p.ProcessId); $added = $true }
    }
  } while ($added)
  @($all | Where-Object { $set.Contains([uint32]$_.ProcessId) } | ForEach-Object { [ordered]@{ pid = $_.ProcessId; ppid = $_.ParentProcessId; name = $_.Name; cmd = $_.CommandLine } })
}
function Pe-Subsystem($path) {
  $fs = [System.IO.File]::OpenRead($path)
  try { $buf = [byte[]]::new(4096); [void]$fs.Read($buf, 0, 4096) } finally { $fs.Dispose() }
  $pe = [BitConverter]::ToInt32($buf, 0x3C)
  if ([Text.Encoding]::ASCII.GetString($buf, $pe, 4) -ne "PE`0`0") { return -1 }
  [BitConverter]::ToUInt16($buf, $pe + 92)
}

$result = [ordered]@{}
$result.installer = Split-Path $Installer -Leaf
$result.installerSha256 = (Get-FileHash $Installer -Algorithm SHA256).Hash.ToLower()
$result.screen = "$([W]::GetSystemMetrics(0))x$([W]::GetSystemMetrics(1))"
$result.explorerRunning = [bool](Get-Process explorer -ErrorAction SilentlyContinue)

[Environment]::SetEnvironmentVariable('ANARLOG_DISABLE_SENTRY', '1', 'User')
$res = [UIntPtr]::Zero
[void][W]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$res)

$before = Console-Windows
$result.consoleWindowsBeforeLaunch = $before
Shot '0-before'

$p = Start-Process $Installer -ArgumentList '/S' -Wait -PassThru
$result.installExitCode = $p.ExitCode
$exePath = Join-Path (Join-Path $env:LOCALAPPDATA $Product) "$Exe.exe"
$lnk = Join-Path ([Environment]::GetFolderPath('Programs')) "$Product.lnk"
$result.installedExe = $exePath
$result.installedExeExists = Test-Path $exePath
$result.shortcutExists = Test-Path $lnk
$result.uninstallEntries = @(Get-ChildItem 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall' -ErrorAction SilentlyContinue | ForEach-Object { Get-ItemProperty $_.PSPath } | Where-Object { $_.DisplayName -eq $Product } | ForEach-Object { "$($_.DisplayName) $($_.DisplayVersion) $($_.InstallLocation)" })
if (-not $result.installedExeExists) { $result | ConvertTo-Json -Depth 6 | Tee-Object (Join-Path $Out 'result.json'); throw "not installed" }
$result.exeSha256 = (Get-FileHash $exePath -Algorithm SHA256).Hash.ToLower()
$result.exeFileVersion = (Get-Item $exePath).VersionInfo.FileVersion
$sub = Pe-Subsystem $exePath
$result.peSubsystem = $sub
$result.peSubsystemName = switch ($sub) { 2 { 'WINDOWS_GUI' } 3 { 'WINDOWS_CUI (console)' } default { "other($sub)" } }

$result.launchMethod = 'explorer.exe <Start menu shortcut>'
Start-Process explorer.exe -ArgumentList "`"$lnk`""
$deadline = (Get-Date).AddSeconds(25)
while ((Get-Date) -lt $deadline -and -not (Get-Process -Name $Exe -ErrorAction SilentlyContinue)) { Start-Sleep -Milliseconds 500 }
if (-not (Get-Process -Name $Exe -ErrorAction SilentlyContinue)) {
  $result.launchMethod = 'Start-Process <exe> (explorer launch produced no process)'
  Start-Process $exePath -WorkingDirectory (Split-Path $exePath)
}
$main = $null
$deadline = (Get-Date).AddSeconds(90)
while ((Get-Date) -lt $deadline) {
  $pids = @(Get-Process -Name $Exe -ErrorAction SilentlyContinue | ForEach-Object { [uint32]$_.Id })
  $cands = @([W]::All() | Where-Object { ([W]::Pid($_) -in $pids) -and [W]::IsWindowVisible($_) -and ([W]::Cls($_) -notin $consoleClasses) } | Where-Object { $r = [W]::Bounds($_); ($r.R - $r.L) -ge 300 -and ($r.B - $r.T) -ge 200 })
  if ($cands.Count -gt 0) { $main = $cands | Sort-Object { $r = [W]::Bounds($_); - (($r.R - $r.L) * ($r.B - $r.T)) } | Select-Object -First 1; break }
  Start-Sleep -Milliseconds 500
}
Start-Sleep -Seconds 12
$pids = @(Get-Process -Name $Exe -ErrorAction SilentlyContinue | ForEach-Object { [uint32]$_.Id })
$result.appPids = $pids
$tree = Process-Tree $pids
$result.appProcessTree = $tree
$treePids = @($tree | ForEach-Object { [uint32]$_.pid })
$result.appWindows = @([W]::All() | Where-Object { [W]::Pid($_) -in $treePids } | Where-Object { [W]::IsWindowVisible($_) } | ForEach-Object { Describe-Window $_ })
$beforeIds = @($before | ForEach-Object { $_.hwnd })
$new = @(Console-Windows | Where-Object { $_.hwnd -notin $beforeIds })
$result.newConsoleWindows = $new
$result.newVisibleConsoleWindows = @($new | Where-Object { $_.visible }).Count
$result.conhostUnderApp = @($tree | Where-Object { $_.name -match '^(conhost|OpenConsole|WindowsTerminal)\.exe$' }).Count
Shot '1-launched'

$result.mainWindowFound = [bool]$main
if ($main) {
  $result.mainWindow = Describe-Window $main
  $result.mainWindowZoomed = [W]::IsZoomed($main)
  [W]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [void][W]::SetForegroundWindow($main); [W]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 500
  $result.mainWindowForeground = ([W]::GetForegroundWindow() -eq $main)
  $attempts = @()
  $moved = $false
  foreach ($spot in @(@(0.45, 16), @(0.45, 24), @(0.6, 16), @(0.3, 16), @(0.45, 10), @(0.45, 32))) {
    $b0 = [W]::Bounds($main)
    $x = [int]($b0.L + ($b0.R - $b0.L) * $spot[0]); $y = $b0.T + $spot[1]
    [W]::MoveTo($x, $y); Start-Sleep -Milliseconds 300
    [W]::mouse_event(0x2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 250
    for ($i = 1; $i -le 12; $i++) { [W]::MoveTo($x + 12 * $i, $y + 8 * $i); Start-Sleep -Milliseconds 40 }
    Start-Sleep -Milliseconds 300
    [W]::mouse_event(0x4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 900
    $b1 = [W]::Bounds($main)
    $m = ($b1.L -ne $b0.L) -or ($b1.T -ne $b0.T)
    $attempts += [ordered]@{ press = "$x,$y"; release = "$($x + 144),$($y + 96)"; before = "$($b0.L),$($b0.T),$($b0.R),$($b0.B)"; after = "$($b1.L),$($b1.T),$($b1.R),$($b1.B)"; moved = $m }
    if ($m) { $moved = $true; break }
  }
  $result.dragAttempts = $attempts
  $result.titleBarDragMovedWindow = $moved
}
Shot '2-after-drag'
$result.appStillRunning = [bool](Get-Process -Name $Exe -ErrorAction SilentlyContinue)
$result.newVisibleConsoleWindowsAtEnd = @(Console-Windows | Where-Object { $_.hwnd -notin $beforeIds -and $_.visible }).Count
$result | ConvertTo-Json -Depth 6 | Tee-Object (Join-Path $Out 'result.json')
