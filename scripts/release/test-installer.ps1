# Smoke-tests the setup wizard (clipuh-setup.exe) without a UI:
#
#   pwsh scripts/release/test-installer.ps1 -Setup dist/velopack/clipuh-setup.exe -Version 0.2.0
#
# Always (they touch nothing outside a temporary folder):
#   - the process helper closes a running clipuh through its quit request or, for older
#     versions, WM_CLOSE, only uses the quit request when no other clipuh runs, and does
#     not kill one that refuses to close,
#   - a /DIR that is under Program Files, inside a clipuh installation, or whose
#     ClipuhApp folder holds other files is refused without touching anything.
#
# Only when no clipuh is installed for this user (a clean CI runner), because
# Velopack's "Apps & features" entry, the Start menu shortcut and the desktop
# shortcut are per user and shared with every installation:
#   - /VERYSILENT /DIR= installs into a temporary folder: Update.exe and
#     current\clipuh.exe exist, the entry points there, the wizard added no
#     uninstall entry, started no clipuh and wrote no autostart entry, and the
#     optional desktop shortcut (task "desktopicon") matches the Start menu one,
#   - a second install in another folder is refused,
#   - a running clipuh makes a silent install fail, unless /CLOSEAPPS closes it,
#   - a Velopack failure (locked file) makes the wizard fail,
#   - a reinstall over the existing install works,
#   - Update.exe --uninstall --silent removes the folder, the entry and the shortcuts.
#
# The script never restores anything: on a machine with a real installation it only
# runs the first group.
param(
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Version
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if (-not (Test-Path -LiteralPath $Setup -PathType Leaf)) { throw "Setup not found: $Setup" }
$Setup = (Resolve-Path -LiteralPath $Setup).Path
$helper = Join-Path $PSScriptRoot 'clipuh-processes.ps1'
$windowsPowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'

$uninstallKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipuhApp'
$innoKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\{3F6B2D0E-7A41-4C5B-9E1D-5C8A2B7D4F10}_is1'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$startMenu = Join-Path ([Environment]::GetFolderPath('Programs')) 'clipuh.lnk'
$desktopLink = Join-Path ([Environment]::GetFolderPath('Desktop')) 'clipuh.lnk'
$defaultInstall = Join-Path $env:LOCALAPPDATA 'ClipuhApp'

function Get-RunValue {
    $item = Get-ItemProperty -LiteralPath $runKey -ErrorAction SilentlyContinue
    if ($item -and ($item.PSObject.Properties.Name -contains 'clipuh')) { $item.clipuh } else { $null }
}

# Anything that a test install would overwrite or remove.
$existing = (Test-Path -LiteralPath $uninstallKey) -or (Test-Path -LiteralPath $startMenu) -or
    (Test-Path -LiteralPath $desktopLink) -or
    (Test-Path -LiteralPath (Join-Path $defaultInstall 'Update.exe')) -or
    (Test-Path -LiteralPath (Join-Path $defaultInstall 'current\clipuh.exe')) -or
    ($null -ne (Get-RunValue))
if ($existing) {
    Write-Host 'note: clipuh is installed for this user; the cases that install are skipped (nothing is changed).'
}

# GetFullPath expands 8.3 segments (the runner's TEMP is C:\Users\RUNNER~1\...).
$work = [System.IO.Path]::GetFullPath((Join-Path ([System.IO.Path]::GetFullPath($env:TEMP)) "clipuh-installer-test-$([guid]::NewGuid().ToString('N'))"))
New-Item -ItemType Directory -Path $work | Out-Null
$fakes = [System.Collections.Generic.List[System.Diagnostics.Process]]::new()

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw "FAILED: $Message" }
    Write-Host "ok: $Message"
}

