[CmdletBinding(DefaultParameterSetName = 'Run')]
param(
  [Parameter(Mandatory, ParameterSetName = 'Run')][string]$Installer,
  [Parameter(Mandatory, ParameterSetName = 'Run')][Parameter(Mandatory, ParameterSetName = 'Restore')][string]$Out,
  [Parameter(Mandatory, ParameterSetName = 'Run')][string]$KitRoot,
  [Parameter(ParameterSetName = 'Run')][string]$InstallRoot = ([IO.Path]::Combine([Environment]::GetFolderPath('LocalApplicationData', 'DoNotVerify'), 'Anarlog')),
  [Parameter(ParameterSetName = 'Run')][string]$MachineRoot = ([IO.Path]::Combine([Environment]::GetFolderPath('ProgramFiles'), 'Anarlog')),
  [Parameter(Mandatory, ParameterSetName = 'Restore')][switch]$Restore,
  [Parameter(Mandatory, ParameterSetName = 'Control')][string]$Control,
  [Parameter(Mandatory, ParameterSetName = 'Control')][string]$Result,
  [Parameter(Mandatory, ParameterSetName = 'Watch')][string]$Watch,
  [Parameter(Mandatory, ParameterSetName = 'Watch')][int]$WatchFor
)
Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
trap { Write-Host "INCONCLUSIVE: the run stopped: $($_.Exception.Message) ($($_.InvocationInfo.ScriptLineNumber))"; exit 2 }

$tcp4 = '192.0.2.1'
$tcp6 = '2001:db8::1'
$udp4 = '192.0.2.1'

function Test-TcpAnswer([string]$address, [int]$port) {
  $ip = [Net.IPAddress]::Parse($address)
  $socket = New-Object Net.Sockets.Socket($ip.AddressFamily, [Net.Sockets.SocketType]::Stream, [Net.Sockets.ProtocolType]::Tcp)
  try {
    $pending = $socket.BeginConnect($ip, $port, $null, $null)
    if (-not $pending.AsyncWaitHandle.WaitOne(2000)) { return $false }
    $socket.EndConnect($pending)
    return $true
  } catch { return $false } finally { $socket.Close() }
}

if ($PSCmdlet.ParameterSetName -eq 'Control') {
  $reached = $false
  $listener = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Loopback, 0)
  $listener.Start()
  $port = $listener.LocalEndpoint.Port
  $client = New-Object Net.Sockets.TcpClient
  $client.Connect('127.0.0.1', $port)
  $listener.AcceptTcpClient().Close()
  $client.Close()
  $listener.Stop()
  if (Test-TcpAnswer $tcp4 443) { $reached = $true }
  if (Test-TcpAnswer $tcp6 443) { $reached = $true }
  $udp = New-Object Net.Sockets.UdpClient
  try { [void]$udp.Send([byte[]](0), 1, $udp4, 9) } catch { } finally { $udp.Close() }
  try { if ([Net.Dns]::GetHostAddresses($Control).Count) { $reached = $true } } catch { }
  @{ loopbackPort = $port; reached = $reached } | ConvertTo-Json | Set-Content -LiteralPath $Result -Encoding UTF8
  exit 0
}

$dnsChannel = 'Microsoft-Windows-DNS-Client/Operational'
$auditSubcategories = @(
  '{0CCE922B-69AE-11D9-BED3-505054503030}'
  '{0CCE922C-69AE-11D9-BED3-505054503030}'
  '{0CCE9226-69AE-11D9-BED3-505054503030}'
)
$logBytes = 512MB
if ($PSCmdlet.ParameterSetName -ne 'Watch') { $Out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Out) } else { $Out = Split-Path -Parent $Watch }
$settingsFile = Join-Path $Out 'original-settings.json'
$auditFile = Join-Path $Out 'original-audit-policy.csv'

