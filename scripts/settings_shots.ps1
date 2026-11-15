# Screenshots of the UI in different themes/fonts/sizes, taken with a window-capture tool ($env:GRABBY_EXE).
# Uses the unelevated dev build (cargo build --release --features dev-unelevated --target-dir target\dev-ui).
# Each run: name|theme|fontkind|fontvalue|size|tab
param([string[]]$Runs, [string]$OutDir)
$root = Split-Path $PSScriptRoot -Parent
$exe = Join-Path $root "target\dev-ui\release\SDCardUtility.exe"
$grabby = $env:GRABBY_EXE   # a window-capture tool with a capture-title command
if (-not $OutDir) { $OutDir = Join-Path $root "screenshots\settings" }
New-Item -ItemType Directory -Force $OutDir | Out-Null
$cfg = Join-Path (Split-Path $exe -Parent) "SDCardUtility.settings.json"
foreach ($run in $Runs) {
  $n, $theme, $fk, $fv, $size, $tab = $run.Split('|')
  $font = if ($fv) { @{ kind = $fk; value = $fv } } else { @{ kind = $fk } }
  @{ theme = $theme; font = $font; size = [double]$size } | ConvertTo-Json | Set-Content $cfg -Encoding utf8
  $p = Start-Process -FilePath $exe -ArgumentList @("--tab", $tab) -PassThru
  Start-Sleep 4
  & $grabby capture-title --title "SD Card Utility" --match exact --pid $p.Id --output (Join-Path $OutDir "$n.png") --overwrite
  Stop-Process -Id $p.Id
  Start-Sleep 1
}
Remove-Item $cfg -ErrorAction SilentlyContinue
