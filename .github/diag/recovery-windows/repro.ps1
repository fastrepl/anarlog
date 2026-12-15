# Diagnostic only (ANAR-125): seeds an interrupted recording (pending marker + 60 s stereo chunk) the
# way a force quit leaves it, starts the app against a loopback transcription endpoint, opens
# Settings and records what startup recovery does: screenshots, UI tree, the audio-recovery folder
# and the app's log, before and after a kill and relaunch.
#
#   repro.ps1 <exe> <out-dir> <audio.wav> <mode: words|stall>
param([string]$Exe, [string]$Out, [string]$Audio, [string]$Mode)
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
  if ($script:hwnd -ne [IntPtr]::Zero) { [W]::MoveWindow($script:hwnd, 20, 20, 1200, 800, $true) | Out-Null }
  return ($script:hwnd -ne [IntPtr]::Zero)
}
function Kill() {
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
function Press($text) {
  try {
    $all = $UIA::FromHandle($script:hwnd).FindAll($Scope::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    foreach ($e in $all) {
      if ($e.Current.Name -eq $text) {
        try { $e.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke(); return "invoked '$text'" } catch { return "found '$text' but no invoke: $_" }
      }
    }
  } catch { return "uia failed: $_" }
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
  return 'other'
}

$exeInfo = Get-Item $Exe
Note "exe $($exeInfo.FullName) $($exeInfo.Length) bytes, mode $Mode"
if (Launch 'first') { Start-Sleep -Seconds 12; Shot '00-first-launch' }
Kill
$db = Get-ChildItem -Path $env:APPDATA, $env:LOCALAPPDATA -Recurse -Filter 'app.db' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $db) { Check 'seed' 'FAIL' 'no app.db after the first launch'; exit 1 }
Note "db=$($db.FullName)"
python -I (Join-Path $here 'seed.py') $db.FullName $Audio 18089 $Out 2>&1 | Tee-Object -FilePath (Join-Path $Out 'seed.txt')
$mock = Start-Process -FilePath python -ArgumentList @('-I', (Join-Path $here 'mock_stt.py'), '18089', (Join-Path $Out 'mock.log'), $Mode) -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 2
Recovery 'seeded' | Out-Null

if (-not (Launch 'recover-1')) { Check 'launch' 'FAIL' 'no main window'; exit 1 }
Start-Sleep -Seconds 4
Shot '01-home'
$pressed = Press 'Settings'
Note "press Settings: $pressed"
if ($pressed -notlike 'invoked*') { [System.Windows.Forms.SendKeys]::SendWait('^,'); Note 'sent Ctrl+,' }
Start-Sleep -Seconds 4
Shot '02-settings-early'
$early = SettingsState (Dump 'settings-early')
Recovery 'early' | Out-Null
while ((Elapsed) -lt 50) { Start-Sleep -Seconds 2 }
Shot '03-settings-50s'
$mid = SettingsState (Dump 'settings-50s')
while ((Elapsed) -lt 80) { Start-Sleep -Seconds 2 }
Shot '04-settings-80s'
$late = SettingsState (Dump 'settings-80s')
$during = Recovery 'running'
Note "settings states: early=$early 50s=$mid 80s=$late"
if ($mid -eq 'loading' -or $late -ne 'other') { Check 'settings' 'FAIL' "Settings did not load (early=$early, 50s=$mid, 80s=$late)" } else { Check 'settings' 'PASS' "Settings loaded (early=$early, 50s=$mid, 80s=$late)" }
Kill
$afterKill = Recovery 'after-kill'
$channelFiles = @($afterKill | Where-Object { $_.Name -like 'anarlog_channel*' })
Note "after kill: $($channelFiles.Count) anarlog_channel files"

if (Launch 'recover-2') {
  Start-Sleep -Seconds 40
  Shot '05-relaunch-40s'
  Dump 'relaunch-40s' | Out-Null
  Kill
}
$final = Recovery 'final'
$leaked = @($final | Where-Object { $_.Name -like 'anarlog_channel*' })
$chunks = @($final | Where-Object { $_.Name -like '*.mp3' })
if ($leaked.Count -gt 0) { Check 'temp-files' 'FAIL' "$($leaked.Count) anarlog_channel files left in audio-recovery" } else { Check 'temp-files' 'PASS' 'no anarlog_channel files left' }
Note "chunks left: $($chunks.Count)"
Stop-Process -Id $mock.Id -Force -ErrorAction SilentlyContinue
Get-Content $checks
exit 0
