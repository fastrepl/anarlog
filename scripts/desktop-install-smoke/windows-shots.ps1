# Installs the desktop NSIS installer silently, finishes onboarding with the screens fixtures,
# and screenshots the main window on Home with the sidebar expanded and collapsed.
param(
  [Parameter(Mandatory)][string]$Installer,
  [Parameter(Mandatory)][string]$Channel,
  [Parameter(Mandatory)][string]$Out,
  [Parameter(Mandatory)][string]$Fixtures,
  [Parameter(Mandatory)][string]$Seed
)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Out | Out-Null
Add-Type -AssemblyName System.Drawing, System.Windows.Forms, UIAutomationClient, UIAutomationTypes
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
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out RECT r);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int attr, out RECT r, int size);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr SendMessageTimeout(IntPtr h, uint msg, UIntPtr w, string l, uint flags, uint timeout, out UIntPtr res);
  public static List<IntPtr> All() { var l = new List<IntPtr>(); EnumWindows((h, p) => { l.Add(h); return true; }, IntPtr.Zero); return l; }
  public static string Cls(IntPtr h) { var s = new StringBuilder(256); GetClassName(h, s, 256); return s.ToString(); }
  public static uint Pid(IntPtr h) { uint p; GetWindowThreadProcessId(h, out p); return p; }
  public static RECT Bounds(IntPtr h) { RECT r; if (DwmGetWindowAttribute(h, 9, out r, Marshal.SizeOf(typeof(RECT))) != 0) GetWindowRect(h, out r); return r; }
  public static void MoveTo(int x, int y) {
    int w = GetSystemMetrics(0), hgt = GetSystemMetrics(1);
    mouse_event(0x8001, (int)((x * 65535L) / (w - 1)), (int)((y * 65535L) / (hgt - 1)), 0, UIntPtr.Zero);
  }
}
'@

$product = if ($Channel -eq 'stable') { 'Anarlog' } else { "Anarlog $((Get-Culture).TextInfo.ToTitleCase($Channel))" }
$exeName = if ($Channel -eq 'stable') { 'anarlog' } else { "anarlog-$Channel" }
$consoleClasses = 'ConsoleWindowClass', 'CASCADIA_HOSTING_WINDOW_CLASS', 'PseudoConsoleWindow'
$screen = [System.Windows.Forms.SystemInformation]::VirtualScreen
"virtual screen: $($screen.Width)x$($screen.Height)" | Tee-Object -Append (Join-Path $Out 'windows.txt')

function Shot($name, $main) {
  $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
  $bmp.Save((Join-Path $Out "$name-screen.png"))
  if ($main) {
    $r = [W]::Bounds($main)
    "$name window: L=$($r.L) T=$($r.T) W=$($r.R - $r.L) H=$($r.B - $r.T) dpi=$([W]::GetDpiForWindow($main))" | Tee-Object -Append (Join-Path $Out 'windows.txt')
    $rect = [System.Drawing.Rectangle]::new($r.L - $b.Left, $r.T - $b.Top, $r.R - $r.L, $r.B - $r.T)
    $rect.Intersect([System.Drawing.Rectangle]::new(0, 0, $b.Width, $b.Height))
    $crop = $bmp.Clone($rect, $bmp.PixelFormat)
    $crop.Save((Join-Path $Out "$name.png"))
    $crop.Dispose()
  }
  $g.Dispose(); $bmp.Dispose()
}
function App-Pids { @(Get-Process -Name $exeName -ErrorAction SilentlyContinue | ForEach-Object { [uint32]$_.Id }) }
function Main-Window($seconds) {
  $deadline = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $deadline) {
    $pids = App-Pids
    $w = [W]::All() | Where-Object {
      ([W]::Pid($_) -in $pids) -and [W]::IsWindowVisible($_) -and ([W]::Cls($_) -notin $consoleClasses)
    } | Where-Object { $r = [W]::Bounds($_); ($r.R - $r.L) -ge 300 -and ($r.B - $r.T) -ge 200 } | Select-Object -First 1
    if ($w) { return $w }
    Start-Sleep -Milliseconds 500
  }
  return $null
}
function Find-Named($name) {
  foreach ($p in @(Get-Process -Name $exeName -ErrorAction SilentlyContinue)) {
    if ($p.MainWindowHandle -eq 0) { continue }
    try {
      $root = [System.Windows.Automation.AutomationElement]::FromHandle($p.MainWindowHandle)
      $cond = [System.Windows.Automation.PropertyCondition]::new([System.Windows.Automation.AutomationElement]::NameProperty, $name)
      $e = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
      if ($e) { return $e }
    } catch { }
  }
  return $null
}
function Wait-Named($name, $seconds) {
  $deadline = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $deadline) {
    $e = Find-Named $name
    if ($e) { return $e }
    Start-Sleep -Seconds 2
  }
  return $null
}
function Dump-Names($file) {
  $names = @()
  foreach ($p in @(Get-Process -Name $exeName -ErrorAction SilentlyContinue)) {
    if ($p.MainWindowHandle -eq 0) { continue }
    try {
      $root = [System.Windows.Automation.AutomationElement]::FromHandle($p.MainWindowHandle)
      $all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
      foreach ($e in $all) { try { $names += "$($e.Current.ControlType.ProgrammaticName) | $($e.Current.Name)" } catch { } }
    } catch { }
  }
  $names | Set-Content (Join-Path $Out $file)
}
function Stop-App {
  Get-Process -Name $exeName -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
  $deadline = (Get-Date).AddSeconds(30)
  while ((Get-Date) -lt $deadline -and (App-Pids)) { Start-Sleep -Milliseconds 500 }
  $dir = Join-Path $env:LOCALAPPDATA $product
  Get-Process | Where-Object { $_.Path -and $_.Path.StartsWith($dir) } | Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Seconds 2
}
function Front($main) {
  [W]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [void][W]::SetForegroundWindow($main); [W]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
  # Rest the pointer on the empty middle of the title bar so no hover lingers where a press landed.
  $r = [W]::Bounds($main)
  $mid = [int](($r.L + $r.R) / 2)
  foreach ($x in @(($mid - 60), ($mid - 30), $mid)) { [W]::MoveTo($x, $r.T + 20); Start-Sleep -Milliseconds 200 }
  Start-Sleep -Milliseconds 800
}
function Invoke-Named($name) {
  $e = Find-Named $name
  if (-not $e) { return $false }
  $e.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
  return $true
}

