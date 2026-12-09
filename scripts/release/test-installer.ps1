# Smoke-tests the setup wizard (clipuh-setup.exe) without a UI:
#
#   pwsh scripts/release/test-installer.ps1 -Setup dist/velopack/clipuh-setup.exe -Version 0.2.0
#
# Installs into a temporary folder with /VERYSILENT /DIR=, then checks
#   - <parent>\ClipuhApp holds Update.exe and current\clipuh.exe,
#   - Velopack's "Apps & features" entry (HKCU ...\Uninstall\ClipuhApp) points there
#     and the wizard added no uninstall entry of its own,
#   - the optional desktop shortcut is created (task "desktopicon") and points at
#     current\clipuh.exe,
#   - a reinstall over the existing install works,
#   - Velopack's uninstaller (Update.exe --uninstall --silent) removes the folder,
#     the entry and the shortcuts,
# and that a /DIR that is under Program Files, or whose ClipuhApp folder holds
# other files, is refused without touching anything.
#
# Everything lives under a temporary folder, but the Velopack entry, the Start menu
# shortcut and the desktop shortcut are per user and shared with a real clipuh
# installation. The script refuses to run when one exists, unless
# -RestoreExistingInstall is given: it then saves those and puts them back.
param(
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Version,
    [switch]$RestoreExistingInstall
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if (-not (Test-Path -LiteralPath $Setup -PathType Leaf)) { throw "Setup not found: $Setup" }
$Setup = (Resolve-Path -LiteralPath $Setup).Path

$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipuhApp'
$uninstallKeyReg = 'HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipuhApp'
$innoKeys = '{3F6B2D0E-7A41-4C5B-9E1D-5C8A2B7D4F10}_is1'
$startMenu = Join-Path ([Environment]::GetFolderPath('Programs')) 'clipuh.lnk'
$desktopLink = Join-Path ([Environment]::GetFolderPath('Desktop')) 'clipuh.lnk'

$work = [System.IO.Path]::GetFullPath((Join-Path ([System.IO.Path]::GetTempPath()) "clipuh-installer-test-$([guid]::NewGuid().ToString('N'))"))
New-Item -ItemType Directory -Path $work | Out-Null

# ---- protect an existing installation ----------------------------------------
$existing = (Test-Path -LiteralPath $uninstallKey) -or (Test-Path -LiteralPath $startMenu) -or (Test-Path -LiteralPath $desktopLink)
if ($existing -and -not $RestoreExistingInstall) {
    Remove-Item -LiteralPath $work -Recurse -Force
    throw 'clipuh seems to be installed for this user (Velopack entry or shortcut found). Pass -RestoreExistingInstall to save and restore them.'
}
$backup = Join-Path $work 'backup'
$hadKey = Test-Path -LiteralPath $uninstallKey
$hadStart = Test-Path -LiteralPath $startMenu
$hadDesktop = Test-Path -LiteralPath $desktopLink
if ($existing) {
    New-Item -ItemType Directory -Path $backup | Out-Null
    if ($hadKey) {
        reg.exe export $uninstallKeyReg (Join-Path $backup 'uninstall.reg') /y | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'could not save the Velopack uninstall entry' }
    }
    if ($hadStart) { Copy-Item -LiteralPath $startMenu -Destination (Join-Path $backup 'start.lnk') }
    if ($hadDesktop) { Copy-Item -LiteralPath $desktopLink -Destination (Join-Path $backup 'desktop.lnk') }
}

function Restore-Existing {
    if (-not $existing) { return }
    if (Test-Path -LiteralPath $uninstallKey) { Remove-Item -LiteralPath $uninstallKey -Recurse -Force }
    if ($hadKey) { reg.exe import (Join-Path $backup 'uninstall.reg') | Out-Null }
    if (Test-Path -LiteralPath $startMenu) { Remove-Item -LiteralPath $startMenu -Force }
    if ($hadStart) { Copy-Item -LiteralPath (Join-Path $backup 'start.lnk') -Destination $startMenu -Force }
    if (Test-Path -LiteralPath $desktopLink) { Remove-Item -LiteralPath $desktopLink -Force }
    if ($hadDesktop) { Copy-Item -LiteralPath (Join-Path $backup 'desktop.lnk') -Destination $desktopLink -Force }
}

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw "FAILED: $Message" }
    Write-Host "ok: $Message"
}

