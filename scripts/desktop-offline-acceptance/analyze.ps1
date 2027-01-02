param([Parameter(Mandatory)][string]$Evidence)
Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'

$exitCodes = @{ PASS = 0; FAIL = 1; INCONCLUSIVE = 2 }
$reportJson = Join-Path $Evidence 'report.json'
$reportMarkdown = Join-Path $Evidence 'report.md'
Remove-Item -LiteralPath $reportJson, $reportMarkdown -ErrorAction SilentlyContinue
trap {
  $message = "The evidence could not be analyzed: $($_.Exception.Message) ($($_.InvocationInfo.ScriptLineNumber))"
  [ordered]@{ verdict = 'INCONCLUSIVE'; gaps = @($message) } | ConvertTo-Json | Set-Content -LiteralPath $reportJson -Encoding UTF8
  "# INCONCLUSIVE`n`n$message" | Set-Content -LiteralPath $reportMarkdown -Encoding UTF8
  Write-Host "INCONCLUSIVE: $message"
  exit 2
}

$minimumSeconds = [ordered]@{
  'baseline' = 600; 'install' = 0; 'first-launch' = 120; 'meeting' = 120; 'idle' = 2100
  'exit' = 120; 'restart' = 300; 'missing-model' = 120
}
$requiredSteps = [ordered]@{
  recorded = 'A synthetic meeting was recorded'
  transcribed = 'The meeting was transcribed on the device'
  summarized = 'The meeting was summarized on the device'
  searched = 'Search found the meeting'
  exported = 'The meeting was exported to a file'
  'pdf-readable' = 'The exported PDF showed a ticked box, an empty box and readable Chinese'
  exited = 'Anarlog quit when asked'
  reopened = 'The meeting was still there after a restart'
  'recording-kept' = 'The recording was kept when the models were missing'
  'setup-guidance' = 'Missing models produced offline setup instructions'
}
$requiredConditions = [ordered]@{
  administrator = 'the observer ran as administrator'
  clean = 'Anarlog and its data were absent before the run'
  isolated = 'Windows had no internet access before and after the run'
  routed = 'IPv4 and IPv6 default routes and a DNS server were present throughout the run'
  hostsClean = 'the hosts file and name resolution policy redirected nothing'
  outboundUnblocked = 'Windows Firewall had no outbound block that could change what Anarlog tries'
  commandLinesOff = 'process auditing did not collect command lines'
  auditing = 'connection and process auditing were on at the start and end'
  dnsLogging = 'DNS client logging was on at the start and end'
  supported = 'the installed build reported that it enforces device-only before its first launch'
}
$controlTargets = [ordered]@{
  dns = 'a DNS lookup'; tcp4 = 'an IPv4 TCP connection'; tcp6 = 'an IPv6 TCP connection'
  udp4 = 'a UDP send'; loopbackListen = 'a loopback listener'; loopbackOut = 'a loopback connection'; loopbackIn = 'a loopback accept'
}
$productNames = 'anarlog.so', 'hyprnote.com', 'char.com', 'posthog.com', 'sentry.io', 'crabnebula.cloud', 'crabnebula.app', 'huggingface.co', 'hf.co', 'github.com', 'githubusercontent.com'
$windowsNames = 'microsoft.com', 'microsoft.net', 'windows.com', 'windowsupdate.com', 'msftconnecttest.com', 'msftncsi.com', 'live.com', 'msn.com', 'bing.com', 'msedge.net', 'office.com', 'office.net', 'skype.com', 'digicert.com', 'onedrive.com', 'microsoftonline.com', 'msauth.net', 'msftauth.net', 's-microsoft.com'

