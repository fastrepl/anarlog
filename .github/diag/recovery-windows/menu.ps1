param([string]$Exe, [string]$Out)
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
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindow(string cls, string title);
  [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int ht, bool r);
}
"@
[W]::SetProcessDPIAware() | Out-Null
$UIA = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]

function Launch($tag) {
  $env:ANARLOG_DISABLE_SENTRY = '1'
  $script:proc = Start-Process -FilePath $Exe -PassThru -RedirectStandardOutput (Join-Path $Out "app-$tag.out") -RedirectStandardError (Join-Path $Out "app-$tag.log")
  $script:hwnd = [IntPtr]::Zero
  for ($i = 0; $i -lt 60; $i++) {
    Start-Sleep -Seconds 1
    $script:proc.Refresh()
    if ($script:proc.HasExited) { Note "$tag exited with $($script:proc.ExitCode)"; return $false }
    if ($script:proc.MainWindowHandle -ne [IntPtr]::Zero) { $script:hwnd = $script:proc.MainWindowHandle; break }
  }
  Note "$tag pid=$($script:proc.Id) hwnd=$($script:hwnd)"
  if ($script:hwnd -ne [IntPtr]::Zero) { [W]::MoveWindow($script:hwnd, 20, 20, 1000, 700, $true) | Out-Null }
  return ($script:hwnd -ne [IntPtr]::Zero)
}
function StopApp() {
  if ($script:proc -and -not $script:proc.HasExited) { Stop-Process -Id $script:proc.Id -Force -ErrorAction SilentlyContinue }
  Start-Sleep -Seconds 3
}
function Shot($name) {
  $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
  $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
  $g = [System.Drawing.Graphics]::FromImage($bmp)
  $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
  $g.Dispose()
  $bmp.Save((Join-Path $Out "$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
  $bmp.Dispose()
  Note "shot $name"
}
function Send($keys) {
  [W]::SetForegroundWindow($script:hwnd) | Out-Null
  Start-Sleep -Milliseconds 500
  [System.Windows.Forms.SendKeys]::SendWait($keys)
  Start-Sleep -Seconds 2
}

if (Launch 'first') { Start-Sleep -Seconds 12 }
StopApp
$db = Get-Item -LiteralPath $env:DIAG_DB -ErrorAction SilentlyContinue
if (-not $db) { Check 'seed' 'FAIL' 'no app.db after the first launch'; exit 1 }
python -I (Join-Path $here 'seed.py') settings $db.FullName 18089 | Out-Host
if (-not (Launch 'menu')) { Check 'launch' 'FAIL' 'no main window'; exit 1 }
Start-Sleep -Seconds 8
Shot '00-home'
$root = $UIA::FromHandle($script:hwnd)
$help = [System.Windows.Automation.PropertyCondition]::new($UIA::NameProperty, 'Help')
$button = $null
for ($i = 0; $i -lt 10 -and -not $button; $i++) {
  $button = $root.FindFirst($Scope::Descendants, $help)
  Start-Sleep -Milliseconds 400
}
try { $button.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke() } catch { Send '%h' }
Start-Sleep -Seconds 2
Shot '01-help-menu'
Send '{UP}'
Shot '02-about-selected'
Send '{ENTER}'
Start-Sleep -Seconds 2
Shot '03-about-dialog'
$dialog = [W]::FindWindow('#32770', 'About Anarlog')
if ($dialog -ne [IntPtr]::Zero) {
  Set-Clipboard -Value 'waiting for About'
  [W]::SetForegroundWindow($dialog) | Out-Null
  Start-Sleep -Milliseconds 500
  [System.Windows.Forms.SendKeys]::SendWait('{ENTER}')
  $deadline = (Get-Date).AddSeconds(10)
  do {
    Start-Sleep -Milliseconds 500
    $text = Get-Clipboard -Raw
  } while ($text -eq 'waiting for About' -and (Get-Date) -lt $deadline)
  $short = $env:SOURCE_SHA.Substring(0, 7)
  if ($text -match 'App Name: Anarlog' -and $text -match 'App Version: \S+' -and $text -match "SHA:\s+$short") {
    Set-Content (Join-Path $Out 'about.txt') $text
    Check 'about' 'PASS' 'Help > About Anarlog copied the version and expected build SHA'
  } else {
    Check 'about' 'FAIL' 'Copy did not report a version and the expected build SHA'
  }
} else {
  Check 'about' 'FAIL' 'no About Anarlog window after Help > About Anarlog'
}
StopApp
Get-Content $checks
exit 0
