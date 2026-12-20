[CmdletBinding()]
param(
    [switch]$Yes,
    [string]$Port = "auto"
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$cli = Join-Path $root 'tools\luatos-cli.exe'
$soc = Join-Path $root 'firmware\Air8783H_Factory_001.000.002_LuatOS-SoC_V2056_Air780EH2_13.soc'
$scripts = Join-Path $root 'firmware\g1-v0.2.0'
foreach ($path in @($cli, $soc, (Join-Path $scripts 'main.lua'))) {
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing flasher component: $path" }
}
if (-not $Yes) {
    Write-Host 'This flashes the G1 v0.2.0 LuatOS scripts and replaces the modem application firmware.' -ForegroundColor Yellow
    Write-Host 'The PC send/receive database is not touched. Back up your original firmware before flashing.'
    $answer = Read-Host 'Type FLASH to continue'
    if ($answer -ne 'FLASH') { Write-Host 'Cancelled.'; exit 2 }
}
$busy = Get-Process -Name 'air8783h-sms','smsd','luatos-cli' -ErrorAction SilentlyContinue
if ($busy) {
    throw 'Close Air8783H SMS and any luatos-cli console, then run the flasher again. No process was terminated.'
}
Write-Host 'Flashing G1 v0.2.0 through the LuatOS bootloader. Keep USB connected...'
& $cli flash script --soc $soc --port $Port --script $scripts
if ($LASTEXITCODE -ne 0) { throw "luatos-cli failed with exit code $LASTEXITCODE" }
Write-Host 'Flash command completed. Open Air8783H SMS; a fresh PC/user will pair automatically.' -ForegroundColor Green
Write-Host 'Rollback requires restoring a separately backed-up original firmware; it is not included in this flasher.'
