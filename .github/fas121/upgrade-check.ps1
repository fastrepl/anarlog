param([Parameter(Mandatory)] [string]$Installers)

$ErrorActionPreference = "Stop"
$legacy = Resolve-Path (Join-Path $Installers "anarlog-1.4.36-setup.exe")
$gpui207 = Resolve-Path (Join-Path $Installers "anarlog-2.0.7-setup.exe")
$fixed = Resolve-Path (Join-Path $Installers "anarlog-fixed-setup.exe")
$installDir = Join-Path $env:LOCALAPPDATA "Anarlog"
$uninstallRoot = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall"
$tauriKey = Join-Path $uninstallRoot "Anarlog"
$gpuiKey = Join-Path $uninstallRoot "com.hyprnote.stable"
$evidence = New-Item -ItemType Directory -Force (Join-Path $env:RUNNER_TEMP "fas121")

function Get-InstalledEntries {
  $roots = @(
    "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall",
    "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall",
    "HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall"
  )
  foreach ($root in $roots) {
    Get-ChildItem $root -ErrorAction SilentlyContinue | ForEach-Object {
      $entry = Get-ItemProperty $_.PSPath
      if ($entry.DisplayName -like "Anarlog*") {
        [pscustomobject]@{
          Hive = $root.Split(":")[0]
          Key = $_.PSChildName
          DisplayName = $entry.DisplayName
          DisplayVersion = $entry.DisplayVersion
          Publisher = $entry.Publisher
          InstallLocation = $entry.InstallLocation
          UninstallString = $entry.UninstallString
        }
      }
    }
  }
}

