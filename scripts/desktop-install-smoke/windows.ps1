# Installs the desktop NSIS installer silently and checks that the app launches from its Start menu
# shortcut without a console window, shows the first onboarding screen, moves when its title bar
# is dragged, and reports the expected package. Writes result.json and screenshots to -Out and
# exits non-zero when a check fails.
param(
  [Parameter(Mandatory)][string]$Installer,
  [Parameter(Mandatory)][string]$Channel,
  [Parameter(Mandatory)][string]$Version,
  [Parameter(Mandatory)][string]$Out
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
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int attr, out RECT r, int size);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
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
$result = [ordered]@{ channel = $Channel; version = $Version; failures = @() }
function Fail($message) { $script:result.failures += $message; Write-Host "::error::$message" }
function Shot($name) {
  $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
  $bmp.Save((Join-Path $Out "$name.png"))
  $g.Dispose(); $bmp.Dispose()
}
function Console-Windows { @([W]::All() | Where-Object { [W]::IsWindowVisible($_) -and [W]::Cls($_) -in $consoleClasses } | ForEach-Object { $_.ToInt64() }) }
function App-Pids { @(Get-Process -Name $exeName -ErrorAction SilentlyContinue | ForEach-Object { [uint32]$_.Id }) }
function Uia-Names {
  $names = @()
  foreach ($p in @(Get-Process -Name $exeName -ErrorAction SilentlyContinue)) {
    if ($p.MainWindowHandle -eq 0) { continue }
    # Elements can go away while the window lays out; the caller walks the tree again.
    try {
      $root = [System.Windows.Automation.AutomationElement]::FromHandle($p.MainWindowHandle)
      $all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    } catch { continue }
    foreach ($e in $all) { try { if ($e.Current.Name) { $names += $e.Current.Name } } catch { } }
  }
  $names
}
function Finish {
  $result | ConvertTo-Json -Depth 6 | Tee-Object (Join-Path $Out 'result.json')
  if ($result.failures.Count -gt 0) { exit 1 }
  exit 0
}

# Launches from Explorer inherit the user environment, so set it there and tell Explorer.
[Environment]::SetEnvironmentVariable('ANARLOG_DISABLE_SENTRY', '1', 'User')
$res = [UIntPtr]::Zero
[void][W]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$res)
$consolesBefore = Console-Windows

$install = Start-Process $Installer -ArgumentList '/S' -Wait -PassThru
$result.installExitCode = $install.ExitCode
$exe = Join-Path (Join-Path $env:LOCALAPPDATA $product) "$exeName.exe"
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) "$product.lnk"
if ($install.ExitCode -ne 0) { Fail "installer exited with $($install.ExitCode)" }
if (-not (Test-Path $exe)) { Fail "installer did not create $exe"; Finish }
if (-not (Test-Path $shortcut)) { Fail "installer did not create the Start menu shortcut $shortcut" }

$stdout = Join-Path $Out 'print-package.json'
$print = Start-Process $exe -ArgumentList '--print-package' -Wait -PassThru -NoNewWindow -RedirectStandardOutput $stdout
$package = $null
try { $package = Get-Content $stdout -Raw | ConvertFrom-Json } catch { }
$result.package = $package
if ($print.ExitCode -ne 0 -or -not $package) { Fail "--print-package exited with $($print.ExitCode) and printed no package" }
elseif ($package.channel -ne $Channel -or $package.version -ne $Version -or $package.bundle_type -ne 'Nsis' -or -not $package.resources -or -not (Test-Path -LiteralPath $package.resources -PathType Container)) {
  Fail "--print-package reported $($package | ConvertTo-Json -Compress), expected $Channel $Version Nsis with an existing resources directory"
}

Start-Process explorer.exe -ArgumentList "`"$shortcut`""
$main = $null
$deadline = (Get-Date).AddSeconds(90)
while ((Get-Date) -lt $deadline -and -not $main) {
  $pids = App-Pids
  $main = [W]::All() | Where-Object {
    ([W]::Pid($_) -in $pids) -and [W]::IsWindowVisible($_) -and ([W]::Cls($_) -notin $consoleClasses)
  } | Where-Object { $r = [W]::Bounds($_); ($r.R - $r.L) -ge 300 -and ($r.B - $r.T) -ge 200 } | Select-Object -First 1
  if (-not $main) { Start-Sleep -Milliseconds 500 }
}
if (-not $main) { Shot 'no-window'; Fail 'no app window appeared within 90 s of launching the Start menu shortcut'; Finish }

$welcome = $false
$deadline = (Get-Date).AddSeconds(60)
while ((Get-Date) -lt $deadline -and -not $welcome) {
  $names = @(Uia-Names)
  $welcome = $names -contains 'Create account'
  if (-not $welcome) { Start-Sleep -Seconds 2 }
}
$names | Set-Content (Join-Path $Out 'uia-names.txt')
Shot 'launched'
if (-not $welcome) { Fail "the first onboarding screen ('Create account') did not render within 60 s" }

$newConsoles = @(Console-Windows | Where-Object { $_ -notin $consolesBefore })
$result.newConsoleWindows = $newConsoles.Count
if ($newConsoles.Count -gt 0) { Fail "launching opened $($newConsoles.Count) console window(s)" }

[W]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [void][W]::SetForegroundWindow($main); [W]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 500
$moved = $false
foreach ($spot in @(@(0.45, 16), @(0.45, 24), @(0.6, 16), @(0.3, 16))) {
  $b0 = [W]::Bounds($main)
  $x = [int]($b0.L + ($b0.R - $b0.L) * $spot[0]); $y = $b0.T + $spot[1]
  [W]::MoveTo($x, $y); Start-Sleep -Milliseconds 300
  [W]::mouse_event(0x2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 250
  for ($i = 1; $i -le 12; $i++) { [W]::MoveTo($x + 12 * $i, $y + 8 * $i); Start-Sleep -Milliseconds 40 }
  Start-Sleep -Milliseconds 300
  [W]::mouse_event(0x4, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 900
  $b1 = [W]::Bounds($main)
  if (($b1.L -ne $b0.L) -or ($b1.T -ne $b0.T)) { $moved = $true; break }
}
Shot 'dragged'
$result.titleBarDragMovedWindow = $moved
if (-not $moved) { Fail 'dragging the title bar did not move the window' }
if (-not (App-Pids)) { Fail 'the app exited during the smoke test' }
Finish
