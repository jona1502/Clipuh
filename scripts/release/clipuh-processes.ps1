# Helper of the setup wizard (clipuh-setup.iss): finds running clipuh.exe processes
# of the current session that live in <Target> (the folder being installed into) and
# can ask them to close. It never terminates a process, and never touches a clipuh
# that runs from another folder.
#
#   -Action List   exit 10 when one runs, 0 when none
#   -Action Close  posts WM_CLOSE to every top-level window (hidden ones too) of
#                  those processes and waits up to -TimeoutSeconds; exit 0 when none
#                  is left, 11 when one still runs
#
# Any other exit code means the helper itself failed. WM_CLOSE is the only graceful
# way to ask clipuh to quit from outside: it exits normally (finishing a recording)
# when the main window closes, but with "minimize to tray" on (the default) closing
# the window only hides it, so the user has to use the tray menu "Exit clipuh".
param(
    [Parameter(Mandatory)][ValidateSet('List', 'Close')][string]$Action,
    [Parameter(Mandatory)][string]$Target,
    [int]$TimeoutSeconds = 15
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$prefix = $Target.TrimEnd('\') + '\'
$session = (Get-Process -Id $PID).SessionId

function Get-Running {
    @(Get-CimInstance Win32_Process -Filter "Name = 'clipuh.exe'" | Where-Object {
        $_.SessionId -eq $session -and $_.ExecutablePath -and
            $_.ExecutablePath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
    })
}

if ($Action -eq 'List') {
    if (@(Get-Running).Count -gt 0) { exit 10 }
    exit 0
}

Add-Type -Namespace Clipuh -Name Windows -MemberDefinition @'
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lparam);
    [System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc proc, IntPtr lparam);
    [System.Runtime.InteropServices.DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [System.Runtime.InteropServices.DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wparam, IntPtr lparam);
    public static void CloseWindowsOf(uint pid) {
        EnumWindows(delegate (IntPtr hwnd, IntPtr lparam) {
            uint owner;
            GetWindowThreadProcessId(hwnd, out owner);
            if (owner == pid) PostMessage(hwnd, 0x0010 /* WM_CLOSE */, IntPtr.Zero, IntPtr.Zero);
            return true;
        }, IntPtr.Zero);
    }
'@

foreach ($process in Get-Running) { [Clipuh.Windows]::CloseWindowsOf([uint32]$process.ProcessId) }
$deadline = (Get-Date).AddSeconds($TimeoutSeconds)
while (@(Get-Running).Count -gt 0) {
    if ((Get-Date) -gt $deadline) { exit 11 }
    Start-Sleep -Milliseconds 300
}
exit 0
