# Diagnostic only (ANAR-125): starts a recording against a loopback transcription endpoint, kills
# the app mid-recording, relaunches it, opens Settings and checks that a new recording starts.
param([string]$Exe, [string]$Out, [string]$Mode, [string]$Providers)
$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force $Out | Out-Null
$log = Join-Path $Out 'log.txt'
$checks = Join-Path $Out 'checks.txt'
Set-Content $checks ''
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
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
}
"@
[W]::SetProcessDPIAware() | Out-Null
$UIA = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]
$script:proc = $null
$script:hwnd = [IntPtr]::Zero
$script:started = $null

function Launch($tag) {
  $env:ANARLOG_DISABLE_SENTRY = '1'
  $env:RUST_LOG = 'info,ort=info'
  $script:proc = Start-Process -FilePath $Exe -PassThru -RedirectStandardOutput (Join-Path $Out "app-$tag.out") -RedirectStandardError (Join-Path $Out "app-$tag.log")
  $script:started = Get-Date
  $script:hwnd = [IntPtr]::Zero
  for ($i = 0; $i -lt 60; $i++) {
    Start-Sleep -Seconds 1
    $script:proc.Refresh()
    if ($script:proc.HasExited) { Note "$tag exited with $($script:proc.ExitCode)"; return $false }
    if ($script:proc.MainWindowHandle -ne [IntPtr]::Zero) { $script:hwnd = $script:proc.MainWindowHandle; break }
  }
  Note "$tag pid=$($script:proc.Id) hwnd=$($script:hwnd)"
  if ($script:hwnd -ne [IntPtr]::Zero) {
    [W]::MoveWindow($script:hwnd, 10, 10, 1000, 710, $true) | Out-Null
    Names | Out-Null
  }
  return ($script:hwnd -ne [IntPtr]::Zero)
}
function StopApp() {
  if ($script:proc -and -not $script:proc.HasExited) { Stop-Process -Id $script:proc.Id -Force -ErrorAction SilentlyContinue }
  Start-Sleep -Seconds 3
}
function Elapsed() { [int]((Get-Date) - $script:started).TotalSeconds }
function Shot($name) {
  [W]::SetForegroundWindow($script:hwnd) | Out-Null
  Start-Sleep -Seconds 1
  $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $g.Dispose()
  $r = New-Object W+RECT
  if ([W]::GetWindowRect($script:hwnd, [ref]$r)) {
    $rect = [System.Drawing.Rectangle]::FromLTRB([Math]::Max(0, $r.L), [Math]::Max(0, $r.T), [Math]::Min($b.Width, $r.R), [Math]::Min($b.Height, $r.B))
    if ($rect.Width -gt 0 -and $rect.Height -gt 0) { $bmp.Clone($rect, $bmp.PixelFormat).Save((Join-Path $Out "$name.png"), [System.Drawing.Imaging.ImageFormat]::Png) }
  }
  $bmp.Dispose()
  Note "shot $name at +$(Elapsed)s"
}
function Names() {
  try {
    $all = $UIA::FromHandle($script:hwnd).FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    return @($all | ForEach-Object { $_.Current.Name } | Where-Object { $_ })
  } catch { return @() }
}
function Dump($name) {
  $names = Names
  Set-Content (Join-Path $Out "uia-$name.txt") $names
  Note "uia $name`: $($names.Count) names"
  return $names
}
function Press($text, $seconds = 12) {
  $deadline = (Get-Date).AddSeconds($seconds)
  do {
    try {
      $all = $UIA::FromHandle($script:hwnd).FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
      foreach ($e in $all) {
        if ($e.Current.Name -ne $text) { continue }
        $pattern = $null
        if ($e.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
          $pattern.Invoke()
          return "invoked '$text'"
        }
      }
    } catch { Note "waiting for ${text}: $_" }
    Start-Sleep -Milliseconds 400
  } while ((Get-Date) -lt $deadline)
  return "not found"
}
function Recovery($tag) {
  $dir = (Get-Content (Join-Path $Out 'session.txt'))[1]
  $files = @(Get-ChildItem -Path $dir -File -ErrorAction SilentlyContinue)
  $lines = $files | ForEach-Object { "$($_.Name) $($_.Length) $($_.LastWriteTime.ToString('HH:mm:ss'))" }
  Set-Content (Join-Path $Out "recovery-$tag.txt") $lines
  Note "audio-recovery $tag`: $($files.Count) files: $($lines -join '; ')"
  return $files
}
function SettingsState($names) {
  if ($names -contains 'Loading settings…' -or ($names | Where-Object { $_ -like 'Loading settings*' })) { return 'loading' }
  if ($names | Where-Object { $_ -like '*did not start*' -or $_ -like '*failed to start*' }) { return 'failed' }
  if ($names -contains 'Search settings' -and $names -contains 'General' -and $names -contains 'Voice') { return 'loaded' }
  return 'unknown'
}

function RecordStarts($tag) {
  if ((Names) -contains 'Go home') {
    Note "press Go home: $(Press 'Go home')"
  }
  $new = Press 'New' 8
  Note "press New: $new"
  if ($new -notlike 'invoked*') {
    [W]::SetForegroundWindow($script:hwnd) | Out-Null
    [System.Windows.Forms.SendKeys]::SendWait('%f')
    Start-Sleep -Seconds 1
    [System.Windows.Forms.SendKeys]::SendWait('{ENTER}')
    Note 'sent File > New Note'
  }
  Start-Sleep -Seconds 3
  $record = Press 'Record'
  Note "press Record: $record"
  $deadline = (Get-Date).AddSeconds(30)
  while ((Get-Date) -lt $deadline) {
    if ((Names) -contains 'Stop') { Shot "record-$tag"; Dump "record-$tag" | Out-Null; return $true }
    Start-Sleep -Seconds 2
  }
  Shot "record-$tag"
  Dump "record-$tag" | Out-Null
  return $false
}
function Seed() { python -I (Join-Path $here 'seed.py') @args 2>&1 | Tee-Object -Append -FilePath (Join-Path $Out 'seed.txt') | Out-Host; return $LASTEXITCODE }