function Invoke-Wizard([string]$Dir, [string]$Log, [string[]]$Extra = @()) {
    $arguments = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/DIR=`"$Dir`"", "/LOG=`"$Log`"") + $Extra
    $process = Start-Process -FilePath $Setup -ArgumentList $arguments -Wait -PassThru
    $process.ExitCode
}

function Get-LinkTarget([string]$Link) {
    $shell = New-Object -ComObject WScript.Shell
    $item = $shell.CreateShortcut($Link)
    [pscustomobject]@{ Target = $item.TargetPath; WorkingDirectory = $item.WorkingDirectory }
}

function Wait-Until([scriptblock]$Condition, [int]$Seconds = 60) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while (-not (& $Condition)) {
        if ((Get-Date) -gt $deadline) { return $false }
        Start-Sleep -Milliseconds 500
    }
    $true
}

try {
    $parent = Join-Path $work 'custom parent'   # a space on purpose
    $app = Join-Path $parent 'ClipuhApp'
    $log = Join-Path $work 'wizard.log'

    # ---- install ---------------------------------------------------------------
    $testDesktop = -not $hadDesktop
    if (-not $testDesktop) { Write-Host 'note: a desktop shortcut named clipuh exists; the shortcut task is not tested' }
    $extra = if ($testDesktop) { @('/TASKS="desktopicon"') } else { @() }
    $code = Invoke-Wizard -Dir $parent -Log $log -Extra $extra
    if ($code -ne 0) { Get-Content -LiteralPath $log -ErrorAction SilentlyContinue | Select-Object -Last 40 | Out-Host }
    Assert ($code -eq 0) "wizard installs silently into a custom folder (exit code $code)"
    Assert (Test-Path -LiteralPath (Join-Path $app 'Update.exe') -PathType Leaf) 'Update.exe exists'
    Assert (Test-Path -LiteralPath (Join-Path $app 'current\clipuh.exe') -PathType Leaf) 'current\clipuh.exe exists'
    Assert (Test-Path -LiteralPath $uninstallKey) 'Velopack "Apps & features" entry exists'
    $location = (Get-ItemProperty -LiteralPath $uninstallKey).InstallLocation
    Assert ($location -and ($location.TrimEnd('\') -ieq $app)) "entry's InstallLocation is $app (was: $location)"
    Assert (-not (Test-Path -LiteralPath "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$innoKeys")) 'the wizard wrote no uninstall entry of its own'
    Assert (Test-Path -LiteralPath $startMenu) 'Start menu shortcut exists'
    $start = Get-LinkTarget $startMenu
    Assert ($start.Target -ieq (Join-Path $app 'current\clipuh.exe')) "Start menu shortcut targets the installed exe (was: $($start.Target))"
    if ($testDesktop) {
        Assert (Test-Path -LiteralPath $desktopLink) 'desktop shortcut exists'
        $desktop = Get-LinkTarget $desktopLink
        Assert ($desktop.Target -ieq $start.Target -and $desktop.WorkingDirectory -ieq $start.WorkingDirectory) 'desktop shortcut matches the Start menu shortcut'
    }

    # ---- reinstall over the existing install -------------------------------------
    $code = Invoke-Wizard -Dir $parent -Log (Join-Path $work 'wizard-again.log') -Extra $extra
    Assert ($code -eq 0) "reinstall over an existing clipuh install works (exit code $code)"
    Assert (Test-Path -LiteralPath (Join-Path $app 'current\clipuh.exe') -PathType Leaf) 'current\clipuh.exe exists after the reinstall'

    # ---- uninstall ---------------------------------------------------------------
    $update = Join-Path $app 'Update.exe'
    Start-Process -FilePath $update -ArgumentList '--uninstall', '--silent' -Wait
    $gone = Wait-Until { -not (Test-Path -LiteralPath $app) }
    Assert $gone 'uninstall removes the ClipuhApp folder'
    Assert (Wait-Until { -not (Test-Path -LiteralPath $uninstallKey) } 10) 'uninstall removes the "Apps & features" entry'
    Assert (-not (Test-Path -LiteralPath $startMenu)) 'uninstall removes the Start menu shortcut'
    if ($testDesktop) { Assert (-not (Test-Path -LiteralPath $desktopLink)) 'uninstall removes the desktop shortcut' }
    Assert (Test-Path -LiteralPath $parent) 'the chosen parent folder is left alone'

    # ---- refusals ----------------------------------------------------------------
    $foreign = Join-Path $work 'foreign'
    New-Item -ItemType Directory -Path (Join-Path $foreign 'ClipuhApp') -Force | Out-Null
    $keep = Join-Path $foreign 'ClipuhApp\keep.txt'
    Set-Content -LiteralPath $keep -Value 'mine'
    $code = Invoke-Wizard -Dir $foreign -Log (Join-Path $work 'wizard-foreign.log')
    Assert ($code -ne 0) "a ClipuhApp folder with foreign files is refused (exit code $code)"
    Assert ((Get-Content -LiteralPath $keep) -eq 'mine') 'the foreign file is untouched'
    Assert (@(Get-ChildItem -LiteralPath (Join-Path $foreign 'ClipuhApp') -Force).Count -eq 1) 'nothing else was written into the foreign folder'
    Assert (-not (Test-Path -LiteralPath $uninstallKey)) 'the refused install registered nothing'

    $protected = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) "clipuh-installer-test-$([guid]::NewGuid().ToString('N'))"
    $code = Invoke-Wizard -Dir $protected -Log (Join-Path $work 'wizard-protected.log')
    Assert ($code -ne 0) "a folder under Program Files is refused (exit code $code)"
    Assert (-not (Test-Path -LiteralPath $protected)) 'nothing was created under Program Files'

    Write-Host "All installer checks passed for $Version."
} finally {
    # Do not leave an installation behind if a check failed half way.
    $leftover = Join-Path $work 'custom parent\ClipuhApp\Update.exe'
    if (Test-Path -LiteralPath $leftover) {
        Start-Process -FilePath $leftover -ArgumentList '--uninstall', '--silent' -Wait
        $null = Wait-Until { -not (Test-Path -LiteralPath (Split-Path -Parent $leftover)) } 30
    }
    Restore-Existing
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
