# Quiet-update proof on a hosted Windows runner. Explore mode drives an installed build through
# onboarding, Settings, a recording and the quit confirmation, dumping the UIA tree at each step.
# Prove mode installs build A, serves build B from the local HTTPS feed, and walks the scenarios.
param(
  [Parameter(Mandatory)][ValidateSet('explore', 'prove')][string]$Mode,
  [Parameter(Mandatory)][string]$InstallerA,
  [string]$InstallerB = '',
  [Parameter(Mandatory)][string]$Channel,
  [string]$VersionA = '',
  [string]$VersionB = '',
  [Parameter(Mandatory)][string]$Out,
  [string]$FeedUrl = ''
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
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr SendMessageTimeout(IntPtr h, uint msg, UIntPtr w, string l, uint flags, uint timeout, out UIntPtr res);
  public static List<IntPtr> All() { var l = new List<IntPtr>(); EnumWindows((h, p) => { l.Add(h); return true; }, IntPtr.Zero); return l; }
  public static string Cls(IntPtr h) { var s = new StringBuilder(256); GetClassName(h, s, 256); return s.ToString(); }
  public static string Title(IntPtr h) { var s = new StringBuilder(512); GetWindowText(h, s, 512); return s.ToString(); }
  public static uint Pid(IntPtr h) { uint p; GetWindowThreadProcessId(h, out p); return p; }
  public static RECT Bounds(IntPtr h) { RECT r; GetWindowRect(h, out r); return r; }
}
'@

$product = if ($Channel -eq 'stable') { 'Anarlog' } else { "Anarlog $((Get-Culture).TextInfo.ToTitleCase($Channel))" }
$exeName = if ($Channel -eq 'stable') { 'anarlog' } else { "anarlog-$Channel" }
$identifier = "com.hyprnote.$Channel"
$installDir = Join-Path $env:LOCALAPPDATA $product
$exe = Join-Path $installDir "$exeName.exe"
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) "$product.lnk"
$pendingDir = Join-Path (Join-Path $env:LOCALAPPDATA $identifier) 'pending-update'
$timeline = Join-Path $Out 'timeline.txt'
$result = [ordered]@{ mode = $Mode; channel = $Channel; versionA = $VersionA; versionB = $VersionB; checks = [ordered]@{} }
$toastPattern = 'ready to install|is available|Downloading|Download update|Restart to update|What.s new in'

