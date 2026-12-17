# Diagnostic only (diag/native-menus-verify): runs a desktop build on the Windows runner,
# right-clicks its context menus on Home (a note row and an Upcoming event row), Templates and
# Contacts, and shoots each open menu. Checks whether each menu is a Win32 popup menu (class
# #32768, candidate) or the drawn one (control), that a row picked in the menu runs its action,
# and, with the candidate's diag logging, that the main thread keeps working while a menu is open.
param(
  [Parameter(Mandatory)][string]$Exe,
  [Parameter(Mandatory)][string]$Out,
  [Parameter(Mandatory)][string]$Fixtures,
  [Parameter(Mandatory)][string]$Target
)
$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force $Out | Out-Null
$here = $PSScriptRoot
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
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint f);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  public static List<IntPtr> All() { var l = new List<IntPtr>(); EnumWindows((h, p) => { l.Add(h); return true; }, IntPtr.Zero); return l; }
  public static string Cls(IntPtr h) { var s = new StringBuilder(256); GetClassName(h, s, 256); return s.ToString(); }
  public static uint Pid(IntPtr h) { uint p; GetWindowThreadProcessId(h, out p); return p; }
  public static RECT Bounds(IntPtr h) { RECT r; GetWindowRect(h, out r); return r; }
}
'@
$checks = Join-Path $Out 'checks.txt'
Set-Content $checks ''
function Note($m) { "$(Get-Date -Format HH:mm:ss) $m" | Tee-Object -Append (Join-Path $Out 'log.txt') }
function Check($name, $verdict, $detail) { Note "CHECK $verdict ${name}: $detail"; Add-Content $checks "$verdict ${name}: $detail" }
function NowMs { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() }
function Shot($name) {
  $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height)
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size)
  $bmp.Save((Join-Path $Out "$name.png"))
  $g.Dispose(); $bmp.Dispose()
}
function Key($vk) { [W]::keybd_event($vk, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60; [W]::keybd_event($vk, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 250 }
function RightClick($x, $y) {
  [void][W]::SetCursorPos($x, $y); Start-Sleep -Milliseconds 300
  [W]::mouse_event(0x8, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80
  [W]::mouse_event(0x10, 0, 0, 0, [UIntPtr]::Zero)
}
function Windows-Of($procId) { @([W]::All() | Where-Object { [W]::Pid($_) -eq $procId -and [W]::IsWindowVisible($_) }) }
function Main-Window($procId) {
  Windows-Of $procId | Where-Object { [W]::Cls($_) -ne '#32768' } | Where-Object { $r = [W]::Bounds($_); ($r.R - $r.L) -ge 300 -and ($r.B - $r.T) -ge 200 } | Sort-Object { $r = [W]::Bounds($_); - (($r.R - $r.L) * ($r.B - $r.T)) } | Select-Object -First 1
}
function Popup-Menus($procId) { @(Windows-Of $procId | Where-Object { [W]::Cls($_) -eq '#32768' }) }
function Elements($hwnd) {
  try {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
    @($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition))
  } catch { Note "UIA failed: $_"; @() }
}
function Has-Name($hwnd, $text) { [bool](Elements $hwnd | Where-Object { $_.Current.Name -eq $text } | Select-Object -First 1) }
# The largest row-sized element whose name contains $text: x y w h in screen pixels.
# Only rows whose centre is on screen inside the window, so a click never lands on the taskbar.
function Find-Row($hwnd, $text) {
  $win = [W]::Bounds($hwnd)
  $work = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
  $rows = @(Elements $hwnd | Where-Object { $_.Current.Name -like "*$text*" } | ForEach-Object { $_.Current.BoundingRectangle } | Where-Object { $_.Width -gt 0 -and $_.Height -ge 12 -and $_.Height -le 120 } | Where-Object {
    $cx = $_.X + $_.Width / 2; $cy = $_.Y + $_.Height / 2
    $cx -gt $win.L -and $cx -lt $win.R -and $cy -gt $win.T -and $cy -lt $win.B -and $cy -lt $work.Bottom -and $cx -lt $work.Right
  })
  if ($rows.Count -eq 0) { return $null }
  $rows | Sort-Object { - ($_.Width * $_.Height) } | Select-Object -First 1
}
function Launch($name, $diag) {
  $env:ANARLOG_DISABLE_SENTRY = '1'
  if ($diag) { $env:ANARLOG_DIAG_TICKS = '1' } else { Remove-Item Env:ANARLOG_DIAG_TICKS -ErrorAction SilentlyContinue }
  Start-Process $Exe -WorkingDirectory (Split-Path $Exe) -RedirectStandardError (Join-Path $Out "app-$name.log") -RedirectStandardOutput (Join-Path $Out "app-$name.out.log") -PassThru
}
function Wait-Main($proc, $seconds) {
  $deadline = (Get-Date).AddSeconds($seconds)
  while ((Get-Date) -lt $deadline) {
    $main = Main-Window $proc.Id
    if ($main) { return $main }
    Start-Sleep -Milliseconds 500
  }
  $null
}
function Front($main) { [W]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [void][W]::SetForegroundWindow($main); [W]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 500 }
$expected = if ($Target -eq 'candidate') { 'native' } else { 'drawn' }
# Right-clicks the row, shoots the open menu and judges it. Leaves the menu open; returns the row.
function Menu-Check($name, $label, $item) {
  Front $script:main
  $row = $null
  foreach ($try in 1..5) {
    $row = Find-Row $script:main $label
    if ($row) { break }
    Start-Sleep -Seconds 2
  }
  if (-not $row) { Shot "$name-no-row"; Check $name SKIP "no row like '$label'"; return $null }
  $x = [int]($row.X + $row.Width / 2); $y = [int]($row.Y + $row.Height / 2)
  RightClick $x $y
  Start-Sleep -Milliseconds 1500
  Shot $name
  $popups = Popup-Menus $script:proc.Id
  $drawn = Has-Name $script:main $item
  $kind = if ($popups.Count -gt 0 -and -not $drawn) { 'native' } elseif ($drawn) { 'drawn' } else { 'none' }
  $detail = "right-click at ($x,$y) on '$label': $($popups.Count) Win32 popup menu windows, drawn '$item': $drawn"
  if ($kind -eq $expected) { Check $name PASS "opened the $kind menu; $detail" } else { Check $name FAIL "opened $kind, expected $expected; $detail" }
  $row
}
function Close-Menu { Key 0x1B; Start-Sleep -Milliseconds 1200 }
function Click-Row($r) {
  [void][W]::SetCursorPos([int]($r.X + $r.Width/2), [int]($r.Y + $r.Height/2))
  Start-Sleep -Milliseconds 300
  [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 80
  [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 900
}
function Check-Dismiss($note) {
  if (-not $note) { Check record-dismiss FAIL 'no note window'; return }
  Front $note
  $memo = Find-Row $note 'Memos'
  $record = Find-Row $note 'Record'
  if (-not $memo -or -not $record) {
    Shot 'missing-record-or-memo'
    Check record-dismiss FAIL "Memos=$memo Record=$record"
    return
  }
  Click-Row $memo
  RightClick ([int]($memo.X+$memo.Width/2)) ([int]($memo.Y+$memo.Height/2))
  Start-Sleep -Seconds 1
  Shot 'memo-over-record'
  if (-not @(Popup-Menus $script:proc.Id).Count) { Check record-dismiss FAIL 'no menu'; return }
  Click-Row $record
  $count = @(Select-String -Path (Join-Path $Out 'app-second.log') -Pattern 'diag record-button').Count
  if ($count -eq 0 -and @(Popup-Menus $script:proc.Id).Count -eq 0) { Check record-dismiss PASS 'no click-through' } else { Check record-dismiss FAIL "record events=$count" }
  Click-Row $record
  $after = @(Select-String -Path (Join-Path $Out 'app-second.log') -Pattern 'diag record-button').Count
  if ($after -eq 1) { Check record-click PASS 'one intentional button action' } else { Check record-click FAIL "record events=$after" }
}
function Switch-Theme($theme) {
  $flag = Join-Path ([IO.Path]::GetTempPath()) 'anarlog-diag-theme'
  Set-Content -Path $flag -Value $theme -Encoding ascii
  foreach ($i in 1..20) {
    Start-Sleep -Milliseconds 200
    if (-not (Test-Path $flag)) { break }
  }
  if (Test-Path $flag) { Check theme FAIL "did not process $theme" }
  Start-Sleep -Seconds 2
}
function Check-Theme($name, $theme) {
  Switch-Theme $theme
  if (Menu-Check $name 'Weekly team sync' 'Duplicate') {
    $p = @(Popup-Menus $script:proc.Id)[0]
    if ($p) {
      $r = [W]::Bounds($p)
      $bmp = [System.Drawing.Bitmap]::FromFile((Join-Path $Out "$name.png"))
      $brightness = @()
      for ($x = $r.L + 7; $x -lt $r.R - 7; $x += 4) {
        for ($y = $r.T + 7; $y -lt $r.B - 7; $y += 4) {
          $brightness += $bmp.GetPixel($x, $y).GetBrightness()
        }
      }
      $bmp.Dispose()
      $value = ($brightness | Measure-Object -Average).Average
      $ok = if ($theme -eq 'dark') { $value -lt 0.4 } else { $value -gt 0.65 }
      $detail = "pid=$($script:proc.Id) theme=$theme mean=$value"
      if ($ok) { Check "$name-pixels" PASS $detail } else { Check "$name-pixels" FAIL $detail }
      Key 0x28
      Shot "$name-highlight"
    }
    Close-Menu
  } else { Check $name FAIL "menu unavailable" }
}
function Open-Page($page) {
  Front $script:main
  [W]::keybd_event(0x11, 0, 0, [UIntPtr]::Zero); Key 0x4B; [W]::keybd_event(0x11, 0, 2, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 1500
  [System.Windows.Forms.SendKeys]::SendWait($page)
  Start-Sleep -Milliseconds 1500
  Key 0x0D
  Start-Sleep -Seconds 3
}

Note "target=$Target exe=$Exe screen $([W]::GetSystemMetrics(0))x$([W]::GetSystemMetrics(1))"
$proc = Launch 'first' $false
$main = Wait-Main $proc 90
Start-Sleep -Seconds 10
Shot 'first-launch'
Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 3
$db = Get-ChildItem $env:APPDATA, $env:LOCALAPPDATA -Recurse -Filter app.db -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
Note "db=$($db.FullName)"
python -I (Join-Path $here '..\macos\seed_home.py') $db.FullName $Fixtures | Tee-Object -Append (Join-Path $Out 'seed.txt')
python -I -c "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.executescript(open(sys.argv[2], encoding='utf-8').read()); c.commit()" $db.FullName (Join-Path $here 'seed_menus.sql')

$proc = Launch 'second' $true
$main = Wait-Main $proc 90
if (-not $main) { Shot 'home-failed'; Check home FAIL 'no main window'; exit 1 }
Start-Sleep -Seconds 12
[void][W]::SetWindowPos($main, [IntPtr]::Zero, 40, 40, 1200, 800, 0x4)
Start-Sleep -Seconds 2
Front $main
Shot 'home'

# Today's note: the runner's 1024x768 screen leaves Yesterday's rows under the taskbar.
$row = Menu-Check 'home-note' 'Design standup' 'Open in New Window'
if ($row) {
  Close-Menu
  $before = @(Windows-Of $proc.Id | Where-Object { [W]::Cls($_) -ne '#32768' }).Count
  RightClick ([int]($row.X + $row.Width / 2)) ([int]($row.Y + $row.Height / 2))
  Start-Sleep -Milliseconds 1500
  if ($Target -eq 'candidate') { Key 0x28 }
  Key 0x0D
  Start-Sleep -Seconds 4
  Shot 'home-note-picked'
  $after = @(Windows-Of $proc.Id | Where-Object { [W]::Cls($_) -ne '#32768' }).Count
  if ($after -eq $before + 1) { Check home-note-pick PASS "Open in New Window from the menu opened a window: $before -> $after" } else { Check home-note-pick FAIL "Open in New Window from the menu: windows $before -> $after" }
  if ($after -gt $before) {
    $second = Windows-Of $proc.Id | Where-Object { $_ -ne $main -and ([W]::Bounds($_).R - [W]::Bounds($_).L) -gt 350 } | Select-Object -First 1
    Check-Dismiss $second
  }
  if ($after -gt $before) { [W]::keybd_event(0x11, 0, 0, [UIntPtr]::Zero); Key 0x57; [W]::keybd_event(0x11, 0, 2, [UIntPtr]::Zero); Start-Sleep -Seconds 2 }
}

if (Menu-Check 'upcoming-event' 'Roadmap review' 'Delete Event') { Close-Menu }

Open-Page 'Templates'
Shot 'templates'
if (Menu-Check 'templates' 'Weekly team sync' 'Duplicate') {
  if ($Target -eq 'candidate') {
    $t0 = NowMs
    Start-Sleep -Milliseconds 2500; Shot 'templates-held-1'
    Start-Sleep -Milliseconds 2500; Shot 'templates-held-2'
    $t1 = NowMs
    Close-Menu
    Start-Sleep -Seconds 4
    $verdict = python -I (Join-Path $here '..\macos\live.py') (Join-Path $Out 'app-second.log') $t0 $t1
    Note "templates-live: $verdict"
    if ("$verdict" -like 'PASS*') { Check templates-live PASS ("$verdict".Substring(5)) } else { Check templates-live FAIL "$verdict" }
  } else { Close-Menu }
}
Check-Theme 'templates-light' 'light'
Check-Theme 'templates-dark' 'dark'
Check-Theme 'templates-light-again' 'light'
Check-Theme 'templates-dark-again' 'dark'

Open-Page 'Contacts'
Shot 'contacts'
if (Menu-Check 'contacts' 'Northwind Traders' 'Delete Organization') { Close-Menu }
Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 3

$personalize = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize'
if (-not (Test-Path $personalize)) { New-Item -Path $personalize | Out-Null }
Set-ItemProperty -Path $personalize -Name AppsUseLightTheme -Value 0 -Type DWord
$proc = Launch 'dark' $true
$main = Wait-Main $proc 90
if ($main) {
  Start-Sleep -Seconds 10
  [void][W]::SetWindowPos($main, [IntPtr]::Zero, 40, 40, 1200, 800, 0x4)
  Start-Sleep -Seconds 2
  Open-Page 'Templates'
  if (Menu-Check 'templates-dark-system' 'Weekly team sync' 'Duplicate') { Close-Menu }
  Check-Theme 'templates-dark-system-app-light' 'light'
  Check-Theme 'templates-dark-system-app-dark' 'dark'
} else { Check templates-dark SKIP 'no main window in dark mode' }
Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue

Add-Content $env:GITHUB_STEP_SUMMARY "### $Target`n"
Get-Content $checks | Where-Object { $_ } | ForEach-Object { Add-Content $env:GITHUB_STEP_SUMMARY "- $_" }
if (Select-String -Path $checks -Pattern '^FAIL' -Quiet) { exit 1 }
exit 0
