# Windows PowerShell helpers for the canary (UIAutomationClient needs Windows PowerShell 5.1).
param([Parameter(Mandatory = $true)][string]$Mode, [string]$First, [string]$Second)
$ErrorActionPreference = 'Continue'

function Show-Audio([string]$Label, [string]$Python, [string]$Script) {
  Get-Service Audiosrv, AudioEndpointBuilder | ForEach-Object {
    Write-Output "$Label service $($_.Name)=$($_.Status) start=$($_.StartType)"
  }
  $endpoints = @(Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue)
  Write-Output "$Label-pnp-endpoints=$($endpoints.Count)"
  $endpoints | ForEach-Object { Write-Output "  endpoint $($_.Status) $($_.FriendlyName)" }
  $media = @(Get-PnpDevice -Class MEDIA -ErrorAction SilentlyContinue)
  Write-Output "$Label-pnp-media=$($media.Count)"
  $media | ForEach-Object { Write-Output "  media $($_.Status) $($_.FriendlyName)" }
  & $Python -I $Script $Label 2>&1 | ForEach-Object { Write-Output "$_" }
}

switch ($Mode) {
  'session' {
    Write-Output "session-id=$((Get-Process -Id $PID).SessionId)"
    Write-Output "user-interactive=$([Environment]::UserInteractive)"
    Write-Output "user=$env:USERNAME"
    query session 2>&1 | ForEach-Object { Write-Output "  $_" }
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $root = [System.Windows.Automation.AutomationElement]::RootElement
    $children = $root.FindAll([System.Windows.Automation.TreeScope]::Children, [System.Windows.Automation.Condition]::TrueCondition)
    Write-Output "uia-root-children=$($children.Count)"
    foreach ($child in $children) {
      Write-Output "  $($child.Current.ControlType.ProgrammaticName) '$($child.Current.Name)' class=$($child.Current.ClassName)"
    }
  }
  'audio' {
    Show-Audio 'before' $First $Second
    Set-Service -Name AudioEndpointBuilder -StartupType Automatic
    Set-Service -Name Audiosrv -StartupType Automatic
    Start-Service AudioEndpointBuilder
    Start-Service Audiosrv
    Start-Sleep -Seconds 5
    Show-Audio 'after' $First $Second
  }
  'launch' {
    $process = Start-Process -FilePath $First -PassThru -RedirectStandardOutput "$Second\app.out.log" -RedirectStandardError "$Second\app.err.log"
    Write-Output $process.Id
  }
  'screenshot' {
    Add-Type -AssemblyName System.Windows.Forms, System.Drawing
    $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $bitmap = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
    $bitmap.Save($First, [System.Drawing.Imaging.ImageFormat]::Png)
    Write-Output "screenshot $($bounds.Width)x$($bounds.Height) -> $First"
  }
  default { throw "unknown mode $Mode" }
}
