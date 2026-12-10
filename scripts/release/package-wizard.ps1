# Wraps Velopack's one-click setup in the Inno Setup wizard (clipuh-setup.iss).
#
#   pwsh scripts/release/package-wizard.ps1 -Version 0.2.0 `
#       -VelopackSetup dist/velopack-raw/ClipuhApp-win-Setup.exe -Output dist/velopack/clipuh-setup.exe
#
# Called by package-velopack.ps1 after `vpk pack`. Needs Inno Setup 6 (ISCC.exe):
# preinstalled on GitHub's windows-latest runners; locally
#   winget install JRSoftware.InnoSetup
# The Velopack setup is only embedded in the wizard, it is not shipped itself.
param(
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$VelopackSetup,
    [Parameter(Mandatory)][string]$Output,
    [string]$Iscc,
    # Only for tests: a different desktop shortcut name than "clipuh".
    [string]$DesktopLinkName
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if (-not (Test-Path -LiteralPath $VelopackSetup -PathType Leaf)) { throw "Velopack setup not found: $VelopackSetup" }
if ([IO.Path]::GetFileName($Output) -ne 'clipuh-setup.exe') {
    throw "$Output must be named clipuh-setup.exe (the wizard's OutputBaseFilename)"
}

if (-not $Iscc) {
    # Prefer a real Inno Setup folder: the ISCC.exe found on PATH can be a shim (Chocolatey
    # puts one in C:\ProgramData\Chocolatey\bin on GitHub runners) without the Languages
    # folder next to it.
    $candidates = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe')
    )
    $command = Get-Command iscc -ErrorAction SilentlyContinue
    if ($command) { $candidates += $command.Source }
    $Iscc = $candidates |
        Where-Object {
            $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path (Split-Path -Parent $_) 'Languages\German.isl') -PathType Leaf)
        } |
        Select-Object -First 1
}
if (-not $Iscc -or -not (Test-Path -LiteralPath $Iscc -PathType Leaf)) {
    throw 'Inno Setup 6 (ISCC.exe) not found. Install it (winget install JRSoftware.InnoSetup), put ISCC.exe on PATH or pass -Iscc.'
}

# The script itself refuses Inno Setup older than 6.3 (#if Ver, ArchitecturesAllowed=x64compatible).
$german = Join-Path (Split-Path -Parent $Iscc) 'Languages\German.isl'
if (-not (Test-Path -LiteralPath $german -PathType Leaf)) { throw "Inno Setup German language file not found: $german" }

$script = Join-Path $PSScriptRoot 'clipuh-setup.iss'
$outDir = Split-Path -Parent ([IO.Path]::GetFullPath($Output))
New-Item -ItemType Directory -Path $outDir -Force | Out-Null

$arguments = @(
    '/Qp', "/O$outDir", "/DAppVersion=$Version",
    "/DVelopackSetup=$([IO.Path]::GetFullPath($VelopackSetup))"
)
if ($DesktopLinkName) { $arguments += "/DDesktopLinkName=$DesktopLinkName" }
$arguments += $script
& $Iscc @arguments
if ($LASTEXITCODE -ne 0) { throw "ISCC failed with exit code $LASTEXITCODE" }

$built = Join-Path $outDir 'clipuh-setup.exe'
if (-not (Test-Path -LiteralPath $built -PathType Leaf)) { throw "ISCC did not write $built" }
Write-Host "Built $Output ($((Get-Item -LiteralPath $Output).Length) bytes) with $Iscc"
