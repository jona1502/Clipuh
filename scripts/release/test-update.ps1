# Tests the real update path: packages a test app (the `update_probe` example)
# as 0.0.1 and 0.0.2 with vpk and lets 0.0.1 update itself to 0.0.2.
#
#   pwsh scripts/release/test-update.ps1
#
# Uses Velopack's portable layout in a temporary folder and a local release
# folder: nothing is installed, and clipuh, its settings, the registry and the
# network are not touched. Checks that
#   - a downloaded update is not installed by just starting the app again,
#   - once requested, it is installed after the app exits, which then restarts,
#   - once requested without a restart, it is installed after the app exits and
#     the app is not started again,
#   - a package that does not match the feed's checksum is refused.
param([string]$Vpk = 'vpk')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$root = Resolve-Path (Join-Path $PSScriptRoot '../..')
Push-Location $root
try {
    cargo build --locked -p clipper-update --example update_probe
    if ($LASTEXITCODE -ne 0) { throw 'building the probe failed' }
    $metadata = cargo metadata --format-version 1 --no-deps --locked | ConvertFrom-Json
} finally {
    Pop-Location
}
$probe = Join-Path $metadata.target_directory 'debug/examples/update_probe.exe'

$work = Join-Path ([System.IO.Path]::GetTempPath()) "clipuh-update-test-$([guid]::NewGuid().ToString('N'))"
$feed = Join-Path $work 'feed'
$log = Join-Path $work 'probe.log'
New-Item -ItemType Directory -Path $feed -Force | Out-Null
# Process.Path is long form; expand any 8.3 short segments so prefix checks match.
$work = [System.IO.Path]::GetFullPath($work)
$feed = Join-Path $work 'feed'
$log = Join-Path $work 'probe.log'

function New-ProbePackage([string]$Version) {
    $stage = Join-Path $work "stage-$Version"
    $out = Join-Path $work "out-$Version"
    New-Item -ItemType Directory -Path $stage | Out-Null
    Copy-Item -LiteralPath $probe -Destination $stage
    Set-Content -LiteralPath (Join-Path $stage 'probe-version.txt') -Value $Version
    & $Vpk pack --packId ClipuhUpdateProbe --packVersion $Version --packDir $stage `
        --mainExe update_probe.exe --shortcuts None --runtime win-x64 --channel win `
        --delta None --outputDir $out | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "vpk pack $Version failed with exit code $LASTEXITCODE" }
    $out
}

function Read-ProbeLog { if (Test-Path -LiteralPath $log) { @(Get-Content -LiteralPath $log) } else { @() } }

function Invoke-Probe([string]$App, [string[]]$ProbeArguments = @()) {
    $start = @{ FilePath = (Join-Path $App 'current/update_probe.exe'); Wait = $true; WindowStyle = 'Hidden' }
    if ($ProbeArguments.Count -gt 0) { $start.ArgumentList = $ProbeArguments }
    Start-Process @start
}

# The version of the files in the app's current folder, or '' while the updater swaps them.
function Get-InstalledVersion([string]$App) {
    try { (Get-Content -LiteralPath (Join-Path $App 'current/probe-version.txt') -ErrorAction Stop).Trim() } catch { '' }
}

function Get-RunningProbes([string]$App) {
    @(Get-Process -Name update_probe -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and $_.Path.StartsWith($App, [System.StringComparison]::OrdinalIgnoreCase) })
}

function Assert-Log([string[]]$Expected) {
    $actual = Read-ProbeLog
    if (($actual -join '|') -ne ($Expected -join '|')) {
        throw "unexpected probe log:`n$($actual -join "`n")`nexpected:`n$($Expected -join "`n")"
    }
}

$passed = $false
try {
    $old = New-ProbePackage '0.0.1'
    $new = New-ProbePackage '0.0.2'
    Copy-Item -Path (Join-Path $new '*.nupkg'), (Join-Path $new 'releases.win.json') -Destination $feed
    $app = Join-Path $work 'app'
    $quiet = Join-Path $work 'app-no-restart'
    $tampered = Join-Path $work 'app-tampered'
    foreach ($dir in $app, $quiet, $tampered) {
        Expand-Archive -LiteralPath (Join-Path $old 'ClipuhUpdateProbe-win-Portable.zip') -DestinationPath $dir
    }
    $env:CLIPUH_PROBE_FEED = $feed
    $env:CLIPUH_PROBE_LOG = $log

    Invoke-Probe $app
    $expected = @('started 0.0.1', 'downloaded 0.0.2')
    Assert-Log $expected

    # The second start still runs 0.0.1; it then asks for the installation.
    Invoke-Probe $app
    $expected += 'started 0.0.1', 'pending 0.0.2', 'installing 0.0.2', 'started 0.0.2', 'up to date'
    $deadline = (Get-Date).AddSeconds(60)
    while ((Read-ProbeLog).Count -lt $expected.Count -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
    }
    Assert-Log $expected

    # Installing without a restart: the new version is in place, but nothing starts it.
    Remove-Item -LiteralPath $log
    Invoke-Probe $quiet
    $expectedQuiet = @('started 0.0.1', 'downloaded 0.0.2')
    Assert-Log $expectedQuiet
    Invoke-Probe $quiet '--no-restart'
    $expectedQuiet += 'started 0.0.1', 'pending 0.0.2', 'installing 0.0.2 without restart'
    Assert-Log $expectedQuiet
    $deadline = (Get-Date).AddSeconds(60)
    while ((Get-InstalledVersion $quiet) -ne '0.0.2' -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
    }
    if ((Get-InstalledVersion $quiet) -ne '0.0.2') { throw 'the update was not installed without a restart' }
    # A restart would follow right after the install; give it time to show up.
    Start-Sleep -Seconds 5
    Assert-Log $expectedQuiet
    if (@(Get-RunningProbes $quiet).Count -ne 0) { throw 'the app was started again after the update' }
    # The installed version starts normally and has nothing left to install.
    Invoke-Probe $quiet
    $expectedQuiet += 'started 0.0.2', 'up to date'
    Assert-Log $expectedQuiet

    # Same size, other content: only the checksum can tell.
    Remove-Item -LiteralPath $log
    $package = (Get-Item (Join-Path $feed '*-full.nupkg')).FullName
    $bytes = [System.IO.File]::ReadAllBytes($package)
    $middle = [int]($bytes.Length / 2)
    $bytes[$middle] = $bytes[$middle] -bxor 0xFF
    [System.IO.File]::WriteAllBytes($package, $bytes)
    Invoke-Probe $tampered
    $refused = Read-ProbeLog
    if ($refused.Count -ne 2 -or $refused[1] -notmatch '^download failed: .*checksum') {
        throw "the damaged package was not refused:`n$($refused -join "`n")"
    }
    $passed = $true
    Write-Host "Update test passed:`n$($expected -join "`n")`n$($expectedQuiet -join "`n")`n$($refused -join "`n")"
} finally {
    Remove-Item Env:CLIPUH_PROBE_FEED, Env:CLIPUH_PROBE_LOG -ErrorAction SilentlyContinue
    if ($passed) {
        # The updater may still be closing its files.
        Start-Sleep -Seconds 1
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    } else {
        Write-Host "Files kept for inspection: $work"
    }
}