function Same-Path([string]$A, [string]$B) {
    [IO.Path]::GetFullPath($A).TrimEnd('\') -ieq [IO.Path]::GetFullPath($B).TrimEnd('\')
}

# Runs a program, kills it when it takes longer than $Seconds (a test failure) and
# returns its exit code.
function Invoke-Tool([string]$File, [string[]]$Arguments, [int]$Seconds = 300) {
    $process = Start-Process -FilePath $File -ArgumentList $Arguments -PassThru
    $null = $process.Handle   # keeps the exit code readable after the process ends
    if (-not $process.WaitForExit($Seconds * 1000)) {
        $process.Kill($true)
        throw "FAILED: $File did not finish within $Seconds seconds"
    }
    $process.ExitCode
}

function Invoke-Wizard([string]$Dir, [string]$Log, [string[]]$Extra = @()) {
    $arguments = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/DIR=`"$Dir`"", "/LOG=`"$Log`"") + $Extra
    Invoke-Tool $Setup $arguments
}

# The helper tests use their own event name: they must never reach a real clipuh's
# Local\clipuh-quit, whoever runs them.
$testQuitEvent = "Local\clipuh-test-quit-$([guid]::NewGuid().ToString('N'))"
function Invoke-Helper([string]$Action, [string]$Target, [int]$Timeout = 5, [int]$QuitTimeout = 3) {
    Invoke-Tool $windowsPowerShell @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$helper`"",
        '-Action', $Action, '-Target', "`"$Target`"", '-TimeoutSeconds', $Timeout,
        '-QuitTimeoutSeconds', $QuitTimeout, '-QuitEventName', $testQuitEvent) 120
}

function Wait-Until([scriptblock]$Condition, [int]$Seconds = 60) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while (-not (& $Condition)) {
        if ((Get-Date) -gt $deadline) { return $false }
        Start-Sleep -Milliseconds 500
    }
    $true
}

# A stand-in for a running clipuh: a small GUI program (no console window, like
# clipuh) that shows a form, hides it again (like clipuh in the tray) and closes on
# WM_CLOSE, unless it is started "stubborn" (then it has no window at all), or with a quit
# event: then it has no window either and exits when that named event is set, like a
# clipuh that handles the quit request. Compiled once with Windows PowerShell.
$fakeProgram = Join-Path $work 'fake-clipuh.exe'
function New-FakeProgram {
    $source = Join-Path $work 'fake-clipuh.cs'
    Set-Content -LiteralPath $source -Value @'
using System;
using System.IO;
using System.Windows.Forms;
static class FakeClipuh {
    [STAThread] static void Main(string[] args) {
        if (args.Length > 2 && args[1] == "event") {
            System.Threading.EventWaitHandle quit = new System.Threading.EventWaitHandle(
                false, System.Threading.EventResetMode.AutoReset, args[2]);
            File.WriteAllText(args[0], "1");
            quit.WaitOne();
            return;
        }
        if (args.Length > 1 && args[1] == "stubborn") {
            // No window that could be closed, like clipuh busy or ignoring the request.
            File.WriteAllText(args[0], "1");
            System.Threading.Thread.Sleep(System.Threading.Timeout.Infinite);
        }
        Form form = new Form();
        form.ShowInTaskbar = false;
        form.Shown += delegate (object sender, EventArgs e) { form.Hide(); File.WriteAllText(args[0], "1"); };
        Application.Run(form);
    }
}
'@
    $build = Join-Path $work 'build-fake.ps1'
    Set-Content -LiteralPath $build -Value "Add-Type -TypeDefinition (Get-Content -Raw -LiteralPath '$source') -ReferencedAssemblies System.Windows.Forms -OutputAssembly '$fakeProgram' -OutputType WindowsApplication"
    $code = Invoke-Tool $windowsPowerShell @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$build`"") 120
    if ($code -ne 0 -or -not (Test-Path -LiteralPath $fakeProgram)) { throw 'could not compile the stand-in for clipuh' }
}