[Environment]::SetEnvironmentVariable('ANARLOG_DISABLE_SENTRY', '1', 'User')
$res = [UIntPtr]::Zero
[void][W]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$res)

$install = Start-Process $Installer -ArgumentList '/S' -Wait -PassThru
if ($install.ExitCode -ne 0) { throw "installer exited with $($install.ExitCode)" }
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) "$product.lnk"
$exe = Join-Path (Join-Path $env:LOCALAPPDATA $product) "$exeName.exe"
$print = Start-Process $exe -ArgumentList '--print-package' -Wait -PassThru -NoNewWindow -RedirectStandardOutput (Join-Path $Out 'print-package.json')
Get-Content (Join-Path $Out 'print-package.json')
python -I (Join-Path (Split-Path $Seed) 'build_sha.py') $exe @($env:EXPECT_SHAS -split ' ' | Where-Object { $_ }) 2>&1 | Tee-Object (Join-Path $Out 'build-sha.txt')

[W]::MoveTo($screen.Width - 1, $screen.Height - 1)
Start-Process explorer.exe -ArgumentList "`"$shortcut`""
$main = Main-Window 90
if (-not $main) { Shot 'no-window' $null; throw 'no app window on first launch' }
if (-not (Wait-Named 'Create account' 60)) { Write-Host '::warning::onboarding not seen on first launch' }
Shot 'first-launch' $main
Stop-App

$dbs = @(Get-ChildItem $env:APPDATA, $env:LOCALAPPDATA -Recurse -Depth 2 -Filter 'app.db' -File -ErrorAction SilentlyContinue | Where-Object { $_.DirectoryName -like '*com.hyprnote*' })
"databases: $($dbs.FullName -join ', ')" | Tee-Object -Append (Join-Path $Out 'windows.txt')
if ($dbs.Count -ne 1) { throw "expected one app.db, found $($dbs.Count)" }
python -I $Seed $dbs[0].FullName $Fixtures 2>&1 | Tee-Object (Join-Path $Out 'seed.txt')
if ($LASTEXITCODE -ne 0) { throw 'seeding failed' }

[W]::MoveTo($screen.Width - 1, $screen.Height - 1)
Start-Process explorer.exe -ArgumentList "`"$shortcut`""
$main = Main-Window 90
if (-not $main) { Shot 'no-window-2' $null; throw 'no app window on second launch' }
$toggle = Wait-Named 'Hide sidebar' 90
if (-not $toggle) { Dump-Names 'uia-home-failed.txt'; Shot 'home-failed' $main; throw 'Home with the sidebar did not render' }
Start-Sleep -Seconds 2
try { if (Invoke-Named 'Dismiss') { Write-Host 'dismissed the sign-in notice' } } catch { Write-Host "dismiss failed: $_" }
Start-Sleep -Seconds 2
Front $main
Shot 'expanded' $main
Dump-Names 'uia-expanded.txt'

$collapsed = $null
try {
  $toggle = Find-Named 'Hide sidebar'
  $toggle.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
  Write-Host 'invoked Hide sidebar through UIA'
  $collapsed = Wait-Named 'Show sidebar' 10
} catch { Write-Host "UIA invoke failed: $_" }
if (-not $collapsed) {
  Front $main
  [W]::keybd_event(0x11, 0, 0, [UIntPtr]::Zero); [W]::keybd_event(0xDC, 0, 0, [UIntPtr]::Zero)
  [W]::keybd_event(0xDC, 0, 2, [UIntPtr]::Zero); [W]::keybd_event(0x11, 0, 2, [UIntPtr]::Zero)
  Write-Host 'sent Ctrl+\'
  $collapsed = Wait-Named 'Show sidebar' 10
}
if (-not $collapsed) {
  $toggle = Find-Named 'Hide sidebar'
  if ($toggle) {
    $r = $toggle.Current.BoundingRectangle
    [W]::MoveTo([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2)); Start-Sleep -Milliseconds 300
    [W]::mouse_event(0x2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 100; [W]::mouse_event(0x4, 0, 0, 0, [UIntPtr]::Zero)
    Write-Host 'clicked Hide sidebar'
    $collapsed = Wait-Named 'Show sidebar' 10
  }
}
if (-not $collapsed) { Dump-Names 'uia-collapse-failed.txt'; Shot 'collapse-failed' $main; throw 'the sidebar did not collapse' }
Front $main
Start-Sleep -Seconds 2
Shot 'collapsed' $main
Stop-App