function Note($message) { $line = "$(Get-Date -Format 'HH:mm:ss.fff') $message"; Write-Host $line; Add-Content $timeline $line }
function Check($name, $ok, $detail) {
  $result.checks[$name] = [ordered]@{ pass = [bool]$ok; detail = "$detail" }
  Note ("CHECK {0} {1}: {2}" -f $(if ($ok) { 'PASS' } else { 'FAIL' }), $name, $detail)
}
function Shot($name) {
  try {
    $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
    $bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height); $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size); $bmp.Save((Join-Path $Out "$name.png")); $g.Dispose(); $bmp.Dispose()
  } catch { Note "screenshot $name failed: $_" }
}
function App-Procs { @(Get-Process -Name $exeName -ErrorAction SilentlyContinue) }
function App-Pids { @(App-Procs | ForEach-Object { [uint32]$_.Id }) }
function Installed-Version {
  $entry = Get-ChildItem 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall' -ErrorAction SilentlyContinue |
    ForEach-Object { Get-ItemProperty $_.PSPath } | Where-Object { $_.DisplayName -eq $product } | Select-Object -First 1
  if ($entry) { $entry.DisplayVersion } else { $null }
}
function Package-Version($path) {
  if (-not $path -or -not (Test-Path $path)) { return 'missing' }
  $tmp = Join-Path $env:RUNNER_TEMP "print-package-$([guid]::NewGuid()).json"
  try {
    $null = Start-Process $path -ArgumentList '--print-package' -Wait -PassThru -NoNewWindow -RedirectStandardOutput $tmp
    ((Get-Content $tmp -Raw) | ConvertFrom-Json).version
  } catch { "error: $_" } finally { Remove-Item $tmp -ErrorAction SilentlyContinue }
}
function Pending { if (Test-Path $pendingDir) { @(Get-ChildItem $pendingDir -File | ForEach-Object { "$($_.Name) ($($_.Length) bytes)" }) -join ', ' } else { '' } }
function Related-Procs {
  @(Get-CimInstance Win32_Process | Where-Object { $_.Name -match 'anarlog|installer|setup|Au_' } |
    ForEach-Object { "$($_.Name)#$($_.ProcessId) [$($_.CommandLine)]" })
}
function State($label) {
  $procs = (Related-Procs) -join '; '
  Note "STATE $label installed=$(Installed-Version) pending=[$(Pending)] procs=[$procs]"
}
function App-Windows([switch]$All) {
  $pids = App-Pids
  @([W]::All() | Where-Object { ([W]::Pid($_) -in $pids) -and ($All -or [W]::IsWindowVisible($_)) } | ForEach-Object {
    $r = [W]::Bounds($_)
    [pscustomobject]@{ hwnd = $_.ToInt64(); pid = [W]::Pid($_); visible = [W]::IsWindowVisible($_); cls = [W]::Cls($_); title = [W]::Title($_); w = $r.R - $r.L; h = $r.B - $r.T }
  })
}
function Main-Window {
  App-Windows | Where-Object { $_.w -ge 300 -and $_.h -ge 200 } | Sort-Object { - $_.w * $_.h } | Select-Object -First 1
}
function Uia-Elements {
  $out = @()
  foreach ($win in @(App-Windows)) {
    try {
      $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]$win.hwnd)
      $all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
      foreach ($e in $all) {
        $n = $e.Current.Name
        if ($n) { $out += [pscustomobject]@{ name = $n; type = $e.Current.ControlType.ProgrammaticName; el = $e; hwnd = $win.hwnd; cls = $win.cls } }
      }
    } catch { }
  }
  $out
}
function Dump($label) {
  $names = @(Uia-Elements | ForEach-Object { "$($_.cls) | $($_.type) | $($_.name)" })
  $names | Set-Content (Join-Path $Out "uia-$label.txt")
  Note "uia $label : $($names.Count) names"
  $names
}
function Invoke-Element($e) {
  $inv = $null
  if ($e.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$inv)) { $inv.Invoke(); return 'invoke' }
  $r = $e.Current.BoundingRectangle
  [void][W]::SetCursorPos([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2))
  Start-Sleep -Milliseconds 100
  [W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80; [W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
  'click'
}
function Click-Named($pattern, $timeoutSec = 0) {
  $deadline = (Get-Date).AddSeconds($timeoutSec)
  do {
    $hit = Uia-Elements | Where-Object { $_.name -match $pattern -and $_.type -match 'Button|MenuItem|Hyperlink|ListItem' } | Select-Object -First 1
    if ($hit) { $how = Invoke-Element $hit.el; Note "clicked '$($hit.name)' ($($hit.type), $how)"; return $true }
    Start-Sleep -Milliseconds 500
  } while ((Get-Date) -lt $deadline)
  Note "no element matching '$pattern'"
  $false
}
function Has-Name($pattern) { [bool](Uia-Elements | Where-Object { $_.name -match $pattern } | Select-Object -First 1) }
function Wait-Name($pattern, $timeoutSec) {
  $deadline = (Get-Date).AddSeconds($timeoutSec)
  while ((Get-Date) -lt $deadline) { if (Has-Name $pattern) { return $true }; Start-Sleep -Milliseconds 700 }
  $false
}
function Focus-Main {
  $main = Main-Window
  if (-not $main) { Note 'no main window to focus'; return $false }
  [W]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [void][W]::SetForegroundWindow([IntPtr]$main.hwnd); [W]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
  Start-Sleep -Milliseconds 400
  $fg = [W]::GetForegroundWindow().ToInt64()
  Note "focus main hwnd=$($main.hwnd) foreground=$fg"
  $fg -eq $main.hwnd
}
function Send-Chord([byte]$modifier, [byte]$key) {
  [W]::keybd_event($modifier, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60
  [W]::keybd_event($key, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60
  [W]::keybd_event($key, 0, 2, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60
  [W]::keybd_event($modifier, 0, 2, [UIntPtr]::Zero)
}
function Press-CtrlQ { [void](Focus-Main); Send-Chord 0x11 0x51; Note 'pressed Ctrl+Q (the Quit keyboard shortcut)' }
function Press-CtrlComma { [void](Focus-Main); Send-Chord 0x11 0xBC; Note 'pressed Ctrl+, (Settings)' }
function Press-Escape { [void](Focus-Main); [W]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60; [W]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero); Note 'pressed Escape' }
function Launch($tag) {
  $p = Start-Process $exe -WorkingDirectory $installDir -PassThru `
    -RedirectStandardError (Join-Path $Out "$tag.stderr.txt") -RedirectStandardOutput (Join-Path $Out "$tag.stdout.txt")
  Note "launched $exe as pid $($p.Id) ($tag)"
  $p
}
function Wait-Main($timeoutSec) {
  $deadline = (Get-Date).AddSeconds($timeoutSec)
  while ((Get-Date) -lt $deadline) { $m = Main-Window; if ($m) { return $m }; Start-Sleep -Milliseconds 300 }
  $null
}
function Wait-NoApp($timeoutSec) {
  $deadline = (Get-Date).AddSeconds($timeoutSec)
  while ((Get-Date) -lt $deadline) { if (-not (App-Pids)) { return $true }; Start-Sleep -Milliseconds 250 }
  $false
}
function Wait-Pending($version, $timeoutSec) {
  $deadline = (Get-Date).AddSeconds($timeoutSec)
  while ((Get-Date) -lt $deadline) { if (Test-Path (Join-Path $pendingDir $version)) { return $true }; Start-Sleep -Milliseconds 500 }
  $false
}
function Finish-Onboarding {
  if (-not (Wait-Name '^(Skip|Get started|Open Anarlog|New note)$' 90)) { Note 'onboarding controls never appeared'; return }
  for ($i = 0; $i -lt 8; $i++) {
    if (Has-Name '^New note$') { break }
    if (-not (Click-Named '^(Skip|Skip for now|Open Anarlog)$' 5)) { break }
    Start-Sleep -Seconds 2
  }
  [void](Wait-Name '^New note$' 30)
  Note "onboarding done: New note visible=$(Has-Name '^New note$')"
}
# Samples every app window and related process from a launch until the app settles. A window of
# the launched pid would mean the old version showed UI before the update installed.
function Sample-Launch($tag, $seconds, [uint32]$launchPid) {
  $log = Join-Path $Out "$tag-windows.txt"
  $seen = @{}; $procsSeen = @{}; $firstVisible = @{}
  $start = Get-Date; $shotAt = 0; $i = 0
  while (((Get-Date) - $start).TotalSeconds -lt $seconds) {
    $t = [int]((Get-Date) - $start).TotalMilliseconds
    foreach ($w in @(App-Windows -All)) {
      $key = "$($w.hwnd)/$($w.visible)/$($w.w)x$($w.h)"
      if (-not $seen.ContainsKey($key)) {
        $seen[$key] = $true
        Add-Content $log "+$($t)ms window pid=$($w.pid) hwnd=$($w.hwnd) visible=$($w.visible) $($w.w)x$($w.h) cls=$($w.cls) title='$($w.title)'"
        if ($w.visible -and -not $firstVisible.ContainsKey([string]$w.pid)) { $firstVisible[[string]$w.pid] = $t }
      }
    }
    foreach ($p in @(Get-CimInstance Win32_Process -Filter "Name='$exeName.exe' OR Name='installer.exe'" -ErrorAction SilentlyContinue)) {
      $key = "$($p.ProcessId)"
      if (-not $procsSeen.ContainsKey($key)) {
        $procsSeen[$key] = $true
        Add-Content $log "+$($t)ms process start-seen $($p.Name)#$($p.ProcessId) parent=$($p.ParentProcessId) cmd=[$($p.CommandLine)] exe=[$($p.ExecutablePath)]"
      }
    }
    foreach ($key in @($procsSeen.Keys)) {
      if ($procsSeen[$key] -and -not (Get-Process -Id ([int]$key) -ErrorAction SilentlyContinue)) { $procsSeen[$key] = $false; Add-Content $log "+$($t)ms process exited #$key" }
    }
    if ($t -ge $shotAt -and $t -lt 12000) { Shot ("{0}-{1:d5}ms" -f $tag, $t); $shotAt = $t + 1000 }
    $i++
    Start-Sleep -Milliseconds 100
  }
  Note "sampled $tag for $seconds s ($i samples); first visible window per pid: $(($firstVisible.GetEnumerator() | ForEach-Object { "$($_.Key)@+$($_.Value)ms" }) -join ', ')"
  [pscustomobject]@{ launchPidHadWindow = $firstVisible.ContainsKey([string]$launchPid); firstVisible = $firstVisible; log = $log }
}
function Running-Version {
  $p = App-Procs | Select-Object -First 1
  if (-not $p) { return $null }
  "pid=$($p.Id) path=$($p.Path) version=$(Package-Version $p.Path)"
}
function Toast-Names { @(Uia-Elements | Where-Object { $_.name -match $toastPattern } | ForEach-Object { "$($_.type) | $($_.name)" }) }
function Install($installer, $label) {
  $p = Start-Process $installer -ArgumentList '/S' -Wait -PassThru
  Note "installed $label (exit $($p.ExitCode)); installed=$(Installed-Version) exe=$(Package-Version $exe)"
  Start-Sleep -Seconds 2
}
function Audio-Endpoints {
  $endpoints = @(Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue | ForEach-Object { "$($_.FriendlyName) [$($_.Status)]" })
  Note "audio endpoints: $($endpoints -join '; ')"
}
function Start-Recording {
  if (-not (Click-Named '^New note$' 10)) { return $false }
  Start-Sleep -Seconds 3
  Dump 'new-note' | Out-Null
  if (-not (Click-Named '^Record$' 15)) { return $false }
  $live = Wait-Name '^Stop$' 45
  Dump 'recording' | Out-Null
  Note "recording live (Stop visible) = $live"
  $live
}
# Waits for the app to exit after a confirmed quit, recording every toast and window it shows.
function Watch-Quit($tag, $seconds) {
  $log = Join-Path $Out "$tag-quit-watch.txt"
  $start = Get-Date; $n = 0
  while (((Get-Date) - $start).TotalSeconds -lt $seconds) {
    if (-not (App-Pids)) { Note "$tag : app exited after $([int]((Get-Date) - $start).TotalSeconds) s"; return $true }
    if ($n % 6 -eq 0) {
      $t = [int]((Get-Date) - $start).TotalSeconds
      $wins = (@(App-Windows) | ForEach-Object { "$($_.cls)'$($_.title)' $($_.w)x$($_.h)" }) -join '; '
      $toasts = (@(Uia-Elements | Where-Object { $_.type -match 'StatusBar|Text' -and $_.name -match 'quit|Quit|paused|saving|Save|Recording' } | ForEach-Object name) | Sort-Object -Unique) -join ' / '
      Add-Content $log "+$($t)s windows=[$wins] texts=[$toasts]"
      if ($n % 18 -eq 0) { Shot ("{0}-quit-watch-{1:d3}s" -f $tag, $t) }
    }
    $n++
    Start-Sleep -Milliseconds 500
  }
  Note "$tag : app still running after $seconds s"
  $false
}
function Confirm-Dialog { App-Windows | Where-Object { $_.title -eq 'A recording is in progress' } | Select-Object -First 1 }
# Windows shows the quit confirmation as an OK/Cancel message box; OK stops the recording and quits.
function Confirm-Quit {
  $dialog = Confirm-Dialog
  if (-not $dialog) { return $false }
  $ok = Uia-Elements | Where-Object { $_.hwnd -eq $dialog.hwnd -and $_.name -match '^(OK|Stop and Quit)$' } | Select-Object -First 1
  if ($ok) { $how = Invoke-Element $ok.el; Note "confirmed the quit with '$($ok.name)' ($how)" }
  Start-Sleep -Seconds 2
  if (Confirm-Dialog) {
    [W]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [void][W]::SetForegroundWindow([IntPtr]$dialog.hwnd); [W]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 300
    [W]::keybd_event(0x0D, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 60; [W]::keybd_event(0x0D, 0, 2, [UIntPtr]::Zero)
    Note 'pressed Enter on the confirmation (default button OK)'
  }
  $true
}

# Launches from Explorer and from the NSIS relaunch inherit the user environment, so the feed
# override and logging are set there as well as in this process.
foreach ($pair in @(@('ANARLOG_DISABLE_SENTRY', '1'), @('RUST_LOG', 'info,ort=warn,tantivy=warn'), @('ANARLOG_NATIVE_UPDATE_URL', $FeedUrl))) {
  if ($pair[1]) {
    [Environment]::SetEnvironmentVariable($pair[0], $pair[1], 'User')
    Set-Item -Path "Env:$($pair[0])" -Value $pair[1]
  }
}
$res = [UIntPtr]::Zero
[void][W]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$res)
Audio-Endpoints

if ($Mode -eq 'explore') {
  Install $InstallerA 'explore build'
  $null = Launch 'explore-launch1'
  [void](Wait-Main 90)
  Start-Sleep -Seconds 5
  Shot 'explore-01-launched'
  Dump 'explore-launch1' | Out-Null
  Finish-Onboarding
  Shot 'explore-02-onboarded'
  Dump 'explore-onboarded' | Out-Null
  Press-CtrlComma
  Start-Sleep -Seconds 4
  Shot 'explore-03-settings'
  Dump 'explore-settings' | Out-Null
  [void](Click-Named '^Go home$' 5)
  Start-Sleep -Seconds 2
  Shot 'explore-04-home'
  Dump 'explore-home' | Out-Null
  $live = Start-Recording
  Shot 'explore-05-recording'
  State 'explore-recording'
  Check 'explore-recording-live' $live 'Stop visible after Record'
  Press-CtrlQ
  Start-Sleep -Seconds 3
  Shot 'explore-06-after-ctrl-q'
  (App-Windows -All) | Format-Table -AutoSize | Out-String | Set-Content (Join-Path $Out 'explore-windows-after-ctrl-q.txt')
  $dialog = Confirm-Dialog
  Dump 'explore-after-ctrl-q' | Out-Null
  Check 'explore-confirm-shown' ([bool]$dialog) "dialog: $($dialog.title)"
  if ($dialog) { [void](Confirm-Quit) } else { Note 'no confirm; trying File > Quit'; [void](Click-Named '^File$' 3); Start-Sleep -Seconds 1; Dump 'explore-file-menu' | Out-Null; [void](Click-Named '^Quit' 3) }
  $gone = Watch-Quit 'explore' 90
  Shot 'explore-07-after-quit'
  Dump 'explore-after-confirmed-quit' | Out-Null
  State 'explore-after-quit'
  Check 'explore-quit-exits' $gone 'app exited after Stop and Quit'
  if (-not $gone) {
    Press-CtrlQ
    $gone = Watch-Quit 'explore-second-quit' 60
    Shot 'explore-08-after-second-quit'
    Check 'explore-second-quit-exits' $gone 'a second Ctrl+Q with no recording quits'
  }
}

if ($Mode -eq 'prove') {
  # Scenarios 1 and 4 share build A's first session.
  Install $InstallerA "A $VersionA"
  Check 'A-installed' ((Installed-Version) -eq $VersionA) "installed=$(Installed-Version)"
  $null = Launch 'L1'
  [void](Wait-Main 90)
  Finish-Onboarding
  Shot 'S1-a-onboarded'
  $toasts = @()
  $downloaded = $false
  $deadline = (Get-Date).AddSeconds(180)
  while ((Get-Date) -lt $deadline) {
    $toasts += Toast-Names
    if (Test-Path (Join-Path $pendingDir $VersionB)) { $downloaded = $true; break }
    Start-Sleep -Seconds 1
  }
  State 'L1-after-download'
  Check 'S1-downloaded' $downloaded "pending-update holds $(Pending)"
  for ($i = 0; $i -lt 10; $i++) { $toasts += Toast-Names; Start-Sleep -Seconds 1 }
  Dump 'S1-after-download' | Out-Null
  Shot 'S1-b-downloaded-no-toast'
  $toasts = @($toasts | Sort-Object -Unique)
  Check 'S1-no-update-toast' ($toasts.Count -eq 0) "update-like names seen: $($toasts -join ' / ')"

  # Scenario 4: quitting during a live recording asks first and skips the install.
  $live = Start-Recording
  Shot 'S4-a-recording'
  Check 'S4-recording-live' $live 'Record pressed and Stop shown'
  Press-CtrlQ
  $confirm = $false
  $deadline = (Get-Date).AddSeconds(10)
  while ((Get-Date) -lt $deadline -and -not $confirm) { $confirm = [bool](Confirm-Dialog); if (-not $confirm) { Start-Sleep -Milliseconds 500 } }
  Shot 'S4-b-confirm'
  (App-Windows -All) | Format-Table -AutoSize | Out-String | Set-Content (Join-Path $Out 'S4-windows-at-confirm.txt')
  Dump 'S4-confirm' | Out-Null
  Check 'S4-confirm-shown' $confirm "dialog 'A recording is in progress' (Stop recording and quit?)"
  if ($confirm) { [void](Confirm-Quit) }
  $exited = Watch-Quit 'S4' 60
  Dump 'S4-after-confirm' | Out-Null
  Check 'S4-quit-exited' $exited 'the app exited after the confirmed quit'
  if (-not $exited) {
    Shot 'S4-c0-still-running-after-confirm'
    Note 'the confirmed quit did not exit; ending the process so the next launch can be checked'
    Get-Process -Name $exeName -ErrorAction SilentlyContinue | Stop-Process -Force
    [void](Wait-NoApp 15)
  }
  $installerSeen = @()
  for ($i = 0; $i -lt 40; $i++) { $installerSeen += @(Get-Process -Name installer -ErrorAction SilentlyContinue | ForEach-Object Id); Start-Sleep -Milliseconds 250 }
  State 'S4-after-confirmed-quit'
  Shot 'S4-c-quit-no-install'
  Check 'S4-no-install-at-quit' (((Installed-Version) -eq $VersionA) -and $installerSeen.Count -eq 0) "installed=$(Installed-Version) installer pids seen=$($installerSeen -join ',')"
  Check 'S4-pending-kept' (Test-Path (Join-Path $pendingDir $VersionB)) "pending=$(Pending)"

  $p = Launch 'L3'
  $sample = Sample-Launch 'S4-next-launch' 45 $p.Id
  [void](Wait-Main 60)
  Start-Sleep -Seconds 8
  State 'S4-after-next-launch'
  Shot 'S4-d-relaunched-new-version'
  Dump 'S4-relaunched' | Out-Null
  Check 'S4-next-launch-no-old-window' (-not $sample.launchPidHadWindow) "launch pid $($p.Id) showed a window: $($sample.launchPidHadWindow)"
  Check 'S4-next-launch-installed' ((Installed-Version) -eq $VersionB) "installed=$(Installed-Version)"
  $running = Running-Version
  Check 'S4-next-launch-runs-new' ($running -match [regex]::Escape("version=$VersionB")) "running: $running"
  Check 'S4-updated-notice' (Has-Name ([regex]::Escape("Updated to Anarlog $VersionB"))) 'Updated to notice in the UIA tree'

  # Scenario 3: an exit without Quit leaves the download for the next launch.
  Install $InstallerA "A $VersionA again"
  Remove-Item -Recurse -Force $pendingDir -ErrorAction SilentlyContinue
  Note "cleared pending-update so this scenario downloads afresh: [$(Pending)]"
  $p = Launch 'L4'
  [void](Wait-Main 90)
  $downloaded = Wait-Pending $VersionB 180
  Start-Sleep -Seconds 3
  Check 'S3-downloaded' $downloaded "pending=$(Pending)"
  Shot 'S3-a-downloaded'
  Press-CtrlComma
  $restart = Wait-Name '^Restart to Apply Update$' 15
  Shot 'S1-c-settings-restart-to-apply'
  Dump 'S1-settings' | Out-Null
  Check 'S1-settings-restart-to-apply' $restart 'Settings > General shows Restart to Apply Update'
  Get-Process -Id $p.Id -ErrorAction SilentlyContinue | Stop-Process -Force
  Get-Process -Name $exeName -ErrorAction SilentlyContinue | Stop-Process -Force
  [void](Wait-NoApp 15)
  State 'S3-killed'
  Check 'S3-killed-kept-pending' (((Installed-Version) -eq $VersionA) -and (Test-Path (Join-Path $pendingDir $VersionB))) "installed=$(Installed-Version) pending=$(Pending)"
  $p = Launch 'L5'
  $sample = Sample-Launch 'S3-next-launch' 45 $p.Id
  [void](Wait-Main 60)
  Start-Sleep -Seconds 8
  State 'S3-after-next-launch'
  Shot 'S3-b-relaunched-new-version'
  Dump 'S3-relaunched' | Out-Null
  Check 'S3-next-launch-no-old-window' (-not $sample.launchPidHadWindow) "launch pid $($p.Id) showed a window: $($sample.launchPidHadWindow)"
  Check 'S3-next-launch-installed' ((Installed-Version) -eq $VersionB) "installed=$(Installed-Version)"
  $running = Running-Version
  Check 'S3-next-launch-runs-new' ($running -match [regex]::Escape("version=$VersionB")) "running: $running"

  # Scenario 2: a real Quit installs the download and relaunches nothing.
  Install $InstallerA "A $VersionA for the quit install"
  Remove-Item -Recurse -Force $pendingDir -ErrorAction SilentlyContinue
  Note "cleared pending-update so this scenario downloads afresh: [$(Pending)]"
  $null = Launch 'L6'
  [void](Wait-Main 90)
  $downloaded = Wait-Pending $VersionB 180
  Start-Sleep -Seconds 3
  $toasts = @(Toast-Names)
  Check 'S2-downloaded' $downloaded "pending=$(Pending)"
  Check 'S2-no-update-toast' ($toasts.Count -eq 0) "update-like names: $($toasts -join ' / ')"
  Shot 'S2-a-before-quit'
  Press-CtrlQ
  $sample = Sample-Launch 'S2-quit' 40 0
  State 'S2-after-quit-40s'
  Shot 'S2-b-after-quit'
  $quitLog = @(Get-Content $sample.log -ErrorAction SilentlyContinue)
  $installerCmd = @($quitLog | Where-Object { $_ -match 'installer.exe' -and $_ -match 'start-seen' }) -join ' | '
  Check 'S2-installer-ran-without-relaunch' (($installerCmd -match '/UPDATE') -and -not ($installerCmd -match '/R\b')) "installer: $installerCmd"
  Check 'S2-installed-new' ((Installed-Version) -eq $VersionB) "installed=$(Installed-Version) exe=$(Package-Version $exe)"
  Check 'S2-nothing-relaunched' (-not (App-Pids)) "app processes 40 s after quit: $((App-Pids) -join ',')"
  Start-Sleep -Seconds 20
  Check 'S2-still-closed-60s' (-not (App-Pids)) "app processes 60 s after quit: $((App-Pids) -join ',')"
  State 'S2-after-quit-60s'
  Start-Process explorer.exe -ArgumentList "`"$shortcut`""
  Note 'launched from the Start menu shortcut'
  [void](Wait-Main 90)
  Start-Sleep -Seconds 8
  Shot 'S2-c-next-launch-new-version'
  Dump 'S2-next-launch' | Out-Null
  $running = Running-Version
  Check 'S2-next-launch-runs-new' ($running -match [regex]::Escape("version=$VersionB")) "running: $running"
  Check 'S2-updated-notice' (Has-Name ([regex]::Escape("Updated to Anarlog $VersionB"))) 'Updated to notice in the UIA tree'
  Get-Process -Name $exeName -ErrorAction SilentlyContinue | Stop-Process -Force
}

$result | ConvertTo-Json -Depth 6 | Set-Content (Join-Path $Out 'result.json')
$failed = @($result.checks.GetEnumerator() | Where-Object { -not $_.Value.pass } | ForEach-Object Key)
Note "failed checks: $($failed -join ', ')"