# Starts a copy of the stand-in as $Exe and waits until its window is hidden.
function Start-FakeClipuh([string]$Exe, [switch]$Stubborn, [string]$QuitEvent) {
    $marker = "$Exe.ready"
    Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue
    Copy-Item -LiteralPath $fakeProgram -Destination $Exe -Force
    $arguments = @("`"$marker`"")
    if ($Stubborn) { $arguments += 'stubborn' }
    if ($QuitEvent) { $arguments += 'event', $QuitEvent }
    $process = Start-Process -FilePath $Exe -ArgumentList $arguments -PassThru
    $fakes.Add($process)
    Assert (Wait-Until { Test-Path -LiteralPath $marker } 60) 'the stand-in for clipuh is up'
    $process
}

# A folder that looks like a Velopack installation of clipuh.
function New-FakeInstall([string]$Parent) {
    $app = Join-Path $Parent 'ClipuhApp'
    New-Item -ItemType Directory -Path (Join-Path $app 'current'), (Join-Path $app 'packages') -Force | Out-Null
    Set-Content -LiteralPath (Join-Path $app 'Update.exe') -Value 'fake'
    Copy-Item -LiteralPath $fakeProgram -Destination (Join-Path $app 'current\clipuh.exe')
    $app
}

try {
    New-FakeProgram

    # ---- the process helper (touches only the stand-ins) -----------------------------
    $fake = New-FakeInstall (Join-Path $work 'helper')
    $fakeExe = Join-Path $fake 'current\clipuh.exe'
    Assert ((Invoke-Helper List $fake) -eq 0) 'nothing runs: List says so'
    $graceful = Start-FakeClipuh $fakeExe
    Assert ((Invoke-Helper List $fake) -eq 10) 'a running clipuh is found'
    Assert ((Invoke-Helper List (Join-Path $work 'other\ClipuhApp')) -eq 0) 'a clipuh in another folder is not found'
    Assert ((Invoke-Helper Close $fake 20) -eq 0) 'a clipuh with a hidden window closes on request'
    Assert ($graceful.WaitForExit(10000)) 'and its process is gone'
    $stubborn = Start-FakeClipuh $fakeExe -Stubborn
    $code = Invoke-Helper Close $fake 3
    Assert ($code -eq 11) "a clipuh that refuses to close is reported (exit code $code)"
    Assert (-not $stubborn.HasExited) 'and is not killed'
    $stubborn.Kill()
    $null = $stubborn.WaitForExit(10000)

    # The quit request: a stand-in without windows exits only when the event is set. The
    # helper uses the event only when no other clipuh runs, so a machine that runs one
    # (a real clipuh, say) cannot show this.
    $realClipuhRuns = @(Get-Process clipuh -ErrorAction SilentlyContinue |
        Where-Object { -not $_.Path -or -not $_.Path.StartsWith($work, [StringComparison]::OrdinalIgnoreCase) }).Count -gt 0
    if ($realClipuhRuns) {
        Write-Host 'note: another clipuh is running; the quit request cases are skipped.'
    } else {
        $listener = Start-FakeClipuh $fakeExe -QuitEvent $testQuitEvent
        Assert ((Invoke-Helper Close $fake 3 20) -eq 0) 'a clipuh that listens for the quit request is closed through it'
        Assert ($listener.WaitForExit(10000)) 'and its process is gone'
    }
    Assert ((Invoke-Helper Close $fake) -eq 0) 'nothing to close is fine'

    # The event is per session, not per folder: with a clipuh elsewhere it is not used.
    $elsewhere = New-FakeInstall (Join-Path $work 'elsewhere')
    $listener = Start-FakeClipuh $fakeExe -QuitEvent $testQuitEvent
    $other = Start-FakeClipuh (Join-Path $elsewhere 'current\clipuh.exe') -Stubborn
    $code = Invoke-Helper Close $fake 3
    Assert ($code -eq 11) "another running clipuh keeps the helper from using the quit request (exit code $code)"
    Assert (-not $listener.HasExited) 'the clipuh in the install folder was left alone'
    Assert (-not $other.HasExited) 'and so was the other one'
    $listener.Kill()
    $other.Kill()
    $null = $listener.WaitForExit(10000)
    $null = $other.WaitForExit(10000)

    # ---- refusals that touch nothing --------------------------------------------------
    $foreign = Join-Path $work 'foreign'
    New-Item -ItemType Directory -Path (Join-Path $foreign 'ClipuhApp') -Force | Out-Null
    $keep = Join-Path $foreign 'ClipuhApp\keep.txt'
    Set-Content -LiteralPath $keep -Value 'mine'
    $keyBefore = Test-Path -LiteralPath $uninstallKey
    $code = Invoke-Wizard -Dir $foreign -Log (Join-Path $work 'wizard-foreign.log')
    Assert ($code -ne 0) "a ClipuhApp folder with foreign files is refused (exit code $code)"
    Assert ((Get-Content -LiteralPath $keep) -eq 'mine') 'the foreign file is untouched'
    Assert (@(Get-ChildItem -LiteralPath (Join-Path $foreign 'ClipuhApp') -Force).Count -eq 1) 'nothing else was written into the foreign folder'
    Assert ((Test-Path -LiteralPath $uninstallKey) -eq $keyBefore) 'the refused install changed no uninstall entry'

    # A folder with only an Update.exe is not recognised as a clipuh installation.
    $weak = Join-Path $work 'weak'
    New-Item -ItemType Directory -Path (Join-Path $weak 'ClipuhApp') -Force | Out-Null
    Set-Content -LiteralPath (Join-Path $weak 'ClipuhApp\Update.exe') -Value 'not clipuh'
    $code = Invoke-Wizard -Dir $weak -Log (Join-Path $work 'wizard-weak.log')
    Assert ($code -ne 0) "a folder with just an Update.exe is refused (exit code $code)"
    Assert (@(Get-ChildItem -LiteralPath (Join-Path $weak 'ClipuhApp') -Force).Count -eq 1) 'nothing was written into it'

    $inside = New-FakeInstall (Join-Path $work 'inside')
    $code = Invoke-Wizard -Dir (Join-Path $inside 'current') -Log (Join-Path $work 'wizard-inside.log')
    Assert ($code -ne 0) "a folder inside a clipuh installation is refused (exit code $code)"
    Assert (-not (Test-Path -LiteralPath (Join-Path $inside 'current\ClipuhApp'))) 'nothing was created inside the installation'

    $protected = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) "clipuh-installer-test-$([guid]::NewGuid().ToString('N'))"
    $code = Invoke-Wizard -Dir $protected -Log (Join-Path $work 'wizard-protected.log')
    Assert ($code -ne 0) "a folder under Program Files is refused (exit code $code)"
    Assert (-not (Test-Path -LiteralPath $protected)) 'nothing was created under Program Files'

    if (-not $existing) {
        $runBefore = Get-RunValue
        $parent = Join-Path $work 'custom parent'   # a space on purpose
        $app = Join-Path $parent 'ClipuhApp'
        $log = Join-Path $work 'wizard.log'

        # ---- install --------------------------------------------------------------------
        $code = Invoke-Wizard -Dir $parent -Log $log -Extra @('/TASKS="desktopicon"')
        if ($code -ne 0) { Get-Content -LiteralPath $log -ErrorAction SilentlyContinue | Select-Object -Last 40 | Out-Host }
        Assert ($code -eq 0) "wizard installs silently into a custom folder (exit code $code)"
        Assert (Test-Path -LiteralPath (Join-Path $app 'Update.exe') -PathType Leaf) 'Update.exe exists'
        Assert (Test-Path -LiteralPath (Join-Path $app 'current\clipuh.exe') -PathType Leaf) 'current\clipuh.exe exists'
        Assert (Test-Path -LiteralPath $uninstallKey) 'Velopack "Apps & features" entry exists'
        $location = (Get-ItemProperty -LiteralPath $uninstallKey).InstallLocation
        Assert ($location -and (Same-Path $location $app)) "entry's InstallLocation is $app (was: $location)"
        Assert (-not (Test-Path -LiteralPath $innoKey)) 'the wizard wrote no uninstall entry of its own'
        Assert (-not (Get-Process clipuh -ErrorAction SilentlyContinue | Where-Object { $_.Path -and (Same-Path (Split-Path -Parent (Split-Path -Parent $_.Path)) $app) })) 'the silent install did not start clipuh'
        Assert ((Get-RunValue) -eq $runBefore) 'no autostart entry was written'
        Assert (Test-Path -LiteralPath $startMenu) 'Start menu shortcut exists'
        $shell = New-Object -ComObject WScript.Shell
        $start = $shell.CreateShortcut($startMenu)
        Assert (Same-Path $start.TargetPath (Join-Path $app 'current\clipuh.exe')) "Start menu shortcut targets the installed exe (was: $($start.TargetPath))"
        Assert (Test-Path -LiteralPath $desktopLink) 'desktop shortcut exists'
        $desktop = $shell.CreateShortcut($desktopLink)
        Assert ((Same-Path $desktop.TargetPath $start.TargetPath) -and (Same-Path $desktop.WorkingDirectory $start.WorkingDirectory)) 'desktop shortcut matches the Start menu shortcut'

        # ---- a second installation elsewhere is refused ---------------------------------
        $second = Join-Path $work 'second parent'
        $code = Invoke-Wizard -Dir $second -Log (Join-Path $work 'wizard-second.log')
        Assert ($code -ne 0) "a second install in another folder is refused (exit code $code)"
        Assert (-not (Test-Path -LiteralPath (Join-Path $second 'ClipuhApp'))) 'nothing was installed there'
        Assert (Same-Path (Get-ItemProperty -LiteralPath $uninstallKey).InstallLocation $app) 'the first install is still the registered one'

        # ---- a running clipuh -----------------------------------------------------------
        $realExe = Join-Path $app 'current\clipuh.exe'
        $realLength = (Get-Item -LiteralPath $realExe).Length
        $stubborn = Start-FakeClipuh $realExe -Stubborn
        $code = Invoke-Wizard -Dir $parent -Log (Join-Path $work 'wizard-running.log')
        Assert ($code -ne 0) "a silent install fails while clipuh runs (exit code $code)"
        Assert (-not $stubborn.HasExited) 'and does not touch it'
        $code = Invoke-Wizard -Dir $parent -Log (Join-Path $work 'wizard-stubborn.log') -Extra @('/CLOSEAPPS')
        Assert ($code -ne 0) "/CLOSEAPPS fails when clipuh does not close (exit code $code)"
        Assert (-not $stubborn.HasExited) 'and never kills it'
        $stubborn.Kill()
        $null = $stubborn.WaitForExit(10000)

        # A clipuh that handles the quit request (its real event name; only this group
        # runs it, on a machine without clipuh).
        $listener = Start-FakeClipuh $realExe -QuitEvent 'Local\clipuh-quit'
        $code = Invoke-Wizard -Dir $parent -Log (Join-Path $work 'wizard-quit.log') -Extra @('/CLOSEAPPS')
        Assert ($code -eq 0) "/CLOSEAPPS quits a clipuh through the quit request and reinstalls over it (exit code $code)"
        Assert $listener.HasExited 'the stand-in is gone'

        $graceful = Start-FakeClipuh $realExe
        $code = Invoke-Wizard -Dir $parent -Log (Join-Path $work 'wizard-close.log') -Extra @('/CLOSEAPPS')
        if ($code -ne 0) { Get-Content -LiteralPath (Join-Path $work 'wizard-close.log') -ErrorAction SilentlyContinue | Select-Object -Last 30 | Out-Host }
        Assert ($code -eq 0) "/CLOSEAPPS closes a clipuh that agrees and reinstalls over it (exit code $code)"
        Assert $graceful.HasExited 'the stand-in is gone'
        Assert ((Get-Item -LiteralPath $realExe).Length -eq $realLength) 'the reinstall restored the real clipuh.exe'

        # ---- Velopack fails: the wizard fails -------------------------------------------
        $lock = [IO.File]::Open($realExe, 'Open', 'Read', 'None')
        try {
            $code = Invoke-Wizard -Dir $parent -Log (Join-Path $work 'wizard-locked.log')
        } finally {
            $lock.Dispose()
        }
        Assert ($code -ne 0) "a Velopack failure (locked file) fails the wizard (exit code $code)"
        Assert (Test-Path -LiteralPath (Join-Path $app 'Update.exe')) 'the existing install survived the failed reinstall'

        # ---- uninstall ------------------------------------------------------------------
        $code = Invoke-Tool (Join-Path $app 'Update.exe') @('--uninstall', '--silent') 120
        Assert (Wait-Until { -not (Test-Path -LiteralPath $app) }) 'uninstall removes the ClipuhApp folder'
        Assert (Wait-Until { -not (Test-Path -LiteralPath $uninstallKey) } 10) 'uninstall removes the "Apps & features" entry'
        Assert (-not (Test-Path -LiteralPath $startMenu)) 'uninstall removes the Start menu shortcut'
        Assert (-not (Test-Path -LiteralPath $desktopLink)) 'uninstall removes the desktop shortcut'
        Assert (Test-Path -LiteralPath $parent) 'the chosen parent folder is left alone'
    }

    Write-Host "All installer checks passed for $Version."
} finally {
    foreach ($process in $fakes) {
        if (-not $process.HasExited) { $process.Kill() }
    }
    # Do not leave a test installation behind if a check failed half way. Only ever
    # the one this script made: it exists only when the install group ran.
    $leftover = Join-Path $work 'custom parent\ClipuhApp\Update.exe'
    if ((-not $existing) -and (Test-Path -LiteralPath $leftover)) {
        try {
            $null = Invoke-Tool $leftover @('--uninstall', '--silent') 120
            $null = Wait-Until { -not (Test-Path -LiteralPath (Split-Path -Parent $leftover)) } 30
        } catch {
            Write-Warning "could not uninstall the test installation in ${work}: $_"
        }
    }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
