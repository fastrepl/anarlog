param([string]$Exe, [string]$Out)
$ErrorActionPreference = 'Stop'
$profileDir = Join-Path $env:APPDATA 'com.hyprnote.staging'
$db = Join-Path $profileDir 'app.db'
if (Test-Path $db) { throw 'Expected a fresh profile' }
New-Item -ItemType Directory -Force $Out | Out-Null
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms, System.Drawing
Add-Type -Path "$PSScriptRoot/Probe.cs"
[Probe]::SetProcessDPIAware() | Out-Null
$screen = [System.Windows.Forms.Screen]::PrimaryScreen.WorkingArea
function Note($line) {
    Write-Host $line
    Add-Content "$Out/actions.txt" $line
}
function WindowHandle($process) {
    Note "Waiting for window from $($process.ProcessName) pid=$($process.Id)"
    $until = (Get-Date).AddSeconds(60)
    do {
        $process.Refresh()
        if ($process.HasExited) { throw "Exited: $($process.ExitCode)" }
        if ($process.MainWindowHandle -ne 0) { return $process.MainWindowHandle }
        Start-Sleep -Milliseconds 200
    } while ((Get-Date) -lt $until)
    throw 'No window'
}
function Elements($target) {
    try {
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($target)
        return $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    } catch { return @() }
}
function FindControl($target, $name, $seconds = 12) {
    $until = (Get-Date).AddSeconds($seconds)
    do {
        foreach ($e in (Elements $target)) {
            try { if ($e.Current.Name -like $name) { return $e } } catch {}
        }
        Start-Sleep -Milliseconds 200
    } while ((Get-Date) -lt $until)
}
function Press($name) {
    $e = FindControl $main $name
    if (!$e) { throw "Missing $name" }
    $pattern = $null
    if ($e.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
        $pattern.Invoke()
        Note "Invoked $name"
    } else {
        $rect = $e.Current.BoundingRectangle
        Note ([Probe]::Click($main, $rect.Left + $rect.Width / 2, $rect.Top + $rect.Height / 2))
    }
}
function Capture($name) {
    if ($proc.HasExited) {
        Note "App exited during $name with code $($proc.ExitCode)"
        Get-Content "$env:RUNNER_TEMP/desktop.err" | Select-String -Pattern 'panicked at|stack overflow|overflowed its stack|fatal runtime error' | Select-Object -Last 6 | ForEach-Object { Note $_.Line }
        return
    }
    $bmp = [System.Drawing.Bitmap]::new($screen.Width,$screen.Height)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($screen.Location, [System.Drawing.Point]::Empty, $screen.Size)
    $g.Dispose()
    $bmp.Save("$Out/$name.png", [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    $bar = [Probe]::Bar()
    Note "$name fg=$([Probe]::GetForegroundWindow()) main=$main other=$other bar=$bar"
    foreach ($h in @($main,$bar)) {
        if ($h -eq 0) { continue }
        $items = @(foreach ($e in (Elements $h)) {
            try { "$($e.Current.Name) $($e.Current.BoundingRectangle)" } catch {}
        })
        Set-Content "$Out/$name-$h.txt" $items
    }
}
function Observe($phase, $ms) {
    [Probe]::Phase = $phase
    Start-Sleep -Milliseconds $ms
    Capture $phase
}
function Activate($target) {
    [Probe]::Phase = 'switch'
    Note "focus $target result=$([Probe]::Focus($target))"
}
function BarAction($name, $hover = $false) {
    $bar = [Probe]::Bar()
    if ($bar -eq 0) { Note "No panel for $name"; return }
    $e = FindControl $bar $name 3
    if (!$e) { Note "No $name on $bar"; return }
    $rect = $e.Current.BoundingRectangle
    $x = [int]($rect.Left + $rect.Width / 2)
    $y = [int]($rect.Top + $rect.Height / 2)
    if ($hover) {
        [Probe]::SetCursorPos($x,$y) | Out-Null
    } else {
        [Probe]::Phase = "click-$name"
        Note "$name $([Probe]::Click($bar,$x,$y))"
    }
}
function StartDesktop {
    return Start-Process -FilePath $Exe -PassThru -RedirectStandardOutput "$env:RUNNER_TEMP/desktop.out" -RedirectStandardError "$env:RUNNER_TEMP/desktop.err"
}
function KillProcess($process) {
    if ($process -and !$process.HasExited) {
        $process.Kill()
        $process.WaitForExit()
    }
}
try {
    $handleFile = "$env:RUNNER_TEMP/peer.hwnd"
    Remove-Item $handleFile -ErrorAction SilentlyContinue
    $peer = Start-Process pwsh -ArgumentList @('-NoProfile','-STA','-File',"$PSScriptRoot/peer.ps1") -NoNewWindow -PassThru
    $until = (Get-Date).AddSeconds(25)
    do {
        Start-Sleep -Milliseconds 200
        if ($peer.HasExited) { throw 'Scratchpad exited' }
    } while (!(Test-Path $handleFile) -and (Get-Date) -lt $until)
    $other = [IntPtr]::new([long](Get-Content $handleFile))
    Note "Scratchpad hwnd=$other"
    [Probe]::ShowWindowAsync($other,5) | Out-Null
    $mock = Start-Process python -ArgumentList @('-I','scripts/desktop-e2e-linux/fake_providers.py','--port','18089','--state',"$env:RUNNER_TEMP/mock.json") -WindowStyle Hidden -PassThru
    $env:NO_PROXY = '127.0.0.1,localhost'
    $env:HTTPS_PROXY = 'http://127.0.0.1:1'
    $env:HTTP_PROXY = $env:HTTPS_PROXY
    $env:ALL_PROXY = $env:HTTPS_PROXY
    $env:RUST_MIN_STACK = '33554432'
    $proc = StartDesktop
    $first = WindowHandle $proc
    $until = (Get-Date).AddSeconds(45)
    do {
        Start-Sleep -Milliseconds 500
        $elements = @(Elements $first)
    } while ((!(Test-Path $db) -or $elements.Count -lt 4) -and (Get-Date) -lt $until)
    KillProcess $proc
    if (!(Test-Path $db)) { throw 'No fresh database' }
    python -I "$PSScriptRoot/seed.py" $profileDir
    if ($LASTEXITCODE -ne 0) { throw 'Database seed failed' }
    $proc = StartDesktop
    $main = WindowHandle $proc
    [Probe]::ShowWindowAsync($main,3) | Out-Null
    Activate $main
    [Probe]::Start($main,$other,$Out)
    Press 'New'
    if (!(FindControl $main 'Record' 25)) { throw 'No record control' }
    Activate $main
    Observe '01-before' 6000
    if ([Probe]::GetForegroundWindow() -ne $main) { throw 'Main window not focused before record' }
    [Probe]::Phase = 'start'
    Press 'Record'
    if (!(FindControl $main 'Stop' 30)) { throw 'Recording did not start' }
    Observe '02-record' 5500
    [Probe]::Phase = 'home'
    Press 'Home'
    $row = FindControl $main 'Untitled*' 10
    Observe '03-home' 4000
    if ($row) {
        if ([Probe]::GetForegroundWindow() -ne $main) { Activate $main }
        [Probe]::Phase = 'reopen'
        Press 'Untitled*'
        if (!(FindControl $main 'Stop' 6)) { Note 'Recording note did not reopen' }
    } else { Note 'No note row' }
    Observe '04-reopen' 3000
    Activate $other
    Observe '05-scratchpad' 5000
    try {
        BarAction 'Stop listening' $true
        Observe '06-hover' 800
        BarAction 'Expand'
        Observe '07-expanded' 2200
        BarAction 'Collapse'
        Observe '08-collapsed' 2000
    } catch { Note "Panel: $_" }
    Activate $main
    Observe '09-return' 3500
    [Probe]::Phase = 'rapid'
    foreach ($delay in @(0,1,2,4,8,16,32,48,64,100,150)) {
        [Probe]::Rapid($delay)
        Start-Sleep -Milliseconds 400
    }
    Observe '10-settled' 3500
    Activate $other
    Observe '11-other' 3000
    BarAction 'Stop listening'
    Observe '12-stopped' 4000
    $state = Get-Content "$env:RUNNER_TEMP/mock.json" -Raw | ConvertFrom-Json
    Note "Loopback streams=$($state.listen_sessions.Count) audio_seconds=$($state.listen_sessions[0].channels[0].seconds)"
} catch {
    Note "Failure at $($_.InvocationInfo.ScriptLineNumber): $_"
    if ($main) { Capture 'failure' }
    throw
} finally {
    [Probe]::Stop()
    KillProcess $proc
    KillProcess $peer
    KillProcess $mock
}