function Invoke-Native([string]$command, [string[]]$arguments) {
  $output = & $command @arguments
  if ($LASTEXITCODE -ne 0) { throw "$command $($arguments -join ' ') exited with $LASTEXITCODE" }
  return $output
}
function Get-LogSettings([string]$name) {
  $log = New-Object Diagnostics.Eventing.Reader.EventLogConfiguration($name)
  return [ordered]@{ enabled = $log.IsEnabled; bytes = $log.MaximumSizeInBytes }
}
function Set-LogSettings([string]$name, [bool]$enabled, [long]$bytes) {
  $log = New-Object Diagnostics.Eventing.Reader.EventLogConfiguration($name)
  $log.MaximumSizeInBytes = $bytes
  if ($log.IsEnabled -ne $enabled) { $log.IsEnabled = $enabled }
  $log.SaveChanges()
}
function Restore-Settings {
  if (-not (Test-Path -LiteralPath $settingsFile)) { throw "$settingsFile does not exist, so there is nothing to restore" }
  $saved = Get-Content -LiteralPath $settingsFile -Raw -Encoding UTF8 | ConvertFrom-Json
  $problems = @()
  try { [void](Invoke-Native 'auditpol.exe' @('/restore', "/file:$auditFile")) } catch { $problems += "audit policy: $($_.Exception.Message)" }
  try { Set-LogSettings 'Security' $true $saved.security.bytes } catch { $problems += "Security log: $($_.Exception.Message)" }
  try { Set-LogSettings $dnsChannel $saved.dns.enabled $saved.dns.bytes } catch { $problems += "DNS Client log: $($_.Exception.Message)" }
  try {
    if (Test-Path -LiteralPath "$($saved.models).set-aside") {
      if (Test-Path -LiteralPath $saved.models) { throw "$($saved.models) exists again, so $($saved.models).set-aside was left in place" }
      Move-Item -LiteralPath "$($saved.models).set-aside" -Destination $saved.models
    }
  } catch { $problems += "models: $($_.Exception.Message)" }
  if ($problems.Count) {
    Write-Host 'Some original settings were not restored:'
    $problems | ForEach-Object { Write-Host "  - $_" }
    Write-Host 'Go back to the clean snapshot, or fix the cause and run again with -Restore.'
    return $false
  }
  Write-Host 'The original audit policy, log settings and model folder are restored.'
  return $true
}

if ([Environment]::OSVersion.Platform -ne 'Win32NT') { throw 'this test only runs on Windows' }
$identity = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $identity.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'open PowerShell with Run as administrator, signed in as the account that will use Anarlog' }
if ($Restore) { if (Restore-Settings) { exit 0 } else { exit 2 } }

