# Builds the installer and the update package of clipuh for Windows x64.
#
#   dotnet tool install --global vpk --version 1.2.161
#   pwsh scripts/release/package-velopack.ps1 -Version 0.2.0
#
# Expects `cargo build --release --locked -p clipper-app --bin clipuh` to have
# run, and Inno Setup 6 (see package-wizard.ps1). Writes to -OutDir (default:
# dist/velopack), which must not exist yet:
#   clipuh-setup.exe                 setup wizard (Inno Setup) that embeds and
#                                    runs Velopack's own silent setup
#   clipuh-setup.exe.sha256          "<hash>  clipuh-setup.exe" (sha256sum -c)
#   ClipuhApp-<Version>-full.nupkg   package that installed copies download
#   releases.win.json                feed that installed copies read
#
# The pack id must never change (installed copies would stop finding updates)
# and must not be "clipuh": Velopack installs to %LOCALAPPDATA%\<pack id> and
# removes that folder on uninstall, and %LOCALAPPDATA%\clipuh holds the logs.
param(
    [Parameter(Mandatory)][string]$Version,
    [string]$Exe = 'target/release/clipuh.exe',
    [string]$OutDir = 'dist/velopack',
    [string]$Vpk = 'vpk'
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$packId = 'ClipuhApp'
# Keep in step with the velopack crate in crates/clipper-update/Cargo.toml.
$vpkVersion = '1.2.161'

if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { throw "Release executable not found: $Exe" }
if (Test-Path -LiteralPath $OutDir) { throw "$OutDir already exists; packages of another build must not mix" }
$manifest = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot '../../crates/clipper-update/Cargo.toml')
if (-not $manifest.Contains("velopack = `"=$vpkVersion`"")) {
    throw "crates/clipper-update does not use velopack $vpkVersion"
}

$root = Resolve-Path (Join-Path $PSScriptRoot '../..')
$stage = "$OutDir-stage"
$raw = "$OutDir-raw"
foreach ($dir in $stage, $raw) {
    if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force }
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
}
Copy-Item -LiteralPath $Exe -Destination (Join-Path $stage 'clipuh.exe')
Copy-Item -LiteralPath (Join-Path $root 'THIRD_PARTY_NOTICES.md') -Destination $stage

# Full packages only: they are small, and deltas would need the previous release.
& $Vpk pack `
    --packId $packId --packVersion $Version --packDir $stage --mainExe clipuh.exe `
    --packTitle clipuh --packAuthors 'JX Industries' `
    --icon (Join-Path $root 'assets/branding/clipuh-icon.ico') `
    --shortcuts StartMenuRoot --runtime win-x64 --channel win --delta None --outputDir $raw
if ($LASTEXITCODE -ne 0) { throw "vpk pack failed with exit code $LASTEXITCODE" }

$package = "$packId-$Version-full.nupkg"
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
& (Join-Path $PSScriptRoot 'package-wizard.ps1') -Version $Version `
    -VelopackSetup (Join-Path (Resolve-Path -LiteralPath $raw) "$packId-win-Setup.exe") `
    -Output (Join-Path (Resolve-Path -LiteralPath $OutDir) 'clipuh-setup.exe')
Copy-Item -LiteralPath (Join-Path $raw $package) -Destination $OutDir
Copy-Item -LiteralPath (Join-Path $raw 'releases.win.json') -Destination $OutDir

# The feed must offer exactly this package, or updates fail for every user.
$feed = Get-Content -Raw -LiteralPath (Join-Path $OutDir 'releases.win.json') | ConvertFrom-Json
$assets = @($feed.Assets)
$hash = (Get-FileHash -LiteralPath (Join-Path $OutDir $package) -Algorithm SHA256).Hash
if ($assets.Count -ne 1 -or $assets[0].PackageId -ne $packId -or $assets[0].Version -ne $Version -or
    $assets[0].Type -ne 'Full' -or $assets[0].FileName -ne $package -or $assets[0].SHA256 -ne $hash) {
    throw "releases.win.json does not describe ${package}: $($assets | ConvertTo-Json -Compress)"
}

$hash = (Get-FileHash -LiteralPath (Join-Path $OutDir 'clipuh-setup.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText(
    (Join-Path (Resolve-Path -LiteralPath $OutDir) 'clipuh-setup.exe.sha256'), "$hash  clipuh-setup.exe`n")

Remove-Item -LiteralPath $stage, $raw -Recurse -Force
Get-ChildItem -LiteralPath $OutDir | ForEach-Object { Write-Host "$($_.Name) ($($_.Length) bytes)" }