. (Join-Path $PSScriptRoot 'storage.ps1')
function ConvertTo-Utc($value) {
  if ($value -is [datetime]) { return $value.ToUniversalTime() }
  return [DateTimeOffset]::Parse([string]$value, [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::AssumeUniversal).UtcDateTime
}
function ConvertTo-ProcessId([string]$value) {
  if ($value.StartsWith('0x')) { return [Convert]::ToInt64($value.Substring(2), 16) }
  return [long]$value
}
function ConvertTo-PathKey([string]$path) {
  return ($path.ToLowerInvariant().Replace('/', '\') -replace '^\\\\\?\\', '' -replace '^\\device\\harddiskvolume\d+', '' -replace '^[a-z]:', '').TrimEnd('\')
}
function Test-NameUnder([string]$name, [string[]]$suffixes) {
  foreach ($suffix in $suffixes) { if ($name -eq $suffix -or $name.EndsWith(".$suffix")) { return $true } }
  return $false
}
function Test-WindowsPath([string]$path) {
  $key = ConvertTo-PathKey $path
  return $key -eq 'system' -or $key.StartsWith('\windows\') -or $key.StartsWith('\program files\windows ') -or $key.StartsWith('protected windows process\') -or $key.Contains('\microsoft\') -or $key.StartsWith('\program files\windowsapps\microsoft')
}
function Get-AddressClass([string]$text) {
  $address = $null
  if (-not [Net.IPAddress]::TryParse(($text -replace '%.*$', ''), [ref]$address)) { return 'unreadable' }
  if ($address.IsIPv4MappedToIPv6) { $address = $address.MapToIPv4() }
  if ([Net.IPAddress]::IsLoopback($address)) { return 'loopback' }
  $b = $address.GetAddressBytes()
  if ($b.Length -eq 4) {
    if ($b[0] -ge 224) { return 'multicast' }
    if ($b[0] -eq 10 -or ($b[0] -eq 172 -and ($b[1] -band 0xF0) -eq 16) -or ($b[0] -eq 192 -and $b[1] -eq 168) -or ($b[0] -eq 169 -and $b[1] -eq 254)) { return 'lan' }
    return 'internet'
  }
  if ($b[0] -eq 0xFF) { return 'multicast' }
  if (($b[0] -band 0xFE) -eq 0xFC -or ($b[0] -eq 0xFE -and ($b[1] -band 0xC0) -eq 0x80)) { return 'lan' }
  return 'internet'
}
function Read-Events([string]$name) {
  $document = New-Object Xml.XmlDocument
  $document.Load((Join-Path (Resolve-Path -LiteralPath $Evidence).ProviderPath $name))
  foreach ($node in $document.DocumentElement.ChildNodes) {
    $system = $node['System']
    $data = @{}
    if ($node['EventData']) {
      foreach ($item in $node['EventData'].ChildNodes) { $data[$item.GetAttribute('Name')] = $item.InnerText }
    }
    $execution = $system['Execution']
    [pscustomobject]@{
      Id = [int]$system['EventID'].InnerText
      Record = [long]$system['EventRecordID'].InnerText
      Time = ConvertTo-Utc $system['TimeCreated'].GetAttribute('SystemTime')
      Sender = if ($execution) { $execution.GetAttribute('ProcessID') } else { '0' }
      Data = $data
    }
  }
}

$run = Get-Content -LiteralPath (Join-Path $Evidence 'run.json') -Raw -Encoding UTF8 | ConvertFrom-Json
if ((Get-Prop $run 'schema') -ne 1) { throw 'run.json is missing or uses an unsupported schema' }
$gaps = New-Object Collections.Generic.List[string]
$attempts = [ordered]@{}
$background = [ordered]@{}
$loopback = [ordered]@{}
$newWindowsNames = @{}

$security = @(Read-Events 'security.xml' | Sort-Object Record)
$dns = @(Read-Events 'dns.xml' | Sort-Object Record)
if ($security.Count -ne $run.exported.security) { $gaps.Add("The security log export holds $($security.Count) events but $($run.exported.security) were exported.") }
if ($dns.Count -ne $run.exported.dns) { $gaps.Add("The DNS log export holds $($dns.Count) events but $($run.exported.dns) were exported.") }

$runStart = ConvertTo-Utc $run.start
$runEnd = ConvertTo-Utc $run.end
$installerKey = ConvertTo-PathKey $run.installer.path
$mainKey = ConvertTo-PathKey $run.mainExe
$roots = @($run.roots | ForEach-Object { ConvertTo-PathKey $_ })
$phases = @($run.phases | ForEach-Object {
    [pscustomobject]@{ Name = $_.name; Start = ConvertTo-Utc $_.start; End = ConvertTo-Utc $_.end; Seconds = [double]$_.seconds }
  })
$controls = @($run.controls | ForEach-Object {
    [pscustomobject]@{ Name = $_.name; Pid = [long]$_.pid; Start = ConvertTo-Utc $_.start; End = ConvertTo-Utc $_.end; Source = $_; Seen = @{} }
  })

function Test-SubjectPath([string]$key) {
  if ($key -eq $installerKey) { return $true }
  foreach ($root in $roots) { if ($root -and $key.StartsWith("$root\")) { return $true } }
  return $false
}
function Get-PhaseName([datetime]$time) {
  foreach ($phase in $phases) { if ($time -ge $phase.Start -and $time -le $phase.End) { return $phase.Name } }
  return 'between phases'
}

$processes = @{}
$started = New-Object Collections.Generic.List[object]
function Add-ProcessRecord([long]$id, [string]$path, [string]$origin, [datetime]$start) {
  $record = [pscustomobject]@{ Id = $id; Path = $path; Key = ConvertTo-PathKey $path; Origin = $origin; Start = $start; End = [datetime]::MaxValue; Control = $null }
  if (-not $processes.ContainsKey($id)) { $processes[$id] = New-Object Collections.Generic.List[object] }
  foreach ($earlier in $processes[$id]) { if ($earlier.End -gt $start) { $earlier.End = $start } }
  $processes[$id].Add($record)
  return $record
}
function Find-ProcessRecord([long]$id, [datetime]$time) {
  if (-not $processes.ContainsKey($id)) { return $null }
  $records = $processes[$id]
  for ($i = $records.Count - 1; $i -ge 0; $i--) {
    if ($records[$i].Start -le $time -and $records[$i].End -ge $time) { return $records[$i] }
  }
  for ($i = $records.Count - 1; $i -ge 0; $i--) {
    if ($records[$i].Start -le $time.AddSeconds(2) -and $records[$i].End -ge $time.AddSeconds(-2)) { return $records[$i] }
  }
  return $null
}
foreach ($process in $run.snapshot) {
  $path = if ($process.protected) { "Protected Windows process\$($process.path)" } else { $process.path }
  $origin = if (Test-SubjectPath (ConvertTo-PathKey $path)) { 'anarlog' } else { 'other' }
  [void](Add-ProcessRecord ([long]$process.pid) $path $origin ([datetime]::MinValue))
  if ($origin -eq 'anarlog') { $gaps.Add("Anarlog was already running when the run started: $($process.path).") }
}
foreach ($logged in $security) {
  if ($logged.Id -eq 4688) {
    $path = $logged.Data['NewProcessName']
    $id = ConvertTo-ProcessId $logged.Data['NewProcessId']
    $parent = Find-ProcessRecord (ConvertTo-ProcessId $logged.Data['ProcessId']) $logged.Time
    $control = $controls | Where-Object { $_.Pid -eq $id -and $logged.Time -ge $_.Start -and $logged.Time -le $_.End } | Select-Object -First 1
    $origin = if (Test-SubjectPath (ConvertTo-PathKey $path)) { 'anarlog' }
    elseif ($parent -and $parent.Origin -eq 'anarlog') { 'anarlog' }
    elseif ($control) { 'control' }
    elseif (-not $parent) { 'unknown' }
    elseif ($parent.Origin -eq 'control') { 'other' }
    else { $parent.Origin }
    $record = Add-ProcessRecord $id $path $origin $logged.Time
    if ($origin -eq 'control') { $record.Control = $control }
    $started.Add($record)
  } elseif ($logged.Id -eq 4689) {
    $record = Find-ProcessRecord (ConvertTo-ProcessId $logged.Data['ProcessId']) $logged.Time
    if ($record) { $record.End = $logged.Time }
  }
}

function Add-Attempt([string]$kind, [string]$process, [string]$target, [string]$outcome, [datetime]$time) {
  $phase = Get-PhaseName $time
  $key = "$phase|$kind|$process|$target|$outcome"
  if (-not $attempts.Contains($key)) {
    $attempts[$key] = [pscustomobject]@{ phase = $phase; kind = $kind; process = $process; target = $target; outcome = $outcome; count = 0; first = $time.ToString('o') }
  }
  $attempts[$key].count++
}
function Add-Count($table, [string]$key) {
  if (-not $table.Contains($key)) { $table[$key] = 0 }
  $table[$key]++
}
function Add-Gap([string]$text) { if (-not $gaps.Contains($text)) { $gaps.Add($text) } }

$protocols = @{ '1' = 'ICMP'; '6' = 'TCP'; '17' = 'UDP'; '58' = 'ICMPv6' }
$flows = foreach ($logged in $security) {
  if ($logged.Id -notin 5154, 5155, 5156, 5157) { continue }
  $data = $logged.Data
  $listening = $logged.Id -in 5154, 5155
  $id = ConvertTo-ProcessId $(if ($data.ContainsKey('ProcessID')) { $data['ProcessID'] } else { $data['ProcessId'] })
  $key = ConvertTo-PathKey $data['Application']
  $record = Find-ProcessRecord $id $logged.Time
  if ($record -and $key -and $record.Key -ne $key -and $record.Key.Split('\')[-1] -ne $key.Split('\')[-1]) { $record = $null }
  $origin = if (Test-SubjectPath $key) { 'anarlog' } elseif ($record) { $record.Origin } else { 'unknown' }
  $direction = if ($listening) { 'listen' } elseif ($data['Direction'] -eq '%%14593') { 'out' } elseif ($data['Direction'] -eq '%%14592') { 'in' } else { throw "Unknown direction in security event $($logged.Record)" }
  [pscustomobject]@{
    Time = $logged.Time; Origin = $origin; Path = $data['Application']; Direction = $direction
    Control = if ($record) { $record.Control } else { $null }
    Protocol = $data['Protocol']; Blocked = $logged.Id -in 5155, 5157
    LocalAddress = $data['SourceAddress']; LocalPort = $data['SourcePort']
    RemoteAddress = $data['DestAddress']; RemotePort = $data['DestPort']
  }
}
$flows = @($flows)
$lookups = @(foreach ($logged in $dns) {
    if ($logged.Id -notin 3006, 3008) { continue }
    $record = Find-ProcessRecord ([long]$logged.Sender) $logged.Time
    [pscustomobject]@{
      Time = $logged.Time; Id = $logged.Id; Name = $logged.Data['QueryName'].TrimEnd('.').ToLowerInvariant()
      Origin = if ($record) { $record.Origin } else { 'unknown' }
      Path = if ($record) { $record.Path } else { "process $($logged.Sender)" }
      Control = if ($record) { $record.Control } else { $null }
    }
  })

$baselinePhase = $phases | Where-Object Name -eq 'baseline' | Select-Object -First 1
$baselineEnd = if ($baselinePhase) { $baselinePhase.End } else { $runStart }
$baselineNames = @{}
foreach ($lookup in $lookups) { if ($lookup.Origin -eq 'other' -and $lookup.Time -le $baselineEnd) { $baselineNames[$lookup.Name] = $true } }
$baselineTargets = @{}
$baselinePaths = @{}
foreach ($flow in $flows) { if ($flow.Origin -eq 'other' -and $flow.Direction -eq 'out' -and $flow.Time -le $baselineEnd) { $baselineTargets["$($flow.Protocol)|$($flow.RemoteAddress)|$($flow.RemotePort)"] = $true; $baselinePaths[(ConvertTo-PathKey $flow.Path)] = $true } }
$controlNames = @($controls | ForEach-Object { $_.Source.dns })

$ownPorts = @{}
$accepts = @{}
foreach ($flow in $flows) {
  if ($flow.Direction -eq 'listen' -and $flow.Origin -eq 'anarlog') { $ownPorts["$($flow.Protocol)|$($flow.LocalPort)"] = $true }
  if ($flow.Direction -ne 'in' -or $flow.Blocked) { continue }
  $key = "$($flow.Protocol)|$($flow.LocalPort)|$($flow.RemotePort)"
  if (-not $accepts.ContainsKey($key)) { $accepts[$key] = New-Object Collections.Generic.List[object] }
  $accepts[$key].Add($flow)
}

foreach ($flow in $flows) {
  $protocol = if ($protocols.ContainsKey($flow.Protocol)) { $protocols[$flow.Protocol] } else { "protocol $($flow.Protocol)" }
  $outcome = if ($flow.Blocked) { 'blocked by Windows' } else { 'allowed by Windows' }
  if ($flow.Origin -eq 'control') {
    $source = $flow.Control.Source
    $target = "$($flow.Protocol)|$($flow.RemoteAddress)|$($flow.RemotePort)"
    if ($flow.Direction -eq 'out' -and $target -eq "6|$($source.tcp4)|443") { $flow.Control.Seen['tcp4'] = $true }
    if ($flow.Direction -eq 'out' -and $target -eq "6|$($source.tcp6)|443") { $flow.Control.Seen['tcp6'] = $true }
    if ($flow.Direction -eq 'out' -and $target -eq "17|$($source.udp4)|9") { $flow.Control.Seen['udp4'] = $true }
    if ($flow.Direction -eq 'out' -and $target -eq "6|127.0.0.1|$($source.loopbackPort)") { $flow.Control.Seen['loopbackOut'] = $true }
    if ($flow.Direction -eq 'listen' -and $flow.LocalPort -eq [string]$source.loopbackPort) { $flow.Control.Seen['loopbackListen'] = $true }
    if ($flow.Direction -eq 'in' -and $flow.Protocol -eq '6' -and $flow.LocalPort -eq [string]$source.loopbackPort) { $flow.Control.Seen['loopbackIn'] = $true }
    continue
  }
  $localClass = Get-AddressClass $flow.LocalAddress
  if ($flow.Direction -eq 'listen') {
    if ($flow.Origin -eq 'anarlog' -and $localClass -ne 'loopback') { Add-Attempt 'listener' $flow.Path "$protocol $($flow.LocalAddress) port $($flow.LocalPort)" $outcome $flow.Time }
    continue
  }
  $remoteClass = Get-AddressClass $flow.RemoteAddress
  $remote = "$protocol $($flow.RemoteAddress) port $($flow.RemotePort) ($remoteClass)"
  if ($flow.Origin -eq 'anarlog') {
    if ($flow.Direction -eq 'in') {
      if ($remoteClass -ne 'loopback' -or $localClass -ne 'loopback') { Add-Attempt 'inbound' $flow.Path $remote $outcome $flow.Time }
      continue
    }
    if ($remoteClass -ne 'loopback') { Add-Attempt 'connection' $flow.Path $remote $outcome $flow.Time; continue }
    $peer = $null
    $key = "$($flow.Protocol)|$($flow.RemotePort)|$($flow.LocalPort)"
    if ($accepts.ContainsKey($key)) { $peer = $accepts[$key] | Where-Object { [Math]::Abs(($_.Time - $flow.Time).TotalSeconds) -le 10 } | Select-Object -First 1 }
    if ($peer -and $peer.Origin -eq 'anarlog') { Add-Count $loopback "$($flow.Path) to $($peer.Path), port $($flow.RemotePort)" }
    elseif ($peer) { Add-Attempt 'local program' $flow.Path "$($peer.Path) on $($flow.RemoteAddress) port $($flow.RemotePort), which is not part of Anarlog and could relay" $outcome $flow.Time }
    elseif ($ownPorts.ContainsKey("$($flow.Protocol)|$($flow.RemotePort)")) { Add-Count $loopback "$($flow.Path) to its own port $($flow.RemotePort) while nothing was accepting" }
    else { Add-Gap "$($flow.Path) tried $($flow.RemoteAddress) port $($flow.RemotePort) during '$(Get-PhaseName $flow.Time)', but nothing answered and Anarlog never opened that port. Either its engine failed to start or it was looking for another local program." }
    continue
  }
  if ($flow.Direction -ne 'out' -or $remoteClass -eq 'loopback') { continue }
  if ($flow.Origin -eq 'unknown') { Add-Gap "Traffic from $($flow.Path) to $remote during '$(Get-PhaseName $flow.Time)' could not be attributed to Anarlog or Windows."; continue }
  $broadcast = $flow.Protocol -eq '17' -and $flow.RemoteAddress -eq ($flow.LocalAddress -replace '\.\d+$', '.255')
  $newTarget = $remoteClass -ne 'multicast' -and -not $broadcast -and -not $baselineTargets.ContainsKey("$($flow.Protocol)|$($flow.RemoteAddress)|$($flow.RemotePort)")
  $newProgram = -not (Test-WindowsPath $flow.Path) -and -not $baselinePaths.ContainsKey((ConvertTo-PathKey $flow.Path))
  if ((ConvertTo-PathKey $flow.Path) -eq 'system' -and $remoteClass -ne 'multicast' -and -not $broadcast -and ($flow.Protocol -eq '6' -or $flow.RemotePort -eq '443')) {
    Add-Gap "$($flow.Path) contacted $remote during '$(Get-PhaseName $flow.Time)'. Windows opens file shares under that name for any program, so it could have acted for Anarlog."
    continue
  }
  if ($flow.Time -gt $baselineEnd -and ($newTarget -or $newProgram)) {
    Add-Gap "$($flow.Path) contacted $remote during '$(Get-PhaseName $flow.Time)' and never did so during the baseline. Review whether it acted for Anarlog."
    continue
  }
  Add-Count $background "$($flow.Path): connections"
}

$asked = @{}
foreach ($lookup in $lookups) { if ($lookup.Id -eq 3006) { $asked["$($lookup.Path)|$($lookup.Name)"] = $true } }
foreach ($lookup in $lookups) {
  if ($lookup.Origin -eq 'control') {
    if ($lookup.Name -eq $lookup.Control.Source.dns) { $lookup.Control.Seen['dns'] = $true }
    continue
  }
  if ($lookup.Name -eq 'localhost' -or $lookup.Name.EndsWith('.localhost')) { continue }
  if ($lookup.Origin -eq 'anarlog') {
    if ($lookup.Id -eq 3006 -or -not $asked.ContainsKey("$($lookup.Path)|$($lookup.Name)")) { Add-Attempt 'DNS lookup' $lookup.Path $lookup.Name 'looked up' $lookup.Time }
    continue
  }
  if ($controlNames -contains $lookup.Name) { continue }
  if (Test-NameUnder $lookup.Name $productNames) { Add-Attempt 'DNS lookup' "$($lookup.Path) (not started by Anarlog)" $lookup.Name 'looked up' $lookup.Time; continue }
  if ($lookup.Origin -eq 'unknown') { Add-Gap "A DNS lookup of $($lookup.Name) by $($lookup.Path) during '$(Get-PhaseName $lookup.Time)' could not be attributed to Anarlog or Windows."; continue }
  if (-not $baselineNames.ContainsKey($lookup.Name)) {
    if (-not (Test-NameUnder $lookup.Name $windowsNames) -or -not (Test-WindowsPath $lookup.Path)) {
      Add-Gap "$($lookup.Path) looked up $($lookup.Name) during '$(Get-PhaseName $lookup.Time)' and never did so during the baseline. Review whether it acted for Anarlog."
      continue
    }
    $newWindowsNames[$lookup.Name] = $true
  } elseif ($lookup.Time -gt $baselineEnd -and -not (Test-NameUnder $lookup.Name $windowsNames) -and $lookup.Name -notin 'wpad', "$(Get-Prop $run 'computer')") {
    Add-Gap "$($lookup.Path) looked up $($lookup.Name) during '$(Get-PhaseName $lookup.Time)'. It also did so during the baseline, but the name is not Microsoft's, so it could be a file server Windows contacted for Anarlog."
    continue
  }
  Add-Count $background "$($lookup.Path): DNS lookups"
}

foreach ($name in $requiredConditions.Keys) {
  if ((Get-Prop $run.conditions $name) -ne $true) { $gaps.Add("Not confirmed: $($requiredConditions[$name]).") }
}
$interruptions = @{ 1101 = 'Windows dropped audit events'; 1102 = 'the security log was cleared'; 1104 = 'the security log filled up'; 4719 = 'the audit policy changed' }
foreach ($logged in $security) { if ($interruptions.ContainsKey($logged.Id)) { Add-Gap "Observation was interrupted: $($interruptions[$logged.Id]) at $($logged.Time.ToString('o'))." } }

$previous = $runStart
$allowed = 30
foreach ($sample in @(Import-Csv -LiteralPath (Join-Path $Evidence 'network.csv')) + $null) {
  $time = if ($sample) { ConvertTo-Utc $sample.time } else { $runEnd }
  if (($time - $previous).TotalSeconds -gt $allowed) { Add-Gap "Observation paused for $([int]($time - $previous).TotalSeconds) seconds during '$(Get-PhaseName $previous)', for example because the machine slept." }
  $previous = $time
  $allowed = 10
  if (-not $sample) { break }
  if ($sample.routed -ne '1') { Add-Gap "The network was disconnected or lost its route during '$(Get-PhaseName $time)'. Windows can refuse a connection then without logging it, so silence proves nothing." }
  if ($sample.isolated -ne '1') { Add-Gap "Windows reported internet access during '$(Get-PhaseName $time)', so the network was not isolated." }
}
$notCovered = @()
if ($run.runtimeBefore) { $notCovered += "Microsoft Visual C++ runtime $($run.runtimeBefore) was on the machine before the run, so its installation was not observed." }
$prerequisiteRan = $run.prerequisites | Where-Object { $path = ConvertTo-PathKey $_.path; $started | Where-Object Key -eq $path }
if ($run.runtimeAfter -and $run.runtimeAfter -ne $run.runtimeBefore -and -not $prerequisiteRan) { $gaps.Add("Microsoft Visual C++ runtime $($run.runtimeAfter) was installed during the run by something outside the deployment files, so its installation was not observed.") }
foreach ($prerequisite in $run.prerequisites) {
  $key = ConvertTo-PathKey $prerequisite.path
  if ($started | Where-Object Key -eq $key) { continue }
  if ($prerequisite.preinstalled) { $notCovered += "$($prerequisite.path) did not run. The operator said what it installs was already there, so it was not observed." }
  else { $gaps.Add("$($prerequisite.path) is part of the deployment but never ran, so it was not observed.") }
}
$storageChecks = [ordered]@{}
$storageProblems = [ordered]@{}
foreach ($name in @('start') + @($phases | ForEach-Object { "after-$($_.Name)" }) + 'end') {
  $check = @(Get-Prop $run 'storage') | Where-Object { (Get-Prop $_ 'name') -eq $name } | Select-Object -First 1
  $findings = @(Get-StorageFindings $check ($name -in 'start', 'end'))
  $storageChecks[$name] = if (-not $findings.Count) { 'local only' } elseif (@($findings | Where-Object state -eq 'found').Count) { 'not local only' } else { 'unknown' }
  foreach ($finding in $findings) {
    $key = "$(if ($finding.state -eq 'found') { 'Storage was not local only' } else { 'Storage could not be confirmed as local' }): $($finding.text)"
    if (-not $storageProblems.Contains($key)) { $storageProblems[$key] = @() }
    $storageProblems[$key] += $name
  }
}
foreach ($key in $storageProblems.Keys) { $gaps.Add("$key. Checks: $($storageProblems[$key] -join ', ').") }
$stopped = Get-Prop $run 'stopped'
if ($stopped) { $gaps.Insert(0, "The run stopped early: $stopped.") }
$phaseNames = @($phases | ForEach-Object { $_.Name })
$missing = @($minimumSeconds.Keys | Where-Object { $phaseNames -notcontains $_ })
if ($missing.Count) { $gaps.Add("Phases not run: $($missing -join ', ').") }
foreach ($name in $minimumSeconds.Keys) {
  $phase = $phases | Where-Object Name -eq $name | Select-Object -First 1
  if (-not $phase) { continue }
  if ($phase.Seconds -lt $minimumSeconds[$name]) { $gaps.Add("The '$name' phase lasted $([int]$phase.Seconds) seconds; it needs $($minimumSeconds[$name]).") }
  if ([Math]::Abs(($phase.End - $phase.Start).TotalSeconds - $phase.Seconds) -gt 5) { $gaps.Add("The clock changed during the '$name' phase, so its events cannot be placed.") }
  if ($phase.Start -lt $runStart -or $phase.End -gt $runEnd) { $gaps.Add("The '$name' phase falls outside the exported window.") }
}
foreach ($name in @('start') + @($phaseNames | ForEach-Object { "after-$_" })) {
  $control = $controls | Where-Object Name -eq $name | Select-Object -First 1
  if (-not $control) { $gaps.Add("The '$name' control was not run."); continue }
  $missed = @($controlTargets.Keys | Where-Object { -not $control.Seen.ContainsKey($_) } | ForEach-Object { $controlTargets[$_] })
  if ($missed.Count) { $gaps.Add("The '$name' control made $($missed -join ', ') that the logs did not record, so a missing Anarlog event proves nothing.") }
  if ($control.Source.reached) { $gaps.Add("The '$name' control got an answer from a reserved test address or name, so the network is not isolated.") }
}

function Get-MainStarts([string]$phaseName) {
  $phase = $phases | Where-Object Name -eq $phaseName | Select-Object -First 1
  if (-not $phase) { return }
  $started | Where-Object { $_.Key -eq $mainKey -and $_.Start -ge $phase.Start -and $_.Start -le $phase.End }
}
$installPhase = $phases | Where-Object Name -eq 'install' | Select-Object -First 1
if ($installPhase -and -not ($started | Where-Object { $_.Key -eq $installerKey -and $_.Start -ge $installPhase.Start -and $_.Start -le $installPhase.End })) { $gaps.Add('The installer was not seen running during the install phase.') }
foreach ($name in 'first-launch', 'restart', 'missing-model') {
  if ($phaseNames -contains $name -and -not (Get-MainStarts $name)) { $gaps.Add("Anarlog was not seen starting during the '$name' phase.") }
}
foreach ($name in 'meeting', 'idle') {
  $phase = $phases | Where-Object Name -eq $name | Select-Object -First 1
  if ($phase -and -not ($started | Where-Object { $_.Key -eq $mainKey -and $_.Start -le $phase.Start -and $_.End -ge $phase.End })) { $gaps.Add("Anarlog did not stay running through the '$name' phase.") }
}
$leftRunning = @()
$exitPhase = $phases | Where-Object Name -eq 'exit' | Select-Object -First 1
if ($exitPhase) {
  $leftRunning = @($started | Where-Object { $_.Origin -eq 'anarlog' -and $_.Start -le $exitPhase.End -and $_.End -gt $exitPhase.End } | ForEach-Object { $_.Path } | Sort-Object -Unique)
}
$firstStart = $started | Where-Object Key -eq $mainKey | Sort-Object Start | Select-Object -First 1
if ((Get-Prop $run.policy 'deviceOnly') -ne $true) { $gaps.Add('No admin policy setting network_access to device_only was recorded.') }
elseif ($firstStart -and $firstStart.Start -lt (ConvertTo-Utc $run.policy.verified)) { $gaps.Add('Anarlog started before the admin policy was confirmed in place.') }
if ((Get-Prop $run.policy 'unchanged') -ne $true) { $gaps.Add('The admin policy was not confirmed unchanged at the end of the run.') }
foreach ($helper in $run.helpers) {
  $key = ConvertTo-PathKey $helper
  if (-not ($started | Where-Object Key -eq $key)) { $gaps.Add("The bundled helper $helper never ran, so it was not observed.") }
}

$workflow = [ordered]@{}
$workflowFailures = @()
$unchecked = @()
foreach ($step in $requiredSteps.Keys) {
  $answer = Get-Prop $run.steps $step
  $workflow[$step] = if ($answer -in 'pass', 'fail') { $answer } else { 'not checked' }
  if ($answer -eq 'fail') { $workflowFailures += $requiredSteps[$step] }
  elseif ($answer -ne 'pass') { $unchecked += $requiredSteps[$step] }
}
if ($unchecked.Count) { $gaps.Add("Not checked: $($unchecked -join '; ').") }
foreach ($path in $leftRunning) { $workflowFailures += "Nothing from Anarlog runs after quitting (still running: $path)" }

$found = @($attempts.Values)
$verdict = if ($found.Count -or $workflowFailures.Count) { 'FAIL' } elseif ($gaps.Count) { 'INCONCLUSIVE' } else { 'PASS' }
$network = if ($found.Count) { 'attempts recorded' } elseif ($gaps.Count) { 'not established' } else { 'no attempts recorded' }
$evidenceFiles = @(Get-ChildItem -LiteralPath $Evidence -File | Where-Object { $_.Name -notin 'report.json', 'report.md' } | Sort-Object Name | ForEach-Object {
    [ordered]@{ name = $_.Name; sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant() }
  })
$limits = @(
  'The result covers this installer, policy, machine and time window only.'
  'The network never answers, so behavior that follows a successful reply is not exercised; the attempt that would come first is.'
  'Work Windows itself does at an application''s request appears under the Windows process. New Windows names are listed for review.'
  'Traffic that bypasses the Windows Filtering Platform, such as a kernel driver''s, is outside this method.'
  'The network connection is sampled about every two seconds; a shorter interruption may go unnoticed.'
  'Storage is checked before the run, after each phase and at the end. Other programs that copy files elsewhere, network disks that look local and drives shared by a virtual machine host are not detected; check them by hand.'
  'Tasks that run less often than the idle phase are seen only when they also run at launch.'
)
[ordered]@{
  verdict = $verdict; network = $network; run = $run.id; observedOn = $run.os; start = $run.start; end = $run.end
  installer = $run.installer; policy = $run.policy; attempts = $found; workflow = $workflow; workflowFailures = $workflowFailures
  notCovered = $notCovered; storage = $storageChecks
  gaps = @($gaps); loopback = $loopback; background = $background; newWindowsNames = @($newWindowsNames.Keys | Sort-Object)
  limits = $limits; evidence = $evidenceFiles
} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $reportJson -Encoding UTF8

function Format-Cell([string]$text) { return $text.Replace('|', '\|') }
$meaning = @{
  PASS = 'The logs recorded no outbound connection, DNS lookup or network listener by Anarlog, its installer or its helpers beyond this device, every control was recorded, and every workflow step worked.'
  FAIL = 'Anarlog did something the device-only setup does not allow, or a workflow step failed. A blocked call counts as an attempt.'
  INCONCLUSIVE = 'The run did not observe enough to say whether Anarlog made an outbound attempt. Fix the items below and run it again from a clean snapshot.'
}
$lines = @("# $verdict", '', $meaning[$verdict], '')
if ($notCovered.Count) { $lines += '**Not covered by this result:**', ''; $lines += $notCovered | ForEach-Object { "- $_" }; $lines += '' }
$lines += @(
  "- Network: $network"
  "- Observed on: $($run.os)"
  "- Window: $($runStart.ToString('u')) to $($runEnd.ToString('u'))"
  "- Installer: $($run.installer.path) (SHA-256 $($run.installer.sha256), signature $($run.installer.signature))"
  "- Observed as part of the deployment: everything run from $($run.roots -join ', ')"
  "- Policy: $($run.policy.path) (SHA-256 $($run.policy.sha256))"
  "- Test scripts: run.ps1 $($run.scripts.run), analyze.ps1 $($run.scripts.analyze), storage.ps1 $(Get-Prop $run.scripts 'storage')"
  "- Events read: $($security.Count) security, $($dns.Count) DNS"
)
if ($found.Count) {
  $lines += '', '## Attempts', '', '| Phase | Kind | Process | Target | Outcome | Count |', '| --- | --- | --- | --- | --- | --- |'
  $lines += $found | ForEach-Object { "| $($_.phase) | $($_.kind) | $(Format-Cell $_.process) | $(Format-Cell $_.target) | $($_.outcome) | $($_.count) |" }
}
if ($gaps.Count) { $lines += '', '## Observation gaps', ''; $lines += $gaps | ForEach-Object { "- $_" } }
$startAccount = Get-Prop (@(Get-Prop $run 'storage') | Select-Object -First 1) 'administrator'
$lines += '', '## Storage', '', "Account $(Get-Prop $startAccount 'account'), Windows session $(Get-Prop $startAccount 'session'). The first and last checks cover the administrator window and the ordinary window Anarlog runs from; the others cover the administrator window.", ''
$lines += $storageChecks.Keys | ForEach-Object { "- ${_}: $($storageChecks[$_])" }
$lines += '', '## Workflow (confirmed by the operator)', ''
$lines += $requiredSteps.Keys | ForEach-Object { "- $($requiredSteps[$_]): $($workflow[$_])" }
$lines += $workflowFailures | ForEach-Object { "- Failed: $_" }
if ($loopback.Count) { $lines += '', '## Anarlog''s own on-device IPC (not outbound)', ''; $lines += $loopback.Keys | ForEach-Object { "- ${_}: $($loopback[$_])" } }
if ($background.Count) { $lines += '', '## Windows background activity, not Anarlog', ''; $lines += $background.Keys | ForEach-Object { "- ${_}: $($background[$_])" } }
if ($newWindowsNames.Count) { $lines += '', "Windows names first seen after the baseline: $((@($newWindowsNames.Keys | Sort-Object)) -join ', ')" }
$lines += '', '## Limits', ''
$lines += $limits | ForEach-Object { "- $_" }
$lines += '', '## Evidence files', ''
$lines += $evidenceFiles | ForEach-Object { "- $($_.name): $($_.sha256)" }
$lines | Set-Content -LiteralPath $reportMarkdown -Encoding UTF8

Write-Host "$verdict (network: $network)"
$found | ForEach-Object { Write-Host "  attempt: [$($_.phase)] $($_.process) -> $($_.target), $($_.outcome), $($_.count)x" }
$workflowFailures | ForEach-Object { Write-Host "  failed: $_" }
$gaps | ForEach-Object { Write-Host "  gap: $_" }
$notCovered | ForEach-Object { Write-Host "  not covered: $_" }
Write-Host "Report: $reportMarkdown"
exit $exitCodes[$verdict]