function Save-Screenshot([string]$Name) {
  try {
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $bitmap = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
    $bitmap.Save((Join-Path $evidence "$Name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    $graphics.Dispose()
    $bitmap.Dispose()
  } catch {
    Write-Host "Screenshot $Name failed: $_"
  }
}

function Show-State([string]$Label) {
  $entries = @(Get-InstalledEntries)
  Write-Host "--- $Label"
  Write-Host ($entries | Format-List | Out-String)
  Write-Host "Installed apps (Programs provider):"
  Write-Host (powershell -NoProfile -Command "Get-Package -ProviderName Programs -ErrorAction SilentlyContinue | Where-Object Name -like 'Anarlog*' | Format-Table Name, Version -AutoSize | Out-String -Width 200")
  ConvertTo-Json -InputObject $entries -Depth 3 | Set-Content (Join-Path $evidence "$Label.json")
  return $entries
}

function Show-InstalledApps([string]$Label) {
  try {
    Start-Process "ms-settings:appsfeatures"
    Start-Sleep -Seconds 12
    Save-Screenshot "$Label-settings"
    Get-Process -Name SystemSettings -ErrorAction SilentlyContinue | Stop-Process -Force
  } catch {
    Write-Host "Settings screenshot failed: $_"
  }
  try {
    Start-Process control.exe -ArgumentList "appwiz.cpl"
    Start-Sleep -Seconds 8
    Save-Screenshot "$Label-appwiz"
  } catch {
    Write-Host "Programs and Features screenshot failed: $_"
  }
}

function Assert-Entries($Entries, [string[]]$Expected) {
  $actual = @(@($Entries) | Where-Object { $_ } | ForEach-Object { "$($_.Hive)\$($_.Key)@$($_.DisplayVersion)" } | Sort-Object)
  $want = @($Expected | Sort-Object)
  if (($actual -join ",") -ne ($want -join ",")) {
    throw "Expected entries [$($want -join ', ')], got [$($actual -join ', ')]"
  }
  Write-Host "OK entries: [$($actual -join ', ')]"
}

function Invoke-Installer([string]$Path, [string[]]$Arguments) {
  Write-Host "> $(Split-Path $Path -Leaf) $($Arguments -join ' ')"
  $process = Start-Process -FilePath $Path -ArgumentList $Arguments -PassThru
  $null = $process.Handle
  if (-not $process.WaitForExit(300000)) {
    $process.Kill()
    throw "Timed out: $Path"
  }
  if ($process.ExitCode -ne 0) {
    throw "$Path exited with $($process.ExitCode)"
  }
}

function Wait-Uninstalled {
  $deadline = (Get-Date).AddMinutes(3)
  while ((Get-Date) -lt $deadline) {
    $busy = Get-Process -Name "Un_*", "Au_*" -ErrorAction SilentlyContinue
    if (-not $busy -and @(Get-InstalledEntries | Where-Object Key -eq "com.hyprnote.stable").Count -eq 0) {
      return
    }
    Start-Sleep -Seconds 2
  }
  throw "Uninstall did not finish"
}

function Uninstall-FromInstalledApps {
  $entry = Get-ItemProperty $gpuiKey
  Invoke-Installer $entry.UninstallString.Trim('"') @("/S")
  Wait-Uninstalled
}

function Reset-Machine {
  Get-Process -Name anarlog -ErrorAction SilentlyContinue | Stop-Process -Force
  Remove-Item $tauriKey, $gpuiKey, "HKCU:\Software\Fastrepl\Anarlog" -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item $installDir -Recurse -Force -ErrorAction SilentlyContinue
  Assert-Entries @(Get-InstalledEntries) @()
}

function Assert-Payload {
  foreach ($leftover in "CabinSketch-Regular.ttf", "CabinSketch-OFL.txt") {
    if (Test-Path (Join-Path $installDir $leftover)) { throw "1.4.36 leftover $leftover is still installed" }
  }
  foreach ($kept in "anarlog.exe", "anarlog-cli.exe", "uninstall.exe", "sqlite-sync-LICENSE.txt", "icons\stable.icns", "notification-icons\zoom.svg") {
    if (-not (Test-Path (Join-Path $installDir $kept))) { throw "$kept is missing after the upgrade" }
  }
  $entry = Get-ItemProperty $gpuiKey
  if ($entry.InstallLocation -ne $installDir) { throw "Unexpected InstallLocation $($entry.InstallLocation)" }
  $report = & (Join-Path $installDir "anarlog.exe") --print-package
  if ($LASTEXITCODE -ne 0) { throw "Installed app --print-package failed" }
  Write-Host "Installed app: $report"
}

Write-Host "=== Baseline: 1.4.36 -> 2.0.7 (in-app updater flags) -> uninstall"
Reset-Machine
Invoke-Installer $legacy @("/S")
Assert-Entries (Show-State "0-1.4.36") @("HKCU\Anarlog@1.4.36")
if (-not (Test-Path (Join-Path $installDir "CabinSketch-Regular.ttf"))) { throw "1.4.36 did not install its fonts" }
Invoke-Installer $gpui207 @("/P", "/UPDATE")
Assert-Entries (Show-State "0-1.4.36-then-2.0.7") @("HKCU\Anarlog@1.4.36", "HKCU\com.hyprnote.stable@2.0.7")
Show-InstalledApps "0-1.4.36-then-2.0.7"
Uninstall-FromInstalledApps
Assert-Entries (Show-State "0-after-uninstall") @("HKCU\Anarlog@1.4.36")

Write-Host "=== 1: 1.4.36 -> fixed (in-app updater flags) -> uninstall"
Reset-Machine
Invoke-Installer $legacy @("/S")
Assert-Entries (Show-State "1-1.4.36") @("HKCU\Anarlog@1.4.36")
Invoke-Installer $fixed @("/P", "/UPDATE")
Assert-Entries (Show-State "1-1.4.36-then-fixed") @("HKCU\com.hyprnote.stable@2.0.8")
Assert-Payload
Show-InstalledApps "1-1.4.36-then-fixed"
Uninstall-FromInstalledApps
Assert-Entries (Show-State "1-after-uninstall") @()
if (Test-Path $installDir) { throw "Install directory remains after uninstall" }

Write-Host "=== 2: 1.4.36 -> 2.0.7 -> fixed (already upgraded users) -> uninstall"
Reset-Machine
Invoke-Installer $legacy @("/S")
Invoke-Installer $gpui207 @("/P", "/UPDATE")
Assert-Entries (Show-State "2-1.4.36-then-2.0.7") @("HKCU\Anarlog@1.4.36", "HKCU\com.hyprnote.stable@2.0.7")
Invoke-Installer $fixed @("/P", "/UPDATE")
Assert-Entries (Show-State "2-then-fixed") @("HKCU\com.hyprnote.stable@2.0.8")
Assert-Payload
Uninstall-FromInstalledApps
Assert-Entries (Show-State "2-after-uninstall") @()

Write-Host "=== 3: 2.0.7 -> fixed (Microsoft Store /S) -> uninstall"
Reset-Machine
Invoke-Installer $gpui207 @("/S")
Assert-Entries (Show-State "3-2.0.7") @("HKCU\com.hyprnote.stable@2.0.7")
Invoke-Installer $fixed @("/S")
Assert-Entries (Show-State "3-2.0.7-then-fixed") @("HKCU\com.hyprnote.stable@2.0.8")
Show-InstalledApps "3-2.0.7-then-fixed"
Uninstall-FromInstalledApps
Assert-Entries (Show-State "3-after-uninstall") @()

Write-Host "=== 4: an Anarlog entry for another directory is left alone"
Reset-Machine
New-Item -Path $tauriKey -Force | Out-Null
Set-ItemProperty -Path $tauriKey -Name DisplayName -Value "Anarlog"
Set-ItemProperty -Path $tauriKey -Name DisplayVersion -Value "1.4.36"
Set-ItemProperty -Path $tauriKey -Name InstallLocation -Value '"C:\Other\Anarlog"'
Invoke-Installer $fixed @("/S")
Assert-Entries (Show-State "4-foreign-entry-then-fixed") @("HKCU\Anarlog@1.4.36", "HKCU\com.hyprnote.stable@2.0.8")
Uninstall-FromInstalledApps
Reset-Machine

Write-Host "All FAS-121 scenarios passed"
