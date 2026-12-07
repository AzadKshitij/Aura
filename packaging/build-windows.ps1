# Build the Windows release and compile the NSIS installer in one step.
#
#   pwsh -File packaging\build-windows.ps1
#
# Requires: cargo on PATH, and makensis (scoop install nsis).
# Output:   packaging\dist\Aura-<version>-setup.exe
$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent (Split-Path -Parent $PSCommandPath)
Set-Location $root

# Version comes from the workspace manifest so one file stays authoritative.
$version = (Select-String -Path 'Cargo.toml' -Pattern '^version = "(.*)"' |
    Select-Object -First 1).Matches[0].Groups[1].Value
if (-not $version) { throw 'could not read the workspace version' }

Write-Host "Building Aura $version (release)..." -ForegroundColor Cyan
cargo build --release -p aura-app
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

$exe = Join-Path $root 'target\release\aura-app.exe'
if (-not (Test-Path $exe)) { throw "missing $exe" }

New-Item -ItemType Directory -Force -Path (Join-Path $root 'packaging\dist') | Out-Null

Write-Host 'Compiling NSIS installer...' -ForegroundColor Cyan
makensis "/DVERSION=$version" (Join-Path $root 'packaging\windows\aura.nsi')
if ($LASTEXITCODE -ne 0) { throw 'makensis failed' }

$setup = Join-Path $root "packaging\dist\Aura-$version-setup.exe"
if (-not (Test-Path $setup)) { throw "missing $setup" }
$sizeMb = [math]::Round((Get-Item $setup).Length / 1MB, 1)
Write-Host "Installer ready: $setup ($sizeMb MB)" -ForegroundColor Green
