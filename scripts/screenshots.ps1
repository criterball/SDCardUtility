# Captures the README screenshots of all four tabs. Run elevated (the app needs admin
# rights to show card details):
#   Start-Process pwsh -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-File','scripts\screenshots.ps1'
# Optional: -RestoreImage <file.img.xz> -Disk 3 first writes that image to the card
# (ERASES it) so the Backup tab has something to show.
param([string]$RestoreImage, [string]$Disk, [string]$Folder = "D:\Backups", [string]$ShowImage = $RestoreImage)
$root = Split-Path $PSScriptRoot -Parent
$exe = Join-Path $root "dist\SDCardUtility.exe"
if ($RestoreImage -and $Disk) {
  Start-Process -FilePath $exe -ArgumentList "--cli", "restore", $RestoreImage, $Disk, "--yes-erase", "--log", (Join-Path $root "target\screenshots-restore.log") -Wait -WindowStyle Hidden
  Start-Sleep 3
}
# Show the image under a short neutral path (S:\file) instead of its real folder.
$subst = $null
if ($ShowImage -and (Test-Path $ShowImage) -and -not (Test-Path "S:\")) {
  subst S: (Split-Path $ShowImage -Parent)
  $subst = "S:"
  $ShowImage = "S:\" + (Split-Path $ShowImage -Leaf)
}
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System; using System.Runtime.InteropServices;
public class Shot {
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint f);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int n);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; } }
"@
$shots = @(
  @{ name = "backup";      args = @("--tab", "backup", "--folder", $Folder) },
  @{ name = "restore";     args = @("--tab", "restore") + $(if ($ShowImage) { @("--image", $ShowImage) } else { @() }) },
  @{ name = "diagnostics"; args = @("--tab", "diagnostics") },
  @{ name = "recovery";    args = @("--tab", "recovery") }
)
foreach ($s in $shots) {
  $p = Start-Process -FilePath $exe -ArgumentList $s.args -PassThru
  Start-Sleep 7   # window + card analysis
  $h = $p.MainWindowHandle
  # Topmost so nothing (e.g. an Explorer window Windows opens for a new card) covers it.
  [Shot]::SetWindowPos($h, [IntPtr](-1), 0, 0, 0, 0, 0x3) | Out-Null
  [Shot]::SetForegroundWindow($h) | Out-Null
  Start-Sleep 1
  $r = New-Object Shot+RECT
  # Visible frame only (GetWindowRect would include Windows 11's invisible resize border).
  [Shot]::DwmGetWindowAttribute($h, 9, [ref]$r, 16) | Out-Null
  $bmp = New-Object System.Drawing.Bitmap ($r.R - $r.L), ($r.B - $r.T)
  [System.Drawing.Graphics]::FromImage($bmp).CopyFromScreen($r.L, $r.T, 0, 0, $bmp.Size)
  $bmp.Save((Join-Path $root "docs\screenshot-$($s.name).png"))
  Stop-Process -Id $p.Id
  Start-Sleep 1
}
if ($subst) { subst $subst /d }
"done" | Out-File (Join-Path $root "target\screenshots.done")
