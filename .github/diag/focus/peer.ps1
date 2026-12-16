Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$form = [System.Windows.Forms.Form]::new()
$form.Text = 'Scratchpad'
$form.Width = 460
$form.Height = 260
$form.StartPosition = 'Manual'
$form.Location = [System.Drawing.Point]::new(35,100)
$text = [System.Windows.Forms.TextBox]::new()
$text.Multiline = $true
$text.Font = [System.Drawing.Font]::new('Segoe UI',15)
$text.Text = 'Meeting agenda'
$text.Dock = 'Fill'
$form.Controls.Add($text)
$form.Show()
$form.Handle.ToInt64().ToString() | Set-Content "$env:RUNNER_TEMP/peer.hwnd"
[System.Windows.Forms.Application]::Run($form)
