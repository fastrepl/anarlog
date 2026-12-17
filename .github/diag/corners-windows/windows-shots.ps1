param([string]$Exe, [string]$Out, [string]$Fixtures, [string]$Seed)
$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force $Out | Out-Null
$log = Join-Path $Out 'log.txt'
$checks = Join-Path $Out 'checks.txt'
Set-Content $checks ''
function Note($text) { $line = "$(Get-Date -Format HH:mm:ss) $text"; Write-Host $line; Add-Content $log $line }
function Check($name, $verdict, $detail) { Note "CHECK $verdict ${name}: $detail"; Add-Content $checks "$verdict ${name}: $detail" }

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class W {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int ht, bool r);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint x, uint y, uint d, UIntPtr e);
}
"@
[W]::SetProcessDPIAware() | Out-Null
$UIA = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]

$script:proc = $null
$script:hwnd = [IntPtr]::Zero

function Launch($tag) {
  $env:ANARLOG_DISABLE_SENTRY = '1'
  $script:proc = Start-Process -FilePath $Exe -PassThru -RedirectStandardOutput (Join-Path $Out "app-$tag.log") -RedirectStandardError (Join-Path $Out "app-$tag.err")
  $script:hwnd = [IntPtr]::Zero
  for ($i = 0; $i -lt 60; $i++) {
    Start-Sleep -Seconds 1
    $script:proc.Refresh()
    if ($script:proc.HasExited) { Note "$tag exited with $($script:proc.ExitCode)"; return $false }
    if ($script:proc.MainWindowHandle -ne [IntPtr]::Zero) { $script:hwnd = $script:proc.MainWindowHandle; break }
  }
  Note "$tag pid=$($script:proc.Id) hwnd=$($script:hwnd)"
  return ($script:hwnd -ne [IntPtr]::Zero)
}
function Quit() {
  if ($script:proc -and -not $script:proc.HasExited) { Stop-Process -Id $script:proc.Id -Force -ErrorAction SilentlyContinue }
  Start-Sleep -Seconds 3
}
function Front() { [W]::SetForegroundWindow($script:hwnd) | Out-Null; Start-Sleep -Milliseconds 500 }
function Shot($name) {
  Front
  Start-Sleep -Seconds 2
  $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $g.Dispose()
  $bmp.Save((Join-Path $Out "$name-screen.png"), [System.Drawing.Imaging.ImageFormat]::Png)
  $r = New-Object W+RECT
  if ([W]::GetWindowRect($script:hwnd, [ref]$r)) {
    $rect = [System.Drawing.Rectangle]::FromLTRB([Math]::Max(0, $r.L), [Math]::Max(0, $r.T), [Math]::Min($b.Width, $r.R), [Math]::Min($b.Height, $r.B))
    Note "$name window $($r.L),$($r.T) $($r.R - $r.L)x$($r.B - $r.T)"
    if ($rect.Width -gt 0 -and $rect.Height -gt 0) {
      $bmp.Clone($rect, $bmp.PixelFormat).Save((Join-Path $Out "$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    }
  }
  $bmp.Dispose()
}
function Root() { $UIA::FromHandle($script:hwnd) }
function FindNamed($text, [switch]$Contains) {
  try {
    $all = (Root).FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
  } catch { Note "UIA FindAll failed: $_"; return $null }
  foreach ($e in $all) {
    $n = $e.Current.Name
    if ($Contains) { if ($n -and $n.Contains($text)) { return $e } } elseif ($n -eq $text) { return $e }
  }
  return $null
}
function Dump($name) {
  try {
    $all = (Root).FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    $lines = foreach ($e in $all) { "$($e.Current.ControlType.ProgrammaticName)`t$($e.Current.Name)`t$($e.Current.BoundingRectangle)" }
    Set-Content (Join-Path $Out "uia-$name.txt") $lines
    Note "uia dump ${name}: $($all.Count) elements"
  } catch { Note "uia dump $name failed: $_" }
}
function ClickAt($x, $y) {
  [W]::SetCursorPos([int]$x, [int]$y) | Out-Null
  Start-Sleep -Milliseconds 200
  [W]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 60
  [W]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
}
function Press($text, [switch]$Contains) {
  $e = FindNamed $text -Contains:$Contains
  if (-not $e) { return "not found" }
  try {
    $e.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    return "invoked '$($e.Current.Name)'"
  } catch {
    $r = $e.Current.BoundingRectangle
    if ($r.Width -gt 0) { Front; ClickAt ($r.X + $r.Width / 2) ($r.Y + $r.Height / 2); return "clicked '$($e.Current.Name)' at $r" }
    return "found '$($e.Current.Name)' but could not press it"
  }
}
function SetTheme($dark) {
  $key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize'
  New-Item -Path $key -Force -ErrorAction SilentlyContinue | Out-Null
  $value = if ($dark) { 0 } else { 1 }
  Set-ItemProperty -Path $key -Name AppsUseLightTheme -Value $value -Type DWord
  Set-ItemProperty -Path $key -Name SystemUsesLightTheme -Value $value -Type DWord
}

$b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
Note "screen $($b.Width)x$($b.Height)"
$exeInfo = Get-Item $Exe
Note "exe $($exeInfo.FullName) $($exeInfo.Length) bytes"

SetTheme $false
if (Launch 'first') { Start-Sleep -Seconds 10; Shot 'first-launch' }
Quit
$db = Get-ChildItem -Path $env:APPDATA, $env:LOCALAPPDATA -Recurse -Filter 'app.db' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $db) { Check 'seed' 'FAIL' 'no app.db after the first launch'; exit 1 }
Note "db=$($db.FullName)"
python -I $Seed $db.FullName $Fixtures 2>&1 | Tee-Object -FilePath (Join-Path $Out 'seed.txt')

foreach ($theme in @('light', 'dark')) {
  SetTheme ($theme -eq 'dark')
  if (-not (Launch $theme)) { Check "$theme-launch" 'FAIL' 'no main window'; continue }
  Start-Sleep -Seconds 8
  [W]::MoveWindow($script:hwnd, 12, 12, 980, 690, $true) | Out-Null
  Start-Sleep -Seconds 3
  Dump "$theme-home"
  Shot "home-$theme"
  $pressed = Press 'Design standup' -Contains
  if ($pressed -eq 'not found') { $pressed = Press 'Weekly product sync' -Contains }
  Note "press note: $pressed"
  Start-Sleep -Seconds 4
  Dump "$theme-note"
  Shot "note-$theme"
  $pressed = Press 'More'
  Note "press More: $pressed"
  Start-Sleep -Seconds 2
  if (FindNamed 'Move to') { Check "$theme-more" 'PASS' 'the More menu opened' } else { Check "$theme-more" 'FAIL' "no 'Move to' after pressing More ($pressed)" }
  Shot "more-$theme"
  Dump "$theme-more"
  $pressed = Press 'Open in New Window' -Contains
  Note "press open: $pressed"
  Start-Sleep -Seconds 5
  $windows = $UIA::RootElement.FindAll($Scope::Children, [System.Windows.Automation.Condition]::TrueCondition)
  $other = $windows | Where-Object { $_.Current.ProcessId -eq $script:proc.Id -and $_.Current.NativeWindowHandle -ne $script:hwnd.ToInt32() -and $_.Current.BoundingRectangle.Width -gt 400 } | Select-Object -First 1
  if ($other) {
    $script:hwnd = [IntPtr]$other.Current.NativeWindowHandle
    [W]::MoveWindow($script:hwnd, 42, 42, 780, 660, $true) | Out-Null
    Shot "standalone-$theme"
    Dump "$theme-standalone"
    Check "$theme-standalone" 'PASS' 'found second window'
  } else {
    Shot "missing-$theme"
    Check "$theme-standalone" 'FAIL' 'no second window'
  }
  Quit
}
SetTheme $false
Get-Content $checks
if (Select-String -Path $checks -Pattern '^FAIL' -Quiet) { exit 1 }
exit 0
