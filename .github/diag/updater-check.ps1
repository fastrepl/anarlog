param([Parameter(Mandatory)][string]$Installer, [Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Out | Out-Null
Add-Type -AssemblyName System.Drawing, System.Windows.Forms, UIAutomationClient, UIAutomationTypes
$log = Join-Path $Out 'timeline.txt'
function Note($m) { $line = "$(Get-Date -Format 'HH:mm:ss') $m"; Write-Host $line; Add-Content $log $line }
function Shot($name) {
  $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
  $bmp = [System.Drawing.Bitmap]::new($b.Width, $b.Height); $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size); $bmp.Save((Join-Path $Out "$name.png")); $g.Dispose(); $bmp.Dispose()
}
$dir = Join-Path $env:LOCALAPPDATA 'Anarlog'
$exe = Join-Path $dir 'anarlog.exe'
function State($label) {
  $ver = (Get-ChildItem 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall' -ErrorAction SilentlyContinue | ForEach-Object { Get-ItemProperty $_.PSPath } | Where-Object { $_.DisplayName -eq 'Anarlog' } | Select-Object -First 1).DisplayVersion
  $hash = try { if (Test-Path $exe) { (Get-FileHash $exe -ErrorAction Stop).Hash.Substring(0, 12) } else { 'missing' } } catch { 'locked' }
  $procs = @(Get-CimInstance Win32_Process | Where-Object { $_.Name -match 'anarlog|setup|nsis|Au_' } | ForEach-Object { "$($_.Name)#$($_.ProcessId)" }) -join ','
  Note "$label version=$ver exe=$hash procs=[$procs]"
}
function Names() {
  $out = @()
  foreach ($p in @(Get-Process -Name anarlog -ErrorAction SilentlyContinue)) {
    if ($p.MainWindowHandle -eq 0) { continue }
    $root = [System.Windows.Automation.AutomationElement]::FromHandle($p.MainWindowHandle)
    $all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    foreach ($e in $all) { $n = $e.Current.Name; if ($n) { $out += [pscustomobject]@{ name = $n; type = $e.Current.ControlType.ProgrammaticName; el = $e } } }
  }
  $out
}
function Click-Named($pattern) {
  $hit = Names | Where-Object { $_.name -match $pattern } | Select-Object -First 1
  if (-not $hit) { return $false }
  $e = $hit.el
  $inv = $null
  if ($e.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$inv)) { $inv.Invoke() } else {
    $r = $e.Current.BoundingRectangle
    [System.Windows.Forms.Cursor]::Position = [System.Drawing.Point]::new([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2))
    Add-Type -Namespace U -Name M -MemberDefinition '[DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, UIntPtr e);' -ErrorAction SilentlyContinue
    [U.M]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 80; [U.M]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
  }
  Note "clicked '$($hit.name)' ($($hit.type))"
  return $true
}

$p = Start-Process $Installer -ArgumentList '/S' -Wait -PassThru
Note "installed exit=$($p.ExitCode)"
State 'after-install'

# Phase 1: first launch, onboarding showing.
$env:RUST_LOG = 'info'
Start-Process $exe -WorkingDirectory $dir -RedirectStandardError (Join-Path $Out 'launch1.stderr.txt') -RedirectStandardOutput (Join-Path $Out 'launch1.stdout.txt')
for ($i = 0; $i -lt 16; $i++) {
  Start-Sleep -Seconds 15
  State "launch1+$(15 * ($i + 1))s"
  if ($i % 4 -eq 3) { Shot ("1-launch1-{0:d2}" -f $i) }
  if ($i -eq 3) { break }
}
$names = @(Names | ForEach-Object { "$($_.type) | $($_.name)" })
$names | Set-Content (Join-Path $Out 'uia-names-launch1.txt')
Note "uia names: $($names.Count)"
Shot '2-before-skip'

# Phase 2: skip through onboarding with UIA, only pressing Skip-like controls.
for ($i = 0; $i -lt 8; $i++) {
  if (-not (Click-Named '^(Skip|Skip for now|Not now|Later|Done|Finish)\b')) { break }
  Start-Sleep -Seconds 3
  Shot ("3-skip-{0:d2}" -f $i)
}
@(Names | ForEach-Object { "$($_.type) | $($_.name)" }) | Set-Content (Join-Path $Out 'uia-names-after-skip.txt')
[void](Click-Named '^Open Anarlog$')
Start-Sleep -Seconds 5
State 'after-onboarding'
for ($i = 0; $i -lt 6; $i++) {
  Start-Sleep -Seconds 10
  State "after-onboarding+$(10 * ($i + 1))s"
  Shot ("4-after-onboarding-{0:d2}" -f $i)
}
@(Names | ForEach-Object { "$($_.type) | $($_.name)" }) | Set-Content (Join-Path $Out 'uia-names-after-onboarding.txt')

# Phase 3: quit and relaunch, which is when an automatic install would run without a prompt.
Get-Process -Name anarlog -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Seconds 3
State 'killed'
Start-Process $exe -WorkingDirectory $dir -RedirectStandardError (Join-Path $Out 'launch2.stderr.txt') -RedirectStandardOutput (Join-Path $Out 'launch2.stdout.txt')
for ($i = 0; $i -lt 12; $i++) {
  Start-Sleep -Seconds 15
  State "launch2+$(15 * ($i + 1))s"
  Shot ("5-launch2-{0:d2}" -f $i)
}
@(Names | ForEach-Object { "$($_.type) | $($_.name)" }) | Set-Content (Join-Path $Out 'uia-names-launch2.txt')
Shot '6-end'
@(Get-Process -Name anarlog -ErrorAction SilentlyContinue | ForEach-Object { "$($_.Id) $($_.Path) $($_.MainWindowTitle)" }) | Set-Content (Join-Path $Out 'final-procs.txt')
foreach ($d in @("$env:APPDATA\com.hyprnote.stable", "$env:LOCALAPPDATA\com.hyprnote.stable")) {
  if (Test-Path $d) { Get-ChildItem $d -Recurse -File -Include *.log, *.log.* -ErrorAction SilentlyContinue | Copy-Item -Destination $Out -ErrorAction SilentlyContinue }
}
