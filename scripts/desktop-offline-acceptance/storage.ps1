param([string]$StorageResult)

function Get-Prop($object, [string]$name) {
  if ($null -eq $object) { return $null }
  $property = $object.PSObject.Properties[$name]
  if ($property) { return $property.Value }
  return $null
}
function Test-LocalDisk([string]$device) { return $device -match '^\\Device\\(HarddiskVolume|CdRom|Floppy)\d+$' }
function Read-StorageSource([scriptblock]$body) {
  try { return [ordered]@{ error = $null; items = @(& $body) } } catch { return [ordered]@{ error = $_.Exception.Message; items = @() } }
}
function ConvertTo-PlainPath([string]$path) { return $path -replace '^\\\\\?\\UNC\\', '\\' -replace '^\\\\\?\\', '' }
function Find-Link([string]$path, [string[]]$localDrives) {
  $path = ConvertTo-PlainPath $path
  if ($path -notmatch '^[A-Za-z]:\\' -or $localDrives -notcontains $path.Substring(0, 2)) { return $null }
  $current = $path.Substring(0, 2)
  foreach ($part in $path.Substring(3).Split('\')) {
    if (-not $part) { continue }
    $current = "$current\$part"
    try { $attributes = [IO.File]::GetAttributes($current) } catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] { return $null }
    if ($attributes -band [IO.FileAttributes]::ReparsePoint) { return $current }
  }
  return $null
}
function Get-StorageFacts($paths) {
  $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
  $elevated = (New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
  $sid = $identity.User.Value
  $sources = [ordered]@{}
  $sources.remembered = Read-StorageSource {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Network')
    if ($key) { foreach ($name in $key.GetSubKeyNames()) { [ordered]@{ name = "$($name):"; value = "$($key.OpenSubKey($name).GetValue('RemotePath'))" } } }
  }
  $sources.connected = Read-StorageSource {
    $entries = @(foreach ($entry in (New-Object -ComObject WScript.Network).EnumNetworkDrives()) { "$entry" })
    for ($i = 0; $i + 1 -lt $entries.Count; $i += 2) { [ordered]@{ name = $entries[$i]; value = $entries[$i + 1] } }
  }
  $sources.drives = Read-StorageSource {
    $temp = "$env:TEMP"
    if ($temp -notmatch '^[A-Za-z]:\\') { throw 'the temporary folder is not on a drive letter' }
    $letter = $temp.Substring(0, 2)
    $mapped = @($sources.remembered.items + $sources.connected.items | ForEach-Object { $_.name })
    if ($sources.remembered.error -or $sources.connected.error -or $mapped -contains $letter -or (Find-Link $temp @($letter))) { throw 'the temporary folder is not confirmed to be on a local drive' }
    if (-not ('AnarlogTest.DosDevice' -as [type])) { Add-Type -Namespace AnarlogTest -Name DosDevice -MemberDefinition '[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] public static extern uint QueryDosDevice(string name, System.Text.StringBuilder target, int size);' }
    foreach ($drive in [Environment]::GetLogicalDrives()) {
      $name = $drive.TrimEnd('\')
      $target = New-Object Text.StringBuilder(4096)
      if ([AnarlogTest.DosDevice]::QueryDosDevice($name, $target, $target.Capacity) -eq 0) { throw "Windows did not say where $name leads" }
      [ordered]@{ name = $name; value = "$target" }
    }
  }
  $localDrives = @($sources.drives.items | Where-Object { Test-LocalDisk $_.value } | ForEach-Object { $_.name })
  $sources.oneDrive = Read-StorageSource {
    foreach ($name in 'OneDrive', 'OneDriveConsumer', 'OneDriveCommercial') {
      $value = [Environment]::GetEnvironmentVariable($name)
      if ($value) { [ordered]@{ name = $name; value = $value } }
    }
  }
  $sources.roaming = Read-StorageSource {
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey("SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\$sid")
    if (-not $key) { throw 'Windows lists no profile for this account' }
    $central = "$($key.GetValue('CentralProfile'))"
    if ($central) { [ordered]@{ name = 'profile'; value = $central } }
  }
  $sources.folders = Read-StorageSource {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders')
    if (-not $key) { throw 'the list of user folders is missing' }
    $folders = [ordered]@{
      'user profile' = $env:USERPROFILE
      'temporary files' = $env:TEMP
      'application data' = [Environment]::GetFolderPath('ApplicationData', 'DoNotVerify')
      'local application data' = [Environment]::GetFolderPath('LocalApplicationData', 'DoNotVerify')
    }
    foreach ($name in $key.GetValueNames()) { $folders["user folder $name"] = $key.GetValue($name) }
    foreach ($name in $folders.Keys) { [ordered]@{ name = $name; value = "$($folders[$name])"; link = Find-Link "$($folders[$name])" $localDrives } }
  }
  if ($paths) {
    $sources.paths = Read-StorageSource {
      foreach ($name in $paths.Keys) { [ordered]@{ name = $name; value = $paths[$name]; link = Find-Link $paths[$name] $localDrives } }
    }
  }
  if ($elevated) {
    $sources.shares = Read-StorageSource { Get-SmbConnection -ErrorAction Stop | ForEach-Object { [ordered]@{ name = "$($_.UserName)"; value = "\\$($_.ServerName)\$($_.ShareName)" } } }
  }
  $facts = [ordered]@{ account = $sid; session = [Diagnostics.Process]::GetCurrentProcess().SessionId; elevated = $elevated; sources = $sources }
  return $facts | ConvertTo-Json -Depth 6 | ConvertFrom-Json
}

$storageSources = [ordered]@{
  drives = 'drive letters'; remembered = 'mapped drives Windows reconnects at sign-in'; connected = 'connected network drives'
  oneDrive = 'OneDrive folders'; roaming = 'the profile type'; folders = 'user folders'
  paths = 'the deployment, output and install folders'; shares = 'open file share connections'
}
function Get-WindowFindings($facts, [bool]$elevated) {
  function New-Finding([string]$state, [string]$text) { [pscustomobject]@{ state = $state; text = "$text ($(if ($elevated) { 'administrator window' } else { 'ordinary window' }))" } }
  if ($null -eq $facts) { return New-Finding 'unknown' 'storage was not checked' }
  if ((Get-Prop $facts 'elevated') -ne $elevated) { return New-Finding 'unknown' 'the storage check ran with the wrong rights' }
  $sources = Get-Prop $facts 'sources'
  $items = @{}
  foreach ($name in $storageSources.Keys) {
    $items[$name] = @()
    if (-not $elevated -and $name -in 'paths', 'shares') { continue }
    $source = Get-Prop $sources $name
    if ($null -eq $source -or -not $source.PSObject.Properties['items']) { New-Finding 'unknown' "no record of $($storageSources[$name])"; continue }
    if ($null -ne $source.error) { New-Finding 'unknown' "$($storageSources[$name]) could not be read: $($source.error)"; continue }
    $items[$name] = @($source.items)
    if ($name -in 'drives', 'folders', 'paths' -and -not $source.items.Count) { New-Finding 'unknown' "$($storageSources[$name]) came back empty" }
  }
  foreach ($drive in $items.drives) {
    if (Test-LocalDisk $drive.value) { continue }
    if ($drive.value -match '^\\Device\\[^\\]+\\;|^\\Device\\(Mup|LanmanRedirector|WebDavRedirector|RdpDr)(\\|$)|^\\\?\?\\UNC\\') { New-Finding 'found' "$($drive.name) is a network drive ($($drive.value))" }
    else { New-Finding 'unknown' "$($drive.name) leads to $($drive.value), which is not a known local disk" }
  }
  foreach ($share in $items.remembered) { New-Finding 'found' "$($share.name) is mapped to $($share.value) at sign-in" }
  foreach ($share in $items.connected) { New-Finding 'found' "$(if ($share.name) { $share.name } else { 'a connection without a letter' }) is connected to $($share.value)" }
  foreach ($share in $items.shares) { New-Finding 'found' "Windows has $($share.value) open" }
  foreach ($central in $items.roaming) { New-Finding 'found' "the account has a roaming profile at $($central.value)" }
  $letters = @($items.drives | ForEach-Object { $_.name })
  foreach ($folder in $items.folders + $items.paths) {
    $path = ConvertTo-PlainPath $folder.value
    if ($path.StartsWith('\\')) { New-Finding 'found' "$($folder.name) is on a file share ($path)"; continue }
    if ($path -notmatch '^[A-Za-z]:(\\|$)' -or $letters -notcontains $path.Substring(0, 2)) { New-Finding 'unknown' "$($folder.name) is at '$path', which is not on a drive this window can see"; continue }
    $synced = $items.oneDrive | Where-Object { "$path\".StartsWith("$($_.value.TrimEnd('\'))\", [StringComparison]::OrdinalIgnoreCase) }
    if ($synced) { New-Finding 'found' "$($folder.name) is inside OneDrive ($path)"; continue }
    if ($folder.link) { New-Finding 'unknown' "$($folder.name) passes through a link at $($folder.link), which was not followed" }
  }
}
function Get-StorageFindings($check, [bool]$bothWindows) {
  $administrator = Get-Prop $check 'administrator'
  Get-WindowFindings $administrator $true
  if (-not $bothWindows) { return }
  $ordinary = Get-Prop $check 'ordinary'
  Get-WindowFindings $ordinary $false
  if ($administrator -and $ordinary -and ((Get-Prop $administrator 'account') -ne (Get-Prop $ordinary 'account') -or (Get-Prop $administrator 'session') -ne (Get-Prop $ordinary 'session'))) {
    [pscustomobject]@{ state = 'unknown'; text = 'the two windows belong to different accounts or sign-ins, so the storage Anarlog will use was not checked' }
  }
}

if ($StorageResult) {
  Set-StrictMode -Version 2
  $ErrorActionPreference = 'Stop'
  $env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
  Get-StorageFacts $null | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $StorageResult -Encoding UTF8
  Write-Host 'Storage recorded. Go back to the administrator window.'
}