$exeInfo = Get-Item $Exe
Note "exe $($exeInfo.FullName) $($exeInfo.Length) bytes, mode $Mode"
Get-CimInstance Win32_SoundDevice -ErrorAction SilentlyContinue | ForEach-Object { Note "sound device: $($_.Name) ($($_.Status))" }
if (Launch 'first') { Start-Sleep -Seconds 12; Shot '00-first-launch' }
StopApp
$db = Get-ChildItem -Path $env:APPDATA, $env:LOCALAPPDATA -Recurse -Filter 'app.db' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $db) { Check 'seed' 'FAIL' 'no app.db after the first launch'; exit 1 }
Note "db=$($db.FullName)"
Seed settings $db.FullName 18089 | Out-Null
$mock = Start-Process -FilePath python -ArgumentList @('-I', (Join-Path $here 'mock_stt.py'), $Providers, '18089', (Join-Path $Out 'mock.log'), $Mode) -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 2

$recorded = $false
if (Launch 'record') {
  Start-Sleep -Seconds 6
  Shot '01-before-record'
  $recorded = RecordStarts 'baseline'
  if ($recorded) { Start-Sleep -Seconds 75; Shot '02-recording' }
}
StopApp
if ($recorded) { Check 'baseline-record' 'PASS' 'a recording started on a clean launch' } else { Check 'baseline-record' 'FAIL' 'a recording did not start on a clean launch, so record checks are inconclusive' }
if ((Seed pending $db.FullName $Out) -eq 0 -and @(Recovery 'killed' | Where-Object { $_.Extension -eq '.mp3' -and $_.Length -gt 0 }).Count -gt 0) {
  Check 'interrupted' 'PASS' 'a real marker and recorded audio survived the kill'
} else {
  Check 'interrupted' 'FAIL' 'no real interrupted recording'
  exit 1
}
$before = @(Select-String -Path (Join-Path $Out 'mock.log') -Pattern ' POST ' -ErrorAction SilentlyContinue).Count
New-Item -ItemType File -Path (Join-Path $Out 'mock.log.relaunched') | Out-Null

if (-not (Launch 'recover-1')) { Check 'launch' 'FAIL' 'no main window'; exit 1 }
Start-Sleep -Seconds 4
Shot '03-relaunch'
$pressed = Press 'Settings' 2
Note "press Settings: $pressed"
if ($pressed -notlike 'invoked*') { [System.Windows.Forms.SendKeys]::SendWait('^,'); Note 'sent Ctrl+,' }
Start-Sleep -Seconds 4
Shot '04-settings-early'
$early = SettingsState (Dump 'settings-early')
Recovery 'early' | Out-Null
while ((Elapsed) -lt 50) { Start-Sleep -Seconds 2 }
Shot '05-settings-50s'
$mid = SettingsState (Dump 'settings-50s')
while ((Elapsed) -lt 80) { Start-Sleep -Seconds 2 }
Shot '06-settings-80s'
$late = SettingsState (Dump 'settings-80s')
Recovery 'running' | Out-Null
Note "settings states: early=$early 50s=$mid 80s=$late"
if ($early -eq 'loaded' -and $mid -eq 'loaded' -and $late -eq 'loaded') { Check 'settings' 'PASS' "Settings loaded (early=$early, 50s=$mid, 80s=$late)" } else { Check 'settings' 'FAIL' "Settings did not load (early=$early, 50s=$mid, 80s=$late)" }
$after = @(Select-String -Path (Join-Path $Out 'mock.log') -Pattern ' POST ' -ErrorAction SilentlyContinue).Count
if ($after -gt $before) { Check 'recovery' 'PASS' 'relaunch reached the loopback provider' } else { Check 'recovery' 'FAIL' 'no recovery request on relaunch' }
$again = RecordStarts 'after-relaunch'
if ($again) { Check 'record-after-relaunch' 'PASS' 'a new recording started after the relaunch' }
elseif ($recorded) { Check 'record-after-relaunch' 'FAIL' 'a new recording did not start after the relaunch' }
else { Check 'record-after-relaunch' 'INCONCLUSIVE' 'no recording started on this runner, even on a clean launch' }
StopApp
$afterKill = Recovery 'after-kill'
Note "after kill: $(@($afterKill | Where-Object { $_.Name -like 'anarlog_channel*' }).Count) anarlog_channel files"

if (Launch 'recover-2') {
  Start-Sleep -Seconds 90
  Shot '07-relaunch-90s'
  Dump 'relaunch-90s' | Out-Null
  StopApp
}
$final = Recovery 'final'
$leaked = @($final | Where-Object { $_.Name -like 'anarlog_channel*' })
if ($leaked.Count -gt 0) { Check 'temp-files' 'FAIL' "$($leaked.Count) anarlog_channel files left in audio-recovery" } else { Check 'temp-files' 'PASS' 'no anarlog_channel files left' }
Note "audio-recovery files left: $(@($final).Count)"
Stop-Process -Id $mock.Id -Force -ErrorAction SilentlyContinue
Get-Content $checks
exit 0