function Test-Auditing {
  $file = Join-Path $Out 'current-audit-policy.csv'
  Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
  [void](Invoke-Native 'auditpol.exe' @('/backup', "/file:$file"))
  $lines = Get-Content -LiteralPath $file
  Remove-Item -LiteralPath $file
  foreach ($guid in $auditSubcategories) {
    $line = $lines | Where-Object { $_ -like "*$guid*" -and $_ -notmatch 'S-1-' } | Select-Object -First 1
    if (-not $line -or $line -notmatch ',([0-9]+)\s*$' -or ([int]$Matches[1] -band 3) -ne 3) { return $false }
  }
  return $true
}
function Test-Isolated { return -not (Get-NetConnectionProfile -ErrorAction SilentlyContinue | Where-Object { "$($_.IPv4Connectivity)" -eq 'Internet' -or "$($_.IPv6Connectivity)" -eq 'Internet' }) }
function Test-Routed {
  $adapters = @([Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces() | Where-Object { "$($_.OperationalStatus)" -eq 'Up' -and "$($_.NetworkInterfaceType)" -ne 'Loopback' } | ForEach-Object { $_.GetIPProperties() })
  $gateways = @($adapters | ForEach-Object { $_.GatewayAddresses } | ForEach-Object { "$($_.Address.AddressFamily)" })
  $servers = @($adapters | ForEach-Object { $_.DnsAddresses } | Where-Object { -not [Net.IPAddress]::IsLoopback($_) -and -not $_.IsIPv6SiteLocal })
  return $gateways -contains 'InterNetwork' -and $gateways -contains 'InterNetworkV6' -and $servers.Count -gt 0
}
if ($PSCmdlet.ParameterSetName -eq 'Watch') {
  (Get-Process -Id $PID).PriorityClass = 'AboveNormal'
  'time,routed,isolated' | Set-Content -LiteralPath $Watch -Encoding UTF8
  while ((Get-Process -Id $WatchFor -ErrorAction SilentlyContinue) -and -not (Test-Path -LiteralPath "$Watch.stop")) {
    "$([DateTime]::UtcNow.ToString('o')),$([int](Test-Routed)),$([int](Test-Isolated))" | Add-Content -LiteralPath $Watch -Encoding UTF8
    Start-Sleep -Seconds 2
  }
  exit 0
}
function Test-HostsClean {
  $hosts = Get-Content -LiteralPath (Join-Path $env:SystemRoot 'System32\drivers\etc\hosts') -ErrorAction SilentlyContinue | Where-Object { $_ -match '^\s*[^#\s]' }
  return -not $hosts -and -not (Get-DnsClientNrptPolicy -Effective -ErrorAction SilentlyContinue)
}
function Test-OutboundUnblocked {
  $profiles = Get-NetFirewallProfile -PolicyStore ActiveStore | Where-Object { "$($_.Enabled)" -eq 'True' -and "$($_.DefaultOutboundAction)" -eq 'Block' }
  $rules = Get-NetFirewallRule -PolicyStore ActiveStore -Direction Outbound -Action Block -Enabled True -ErrorAction SilentlyContinue | Where-Object { "$($_.PolicyStoreSourceType)" -notin 'Generated', 'Hardcoded' }
  return -not $profiles -and -not $rules
}
function Test-Audio {
  Add-Type -AssemblyName System.Speech
  $voice = $null
  try {
    $voice = New-Object Speech.Synthesis.SpeechSynthesizer
    $voice.Speak('Audio check')
    return $true
  } catch { return $false } finally { if ($voice) { $voice.Dispose() } }
}
function Test-CommandLinesOff {
  $key = Get-ItemProperty -Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\Audit' -ErrorAction SilentlyContinue
  return -not ($key -and $key.PSObject.Properties['ProcessCreationIncludeCmdLine_Enabled'] -and $key.ProcessCreationIncludeCmdLine_Enabled -eq 1)
}

. (Join-Path $PSScriptRoot 'storage.ps1')
$deployment = [ordered]@{ '-Installer' = $Installer; '-KitRoot' = $KitRoot; '-Out' = $Out; '-InstallRoot' = $InstallRoot; '-MachineRoot' = $MachineRoot; 'the test scripts' = $PSScriptRoot }
$roaming = [Environment]::GetFolderPath('ApplicationData', 'DoNotVerify')
$dataPaths = @('anarlog', 'hyprnote', 'com.hyprnote.stable' | ForEach-Object { Join-Path $roaming $_ }) + (Join-Path ([Environment]::GetFolderPath('LocalApplicationData', 'DoNotVerify')) 'com.hyprnote.stable')
foreach ($path in $dataPaths) { $deployment["the data folder $path"] = $path }
foreach ($name in @($deployment.Keys)) { $deployment[$name] = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($deployment[$name]) }
function Get-StorageCheck([string]$name) { return [pscustomobject]@{ name = $name; administrator = Get-StorageFacts $deployment; ordinary = $null } }
function Add-OrdinaryStorage($check) {
  $file = Join-Path $env:TEMP "anarlog-storage-$([guid]::NewGuid().ToString('N')).json"
  [void](Read-Host "Open an ordinary PowerShell window, not as administrator, and run:`n  powershell -NoProfile -File `"$(Join-Path $PSScriptRoot 'storage.ps1')`" -StorageResult `"$file`"`nIt checks this account's drives and folders. Press Enter when done")
  if (-not (Test-Path -LiteralPath $file)) { return }
  try { $check.ordinary = Get-Content -LiteralPath $file -Raw -Encoding UTF8 | ConvertFrom-Json } catch { }
  Remove-Item -LiteralPath $file
}
function Assert-LocalStorage($check, [bool]$bothWindows) {
  $findings = @(Get-StorageFindings $check $bothWindows)
  if (-not $findings.Count) { return }
  Write-Host 'INCONCLUSIVE: this machine is not confirmed to keep everything on local disks. Nothing was changed.'
  $findings | ForEach-Object { Write-Host "  - $($_.state): $($_.text)" }
  exit 2
}
$startStorage = Get-StorageCheck 'start'
Assert-LocalStorage $startStorage $false
Add-OrdinaryStorage $startStorage
Assert-LocalStorage $startStorage $true

$Installer = (Resolve-Path -LiteralPath $Installer).ProviderPath
$KitRoot = (Resolve-Path -LiteralPath $KitRoot).ProviderPath.TrimEnd('\', '/')
if (-not $Installer.StartsWith("$KitRoot$([IO.Path]::DirectorySeparatorChar)", [StringComparison]::OrdinalIgnoreCase)) { throw 'the installer must be inside the folder given as -KitRoot' }
if ([IO.Path]::GetExtension($Installer) -ne '.exe') { throw 'the supported Windows installer is an .exe' }
if ("$KitRoot\" -eq [IO.Path]::GetPathRoot($Installer) -or $KitRoot -eq $PSScriptRoot) { throw 'put the installer and the other deployment files in a folder of their own' }
$untracked = @(Get-ChildItem -LiteralPath $KitRoot -Recurse -File | Where-Object { $_.Extension -in '.msi', '.msp', '.msu', '.msix', '.msixbundle', '.appx', '.appxbundle', '.cab' })
if ($untracked.Count) { throw "Windows itself installs $($untracked.Name -join ', '), so that traffic could not be told apart from its own. Install it before the snapshot and take it out of the deployment files" }
if ("$(Get-ExecutionPolicy)" -eq 'AllSigned' -and "$((Get-AuthenticodeSignature -LiteralPath (Join-Path $PSScriptRoot 'analyze.ps1')).Status)" -ne 'Valid') { throw 'the execution policy needs signed scripts, and analyze.ps1 has no valid signature' }
$present = @(@($InstallRoot, $MachineRoot) + $dataPaths | Where-Object { Test-Path -LiteralPath $_ })
$conditions = [ordered]@{
  administrator = $true
  clean = $present.Count -eq 0
  isolated = Test-Isolated
  routed = Test-Routed
  hostsClean = Test-HostsClean
  outboundUnblocked = Test-OutboundUnblocked
  commandLinesOff = Test-CommandLinesOff
  audio = Test-Audio
}
$help = @{
  clean = "start from a clean snapshot; found $($present -join ', ')"
  isolated = 'Windows reports internet access; move this machine to an isolated virtual network'
  routed = 'give the isolated adapter static IPv4 and IPv6 addresses, a default gateway for each, and a DNS server, as the README shows'
  hostsClean = 'remove active hosts file entries and name resolution policy rules'
  outboundUnblocked = 'remove outbound firewall blocks; they would hide what Anarlog tries'
  commandLinesOff = 'turn off "Include command line in process creation events"'
  audio = 'connect speakers and install a Windows text-to-speech voice, so the synthetic meeting can play'
}
$blocked = @($conditions.Keys | Where-Object { -not $conditions[$_] })
if ($blocked.Count) {
  Write-Host 'INCONCLUSIVE: this machine is not ready. Nothing was changed.'
  $blocked | ForEach-Object { Write-Host "  - $($help[$_])" }
  exit 2
}
if (Test-Path -LiteralPath $Out) { throw "$Out already exists; use a new folder for each run" }
[void](New-Item -ItemType Directory -Path $Out)

function Get-Sha256([string]$path) { return (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant() }
function Get-RuntimeVersion {
  $key = Get-ItemProperty -Path 'HKLM:\SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64' -ErrorAction SilentlyContinue
  if ($key -and $key.Installed -eq 1) { return "$($key.Major).$($key.Minor).$($key.Bld)" }
  return $null
}
$mainExe = Join-Path $InstallRoot 'anarlog.exe'
$cliExe = Join-Path $InstallRoot 'anarlog-cli.exe'
$policyPath = Join-Path $MachineRoot 'managed_settings.json'
$models = Join-Path $MachineRoot 'models'
$system = Get-CimInstance Win32_OperatingSystem
$run = [ordered]@{
  schema = 1
  id = [guid]::NewGuid().ToString()
  os = "$($system.Caption) $($system.Version)"
  computer = [Net.Dns]::GetHostName()
  installer = [ordered]@{ path = $Installer; sha256 = Get-Sha256 $Installer; signature = "$((Get-AuthenticodeSignature -LiteralPath $Installer).Status)" }
  mainExe = $mainExe
  roots = @($InstallRoot, $MachineRoot, $KitRoot)
  policy = [ordered]@{ path = $policyPath; sha256 = $null; verified = $null; deviceOnly = $false; unchanged = $false }
  support = $null
  helpers = @()
  prerequisites = @()
  runtimeBefore = Get-RuntimeVersion
  runtimeAfter = $null
  scripts = [ordered]@{ run = Get-Sha256 $PSCommandPath; analyze = Get-Sha256 (Join-Path $PSScriptRoot 'analyze.ps1'); storage = Get-Sha256 (Join-Path $PSScriptRoot 'storage.ps1') }
  conditions = $conditions
  storage = @($startStorage)
  phases = @()
  controls = @()
  steps = [ordered]@{}
  snapshot = @()
  start = $null
  end = $null
  exported = $null
  stopped = $null
}
function Get-Now { return [DateTime]::UtcNow.ToString('o') }
function Update-NetworkConditions {
  if (-not (Test-Isolated)) { $conditions.isolated = $false }
  if (-not (Test-Routed)) { $conditions.routed = $false }
  if (-not (Test-HostsClean)) { $conditions.hostsClean = $false }
  if (-not (Test-OutboundUnblocked)) { $conditions.outboundUnblocked = $false }
}
function Start-Self([string]$arguments, [bool]$wait) {
  return Start-Process -FilePath (Get-Process -Id $PID).Path -ArgumentList "-NoProfile -NonInteractive -File `"$PSCommandPath`" $arguments" -PassThru -Wait:$wait -WindowStyle Hidden
}
function Stop-Watcher {
  if (-not $watcher) { return }
  [void](New-Item -ItemType File -Force -Path "$samples.stop")
  [void]$watcher.WaitForExit(30000)
  Remove-Item -LiteralPath "$samples.stop"
}
function Invoke-Control([string]$name) {
  if ($watcher.HasExited) { throw 'the network sampler stopped, so a lost connection could go unnoticed' }
  Update-NetworkConditions
  if ($name -ne 'start') { $run.storage += Get-StorageCheck $name }
  $lookup = "$([guid]::NewGuid().ToString('N')).anarlog-control.invalid"
  $file = Join-Path $Out 'control.json'
  $entry = [ordered]@{ name = $name; pid = 0; start = Get-Now; end = $null; dns = $lookup; tcp4 = $tcp4; tcp6 = $tcp6; udp4 = $udp4; loopbackPort = 0; reached = $false }
  $process = Start-Self "-Control $lookup -Result `"$file`"" $true
  $entry.pid = $process.Id
  $outcome = Get-Content -LiteralPath $file -Raw -Encoding UTF8 | ConvertFrom-Json
  Remove-Item -LiteralPath $file
  $entry.loopbackPort = $outcome.loopbackPort
  $entry.reached = $outcome.reached
  Start-Sleep -Seconds 1
  $entry.end = Get-Now
  $run.controls += $entry
  return $entry
}
function Test-ControlLogged($entry) {
  $since = [DateTime]::Parse($entry.start, $null, [Globalization.DateTimeStyles]::RoundtripKind).ToLocalTime()
  for ($attempt = 0; $attempt -lt 10; $attempt++) {
    $reached = @(Get-WinEvent -FilterHashtable @{ LogName = 'Security'; Id = 5156; StartTime = $since } -ErrorAction SilentlyContinue | Where-Object { "$($_.Properties[0].Value)" -eq "$($entry.pid)" } | ForEach-Object { "$($_.Properties[5].Value)" })
    $lookups = @(Get-WinEvent -FilterHashtable @{ LogName = $dnsChannel; Id = 3006, 3008; StartTime = $since } -ErrorAction SilentlyContinue | Where-Object { $_.ProcessId -eq $entry.pid })
    if ($reached -contains $tcp4 -and $reached -contains $tcp6 -and $lookups.Count) { return $true }
    Start-Sleep -Seconds 1
  }
  return $false
}
function Invoke-Phase([string]$name, [int]$minimum, [scriptblock]$body) {
  Write-Host "`n== $name =="
  $entry = [ordered]@{ name = $name; start = Get-Now; end = $null; seconds = 0 }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  & $body
  $settled = $clock.Elapsed.TotalSeconds + $minimum
  while ($clock.Elapsed.TotalSeconds -lt $settled) {
    Write-Progress -Activity "Observing: $name" -Status 'Leave the machine alone' -SecondsRemaining ([int]($settled - $clock.Elapsed.TotalSeconds))
    Start-Sleep -Seconds 1
  }
  Write-Progress -Activity "Observing: $name" -Completed
  $entry.end = Get-Now
  $entry.seconds = $clock.Elapsed.TotalSeconds
  $run.phases += $entry
  [void](Invoke-Control "after-$name")
}
function Wait-Operator([string]$instruction) { [void](Read-Host "$instruction`nPress Enter when done") }
function Confirm-Step([string]$step, [string]$question) {
  do { $answer = Read-Host "$question [y = yes, n = no, s = could not check]" } until ($answer -in 'y', 'n', 's')
  $run.steps[$step] = @{ y = 'pass'; n = 'fail'; s = 'skipped' }[$answer]
}
function Invoke-SyntheticMeeting {
  Add-Type -AssemblyName System.Speech
  $voice = New-Object Speech.Synthesis.SpeechSynthesizer
  try {
    $voice.Speak('This is a synthetic test meeting about Project Blue Heron. Alex will send the revised budget of forty two thousand by Friday. Sam will not change the launch date. We decided to keep the pilot at three sites. Priya owns the site checklist and will finish it on Tuesday. The next review of Project Blue Heron is on Monday morning.')
  } finally { $voice.Dispose() }
}
function Get-PolicyState {
  if (-not (Test-Path -LiteralPath $policyPath)) { return $null }
  $deviceOnly = $false
  try { $deviceOnly = (Get-Content -LiteralPath $policyPath -Raw -Encoding UTF8 | ConvertFrom-Json).settings.network_access -eq 'device_only' } catch { }
  return @{ sha256 = Get-Sha256 $policyPath; deviceOnly = $deviceOnly }
}
function Get-Prerequisites {
  $installed = @($run.helpers | ForEach-Object { Split-Path -Leaf $_ }) + 'anarlog.exe'
  $since = [DateTime]::Parse($run.start, $null, [Globalization.DateTimeStyles]::RoundtripKind).ToLocalTime()
  $ran = @(Get-WinEvent -FilterHashtable @{ LogName = 'Security'; Id = 4688; StartTime = $since } -ErrorAction SilentlyContinue | ForEach-Object { "$($_.Properties[5].Value)" })
  foreach ($file in @(Get-ChildItem -LiteralPath $KitRoot -Recurse -File -Filter '*.exe')) {
    if ($file.FullName -eq $Installer -or $installed -contains $file.Name) { continue }
    $preinstalled = $false
    if ($ran -notcontains $file.FullName) {
      do { $answer = Read-Host "$($file.Name) is in the deployment files but did not run. Was what it installs already on this machine before the test? [y = yes, n = no]" } until ($answer -in 'y', 'n')
      $preinstalled = $answer -eq 'y'
    }
    [ordered]@{ path = $file.FullName; preinstalled = $preinstalled }
  }
}
function Test-DeviceOnlySupport {
  if (-not (Test-Path -LiteralPath $cliExe)) { return $false }
  $encoding = [Console]::OutputEncoding
  try {
    [Console]::OutputEncoding = New-Object Text.UTF8Encoding($false)
    $access = ((& $cliExe doctor --json) -join "`n" | ConvertFrom-Json).data.network_access
    $run.support = $access
    return $access.supported -eq $true -and $access.effective -eq 'device_only'
  } catch { return $false } finally { [Console]::OutputEncoding = $encoding }
}
function Export-Log([string]$channel, [int[]]$ids, [string]$name) {
  $evtx = Join-Path $Out "$name.evtx"
  $any = ($ids | ForEach-Object { "EventID=$_" }) -join ' or '
  [void](Invoke-Native 'wevtutil.exe' @('epl', $channel, $evtx, "/q:*[System[($any) and TimeCreated[@SystemTime>='$($run.start)' and @SystemTime<='$($run.end)']]]"))
  $reader = New-Object Diagnostics.Eventing.Reader.EventLogReader($evtx, [Diagnostics.Eventing.Reader.PathType]::FilePath)
  $writer = New-Object IO.StreamWriter((Join-Path $Out "$name.xml"), $false, (New-Object Text.UTF8Encoding($false)))
  $count = 0
  try {
    $writer.WriteLine('<Events>')
    while ($logged = $reader.ReadEvent()) { $writer.WriteLine($logged.ToXml()); $logged.Dispose(); $count++ }
    $writer.WriteLine('</Events>')
  } finally { $writer.Dispose(); $reader.Dispose() }
  return $count
}

$samples = Join-Path $Out 'network.csv'
$watcher = $null
[void](Invoke-Native 'auditpol.exe' @('/backup', "/file:$auditFile"))
[ordered]@{ security = Get-LogSettings 'Security'; dns = Get-LogSettings $dnsChannel; models = $models } | ConvertTo-Json | Set-Content -LiteralPath $settingsFile -Encoding UTF8
try {
  Set-LogSettings 'Security' $true $logBytes
  Set-LogSettings $dnsChannel $true $logBytes
  foreach ($guid in $auditSubcategories) { [void](Invoke-Native 'auditpol.exe' @('/set', "/subcategory:$guid", '/success:enable', '/failure:enable')) }
  $conditions.auditing = Test-Auditing
  $conditions.dnsLogging = (Get-LogSettings $dnsChannel).enabled
  $conditions.supported = $false
  Start-Sleep -Seconds 2
  $run.start = Get-Now
  $watcher = Start-Self "-Watch `"$samples`" -WatchFor $PID" $false
  $run.snapshot = @(Get-CimInstance Win32_Process | ForEach-Object { [ordered]@{ pid = $_.ProcessId; path = $(if ($_.ExecutablePath) { $_.ExecutablePath } else { "$($_.Name)" }); protected = -not $_.ExecutablePath } })
  try {
    if (-not (Test-ControlLogged (Invoke-Control 'start'))) { throw 'Windows did not log a test connection and DNS lookup, so Anarlog could not be observed. Check that the isolated network is connected' }

    Invoke-Phase 'baseline' 600 { Write-Host 'Recording what Windows does on its own for 10 minutes. Do not open anything.' }

    Invoke-Phase 'install' 0 {
      Wait-Operator "Deploy as the IT guide describes: machine files and policy first, then $Installer. Do not open Anarlog."
      while (-not ($state = Get-PolicyState)) { Wait-Operator "$policyPath is missing. Put the policy in place before the first launch." }
      $run.policy.sha256 = $state.sha256
      $run.policy.deviceOnly = $state.deviceOnly
      $conditions.supported = Test-DeviceOnlySupport
      $run.policy.verified = Get-Now
      $run.helpers = @(Get-ChildItem -LiteralPath $InstallRoot, $MachineRoot -Recurse -File -Filter '*.exe' | Where-Object { $_.FullName -ne $mainExe -and $_.Name -ne 'uninstall.exe' } | ForEach-Object { $_.FullName })
      $run.prerequisites = @(Get-Prerequisites)
      $run.runtimeAfter = Get-RuntimeVersion
    }
    if (-not $run.policy.deviceOnly) { throw "$policyPath does not set network_access to device_only. Anarlog was not opened" }
    if (-not $conditions.supported) { throw 'this build does not report that device-only is in force, so it could go online. Anarlog was not opened' }

    Invoke-Phase 'first-launch' 120 { Wait-Operator 'Open Anarlog from the Start menu and finish setup without signing in.' }

    Invoke-Phase 'meeting' 120 {
      Wait-Operator 'Start a new recording in Anarlog. A synthetic meeting plays through the speakers after you press Enter.'
      Invoke-SyntheticMeeting
      Wait-Operator "Stop the recording. Wait for the transcript and summary, then search for 'Heron'.`nAdd the two Chinese tasks from the README to the memo and tick only the first. Export the meeting as PDF with Memo included. Do not open the file yet.`nIn a normal Command Prompt, also run: `"$cliExe`" meetings list"
      Confirm-Step 'recorded' 'Was the meeting recorded, and does it play back?'
      Confirm-Step 'transcribed' 'Did a transcript of the synthetic meeting appear?'
      Confirm-Step 'summarized' 'Did a summary of the synthetic meeting appear?'
      Confirm-Step 'searched' "Did searching for 'Heron' find the meeting?"
      Confirm-Step 'exported' 'Did the export create a PDF file?'
    }

    Invoke-Phase 'idle' 2100 { Write-Host 'Leave Anarlog open and idle for 35 minutes.' }

    Invoke-Phase 'exit' 120 {
      Wait-Operator 'Quit Anarlog from its tray menu.'
      Confirm-Step 'exited' 'Did Anarlog close?'
    }

    Invoke-Phase 'restart' 300 {
      Wait-Operator 'Open Anarlog again and open the recorded meeting.'
      Confirm-Step 'reopened' 'Are its recording, transcript and summary still there?'
      Write-Host 'Leave Anarlog open for five minutes.'
    }

    Invoke-Phase 'missing-model' 120 {
      Wait-Operator 'Quit Anarlog from its tray menu.'
      if (Test-Path -LiteralPath $models) { Move-Item -LiteralPath $models -Destination "$models.set-aside" } else { Wait-Operator "Remove the speech and summary models from $MachineRoot." }
      Wait-Operator 'Open Anarlog and start a new recording. The synthetic meeting plays after you press Enter.'
      Invoke-SyntheticMeeting
      Wait-Operator 'Stop the recording and open it.'
      Confirm-Step 'recording-kept' 'Was the recording kept, and does it play back?'
      Confirm-Step 'setup-guidance' 'Did Anarlog say how to add the missing models without going online?'
    }
    Wait-Operator "`nQuit Anarlog."
    $endStorage = Get-StorageCheck 'end'
    Add-OrdinaryStorage $endStorage
    $run.storage += $endStorage
  } catch { $run.stopped = $_.Exception.Message }
  Start-Sleep -Seconds 5
  $run.end = Get-Now
  Stop-Watcher
  Update-NetworkConditions
  $conditions.auditing = $conditions.auditing -and (Test-Auditing)
  $conditions.dnsLogging = $conditions.dnsLogging -and (Get-LogSettings $dnsChannel).enabled
  $state = Get-PolicyState
  $run.policy.unchanged = [bool]($state -and $state.sha256 -eq $run.policy.sha256)
  $run.exported = [ordered]@{
    security = Export-Log 'Security' @(4688, 4689, 4719, 1101, 1102, 1104, 5154, 5155, 5156, 5157) 'security'
    dns = Export-Log $dnsChannel @(3006, 3008) 'dns'
  }
  $run | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $Out 'run.json') -Encoding UTF8
  if (-not $run.stopped) {
    Confirm-Step 'pdf-readable' 'Recording of network activity is over. Open the exported PDF. Does it show a ticked box on the first task, an empty box on the second, and the same Chinese text as the README?'
    $run | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $Out 'run.json') -Encoding UTF8
  }
} finally {
  try { if ($watcher -and -not $watcher.HasExited) { Stop-Watcher } } catch { Write-Host "The network sampler did not stop cleanly: $($_.Exception.Message)" }
  [void](Restore-Settings)
}

& (Join-Path $PSScriptRoot 'analyze.ps1') -Evidence $Out
exit $LASTEXITCODE
