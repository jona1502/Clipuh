# Helper of the setup wizard (clipuh-setup.iss): finds running clipuh.exe processes
# of the current session that live in <Target> (the folder being installed into) and
# can ask them to close. It never terminates a process, and never touches a clipuh
# that runs from another folder.
#
#   -Action List   exit 10 when one runs, 0 when none
#   -Action Close  asks them to exit and waits; exit 0 when none is left, 11 when one
#                  still runs. In this order:
#                  1. The quit request of the single-instance lock: the named event
#                     Local\clipuh-quit, which a running clipuh (since the version
#                     that added it) treats exactly like "Exit clipuh" in its tray
#                     menu, finishing a recording properly. Only used when every
#                     clipuh.exe of the session lives in <Target>, because the event
#                     is per session, not per folder. Waits up to -QuitTimeoutSeconds.
#                  2. For older versions, which have no such event: WM_CLOSE to every
#                     top-level window (hidden ones too). clipuh exits on that only
#                     when "minimize to tray" is off; by default the window just
#                     hides, and the user has to use "Exit clipuh" in the tray menu.
#                     Waits up to -TimeoutSeconds.
#
# Any other exit code means the helper itself failed.
param(
    [Parameter(Mandatory)][ValidateSet('List', 'Close')][string]$Action,
    [Parameter(Mandatory)][string]$Target,
    [int]$TimeoutSeconds = 15,
    [int]$QuitTimeoutSeconds = 30,
    # Only tests use another name (the instance name of a debug build is clipuh-debug).
    [string]$QuitEventName = 'Local\clipuh-quit'
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$prefix = $Target.TrimEnd('\') + '\'
$session = (Get-Process -Id $PID).SessionId

function Get-SessionClipuh {
    @(Get-CimInstance Win32_Process -Filter "Name = 'clipuh.exe'" | Where-Object {
        $_.SessionId -eq $session -and $_.ExecutablePath
    })
}

function Get-Running {
    @(Get-SessionClipuh | Where-Object {
        $_.ExecutablePath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
    })
}

function Wait-Gone([int]$Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while (@(Get-Running).Count -gt 0) {
        if ((Get-Date) -gt $deadline) { return $false }
        Start-Sleep -Milliseconds 300
    }
    $true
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
    [System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
    static extern IntPtr OpenEventW(uint access, bool inherit, string name);
    [System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError = true)] static extern bool SetEvent(IntPtr handle);
    [System.Runtime.InteropServices.DllImport("kernel32.dll", SetLastError = true)] static extern bool CloseHandle(IntPtr handle);
    public static void CloseWindowsOf(uint pid) {
        EnumWindows(delegate (IntPtr hwnd, IntPtr lparam) {
            uint owner;
            GetWindowThreadProcessId(hwnd, out owner);
            if (owner == pid) PostMessage(hwnd, 0x0010 /* WM_CLOSE */, IntPtr.Zero, IntPtr.Zero);
            return true;
        }, IntPtr.Zero);
    }
    // False when no instance listens (none runs, or it is too old).
    public static bool RequestQuit(string name) {
        IntPtr handle = OpenEventW(0x0002 /* EVENT_MODIFY_STATE */, false, name);
        if (handle == IntPtr.Zero) return false;
        try { return SetEvent(handle); } finally { CloseHandle(handle); }
    }
'@

if (@(Get-Running).Count -eq 0) { exit 0 }

# The event belongs to the session's one clipuh: use it only if that is the one in <Target>.
if (@(Get-SessionClipuh).Count -eq @(Get-Running).Count -and [Clipuh.Windows]::RequestQuit($QuitEventName)) {
    if (Wait-Gone $QuitTimeoutSeconds) { exit 0 }
}

foreach ($process in Get-Running) { [Clipuh.Windows]::CloseWindowsOf([uint32]$process.ProcessId) }
if (Wait-Gone $TimeoutSeconds) { exit 0 }
exit 11
