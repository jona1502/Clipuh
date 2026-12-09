; Setup wizard of clipuh (Inno Setup 6). It only asks questions and then runs
; Velopack's own silent setup, which does the real install, owns the update
; mechanism, the Start menu shortcut and the "Apps & features" entry (and its
; uninstaller). This wizard is therefore not uninstallable and writes no
; uninstall entry of its own.
;
; Built by scripts/release/package-wizard.ps1, which passes:
;   /DAppVersion=0.2.0                 release version (may carry -rc.1)
;   /DVelopackSetup=<path>             Velopack's ClipuhApp-win-Setup.exe
; Optional: /DDesktopLinkName=<name>   desktop shortcut name (default: clipuh)
;
; The install folder is always <chosen folder>\ClipuhApp. Velopack deletes the
; whole folder on uninstall, so it must never be a folder that holds other data.
;
; This file is UTF-8 with a byte order mark: Inno Setup reads it as ANSI without.

#if Ver < EncodeVer(6, 3, 0)
  #error Inno Setup 6.3 or newer is required (ArchitecturesAllowed=x64compatible)
#endif
#ifndef AppVersion
  #error AppVersion is not defined (pass /DAppVersion=X.Y.Z)
#endif
#ifndef VelopackSetup
  #error VelopackSetup is not defined (pass /DVelopackSetup=<path>)
#endif
#ifndef DesktopLinkName
  #define DesktopLinkName "clipuh"
#endif
#define VelopackSetupName ExtractFileName(VelopackSetup)
#define NumericVersion Copy(AppVersion, 1, Pos("-", AppVersion + "-") - 1)
#define RepoRoot "..\.."

[Setup]
; Distinct from Velopack's pack id (ClipuhApp).
AppId={{3F6B2D0E-7A41-4C5B-9E1D-5C8A2B7D4F10}
AppName=clipuh
AppVersion={#AppVersion}
AppVerName=clipuh {#AppVersion}
AppPublisher=JX Industries
VersionInfoVersion={#NumericVersion}
VersionInfoProductName=clipuh
VersionInfoDescription=clipuh setup
; The parent of the install folder; see [Code].
DefaultDirName={localappdata}
AppendDefaultDirName=no
DisableProgramGroupPage=yes
DisableWelcomePage=no
DisableDirPage=no
DisableReadyPage=no
DisableFinishedPage=no
UsePreviousAppDir=no
CloseApplications=no
RestartApplications=no
Uninstallable=no
CreateUninstallRegKey=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
SetupIconFile={#RepoRoot}\assets\branding\clipuh-icon.ico
ShowLanguageDialog=no
LanguageDetectionMethod=uilanguage
OutputBaseFilename=clipuh-setup
Compression=lzma2
SolidCompression=yes
#ifexist RepoRoot + "\LICENSE"
LicenseFile={#RepoRoot}\LICENSE
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "german"; MessagesFile: "compiler:Languages\German.isl"

[CustomMessages]
english.DesktopIcon=Create a desktop shortcut
english.LaunchClipuh=Launch clipuh
english.DirIntro=Choose the folder in which Setup creates the folder "ClipuhApp". clipuh is installed into that folder.
english.DirResult=clipuh will be installed in:
english.ReadyDest=Install location:
english.Installing=Installing clipuh...
english.ErrNotAbsolute=The folder "%1" is not a full path on a local drive (for example C:\Users\You\Apps).
english.ErrProtected=Choose a folder that is not under Program Files or Windows: clipuh installs without administrator rights.
english.ErrNotWritable=You cannot write to the folder "%1". Choose another folder.
english.ErrIsInstall=The folder "%1" is, or lies inside, a clipuh installation. Choose another folder.
english.ErrNotFixed=The folder "%1" is not on a fixed local drive (network, removable and missing drives are not supported). Choose another folder.
english.ErrElsewhere=clipuh is already installed in "%1". Uninstall it first (Windows settings, Apps), then run Setup again.
english.ErrElsewhereFolder=clipuh is already installed in "%1". Uninstall it first (Windows settings, Apps), or choose the folder "%2" to install over it.
english.RunningAsk=clipuh is running. Close it and continue?
english.RunningStuck=clipuh could not be closed automatically. If it keeps running in the notification area, right-click its icon and choose "Exit clipuh" (a running recording is finished properly), then click Retry.
english.ErrRunning=clipuh is running. Close it (notification area icon, "Exit clipuh") and run Setup again, or start Setup with /CLOSEAPPS to let it try.
english.ErrOccupied=The folder "%1" already exists and holds other files. They would be deleted when clipuh is uninstalled. Choose another folder.
english.ErrSetup=The clipuh installation failed (exit code %1).%n%nLog file: %2%n%n%3
german.DesktopIcon=Desktop-Verknüpfung erstellen
german.LaunchClipuh=clipuh starten
german.DirIntro=Wählen Sie den Ordner, in dem das Setup den Ordner "ClipuhApp" anlegt. clipuh wird in diesen Ordner installiert.
german.DirResult=clipuh wird installiert in:
german.ReadyDest=Installationsort:
german.Installing=clipuh wird installiert...
german.ErrNotAbsolute=Der Ordner "%1" ist kein vollständiger Pfad auf einem lokalen Laufwerk (zum Beispiel C:\Users\Name\Apps).
german.ErrProtected=Wählen Sie einen Ordner außerhalb von Programme (Program Files) und Windows: clipuh wird ohne Administratorrechte installiert.
german.ErrNotWritable=In den Ordner "%1" kann nicht geschrieben werden. Wählen Sie einen anderen Ordner.
german.ErrIsInstall=Der Ordner "%1" ist eine clipuh-Installation oder liegt in einer. Wählen Sie einen anderen Ordner.
german.ErrNotFixed=Der Ordner "%1" liegt nicht auf einem lokalen, festen Laufwerk (Netzwerk-, Wechsel- und fehlende Laufwerke werden nicht unterstützt). Wählen Sie einen anderen Ordner.
german.ErrElsewhere=clipuh ist bereits in "%1" installiert. Deinstallieren Sie es zuerst (Windows-Einstellungen, Apps) und starten Sie das Setup dann erneut.
german.ErrElsewhereFolder=clipuh ist bereits in "%1" installiert. Deinstallieren Sie es zuerst (Windows-Einstellungen, Apps) oder wählen Sie den Ordner "%2", um darüber zu installieren.
german.RunningAsk=clipuh läuft gerade. Schließen und fortfahren?
german.RunningStuck=clipuh konnte nicht automatisch geschlossen werden. Läuft es im Infobereich weiter, klicken Sie mit der rechten Maustaste auf das Symbol und wählen Sie "Exit clipuh" (eine laufende Aufnahme wird sauber beendet). Klicken Sie dann auf Wiederholen.
german.ErrRunning=clipuh läuft gerade. Beenden Sie es (Symbol im Infobereich, "Exit clipuh") und starten Sie das Setup erneut, oder starten Sie das Setup mit /CLOSEAPPS, damit es das versucht.
german.ErrOccupied=Der Ordner "%1" existiert bereits und enthält andere Dateien. Sie würden beim Deinstallieren von clipuh gelöscht. Wählen Sie einen anderen Ordner.
german.ErrSetup=Die Installation von clipuh ist fehlgeschlagen (Exitcode %1).%n%nProtokolldatei: %2%n%n%3

[Tasks]
Name: "desktopicon"; Description: "{cm:DesktopIcon}"; Flags: unchecked

[Files]
; Extracted to a temporary folder by [Code], not installed.
Source: "{#VelopackSetup}"; Flags: dontcopy
Source: "clipuh-processes.ps1"; Flags: dontcopy

[Icons]
; Same target and working folder as Velopack's own Start menu shortcut. Velopack
; keeps "current" stable across updates; whether it removes this shortcut on
; uninstall is checked by scripts/release/test-installer.ps1.
Name: "{autodesktop}\{#DesktopLinkName}"; Filename: "{code:InstallDir}\current\clipuh.exe"; WorkingDir: "{code:InstallDir}\current"; Tasks: desktopicon

[Run]
Filename: "{code:InstallDir}\current\clipuh.exe"; WorkingDir: "{code:InstallDir}\current"; Description: "{cm:LaunchClipuh}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
const
  AppFolder = 'ClipuhApp';
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipuhApp';
  DRIVE_FIXED = 3;
  // Seconds that the helper waits for clipuh to exit after the quit request (a
  // running recording is finished first) and after WM_CLOSE (older versions).
  QuitTimeout = 30;
  CloseTimeout = 15;

var
  DirResultLabel: TNewStaticText;
  OldDirEditChange: TNotifyEvent;

function GetLongPathNameW(ShortPath: String; LongPath: String; Len: Cardinal): Cardinal;
  external 'GetLongPathNameW@kernel32.dll stdcall';
function GetDriveTypeW(RootPath: String): Cardinal;
  external 'GetDriveTypeW@kernel32.dll stdcall';

// Expands 8.3 short names of an existing path. Junctions and symbolic links are
// not resolved: a link below an allowed folder can still point somewhere else.
function LongPath(Path: String): String;
var
  Buffer: String;
  Len: Cardinal;
begin
  Result := Path;
  SetLength(Buffer, 1024);
  Len := GetLongPathNameW(Path, Buffer, 1024);
  if (Len > 0) and (Len < 1024) then
    Result := Copy(Buffer, 1, Len);
end;

// Absolute, without trailing backslash, 8.3 names expanded as far as the path exists.
function NormalizePath(Path: String): String;
var
  Base, Rest, Up: String;
begin
  Base := RemoveBackslashUnlessRoot(ExpandFileName(Trim(Path)));
  Rest := '';
  while (Base <> '') and not DirExists(Base) do
  begin
    Up := ExtractFileDir(Base);
    if (Up = '') or (Up = Base) then
    begin
      Result := Base + Rest;
      Exit;
    end;
    Rest := '\' + ExtractFileName(Base) + Rest;
    Base := Up;
  end;
  if Rest = '' then
    Result := RemoveBackslashUnlessRoot(LongPath(Base))
  else
    Result := RemoveBackslash(LongPath(Base)) + Rest;
end;

// The folder the user chose; the same value everywhere.
function ParentDir: String;
begin
  Result := NormalizePath(WizardDirValue);
end;

// The folder that Velopack installs into; also used by [Icons] and [Run].
function InstallDir(Param: String): String;
begin
  Result := AddBackslash(ParentDir) + AppFolder;
end;

function IsUnder(Path, Base: String): Boolean;
begin
  Path := Lowercase(RemoveBackslashUnlessRoot(Path));
  Base := Lowercase(RemoveBackslashUnlessRoot(Base));
  Result := (Path = Base) or (Pos(AddBackslash(Base), Path) = 1);
end;

// An unreadable folder counts as occupied.
function DirHasEntries(Dir: String): Boolean;
var
  Found: TFindRec;
begin
  Result := True;
  if FindFirst(AddBackslash(Dir) + '*', Found) then
  begin
    try
      Result := False;
      repeat
        if (Found.Name <> '.') and (Found.Name <> '..') then
        begin
          Result := True;
          Break;
        end;
      until not FindNext(Found);
    finally
      FindClose(Found);
    end;
  end;
end;

// The closest folder at or above Path that exists, or '' if the drive is missing.
function ExistingAncestor(Path: String): String;
var
  Up: String;
begin
  Result := Path;
  while (Result <> '') and not DirExists(Result) do
  begin
    Up := ExtractFileDir(Result);
    if (Up = '') or (Up = Result) then
    begin
      Result := '';
      Exit;
    end;
    Result := Up;
  end;
end;

function CanWriteTo(Dir: String): Boolean;
var
  Probe: String;
begin
  Probe := AddBackslash(Dir) + '.clipuh-write-test-' + GetDateTimeString('yyyymmddhhnnss', #0, #0) + '.tmp';
  Result := SaveStringToFile(Probe, 'x', False) and FileExists(Probe);
  if Result then
    DeleteFile(Probe);
end;

// A Velopack installation of clipuh: the updater, the current app and the packages.
function IsClipuhInstall(Dir: String): Boolean;
begin
  Dir := AddBackslash(Dir);
  Result := FileExists(Dir + 'Update.exe') and FileExists(Dir + 'current\clipuh.exe') and
    DirExists(Dir + 'packages');
end;

// Where clipuh is installed for this user already ('' if nowhere): the folder in
// Velopack's "Apps & features" entry, or else the default folder. A stale entry
// whose folder no longer holds an installation is ignored.
function ExistingInstall: String;
var
  Location: String;
begin
  Result := '';
  if RegQueryStringValue(HKCU, UninstallKey, 'InstallLocation', Location) and (Trim(Location) <> '') then
  begin
    Location := NormalizePath(Location);
    if FileExists(AddBackslash(Location) + 'Update.exe') then
      Result := Location;
  end;
  if Result = '' then
  begin
    Location := NormalizePath(ExpandConstant('{localappdata}\' + AppFolder));
    if IsClipuhInstall(Location) then
      Result := Location;
  end;
end;

// '' when <chosen folder>\ClipuhApp can be installed into, else the reason.
function ValidateTarget: String;
var
  Parent, Target, Ancestor, Up, Existing: String;
begin
  Result := '';
  Parent := ParentDir;
  Target := InstallDir('');
  if (Length(Parent) < 3) or (Parent[2] <> ':') or (Parent[3] <> '\') then
  begin
    Result := FmtMessage(CustomMessage('ErrNotAbsolute'), [Trim(WizardDirValue)]);
    Exit;
  end;
  // Not a mapped network drive, a removable drive or a missing drive.
  if GetDriveTypeW(Copy(Parent, 1, 3)) <> DRIVE_FIXED then
  begin
    Result := FmtMessage(CustomMessage('ErrNotFixed'), [Parent]);
    Exit;
  end;

  if IsUnder(Parent, NormalizePath(ExpandConstant('{commonpf32}'))) or
     IsUnder(Parent, NormalizePath(ExpandConstant('{commonpf64}'))) or
     IsUnder(Parent, NormalizePath(ExpandConstant('{win}'))) or
     IsUnder(Parent, NormalizePath(ExpandConstant('{sys}'))) then
  begin
    Result := CustomMessage('ErrProtected');
    Exit;
  end;

  Ancestor := ExistingAncestor(Parent);
  if (Ancestor = '') or not CanWriteTo(Ancestor) then
  begin
    Result := FmtMessage(CustomMessage('ErrNotWritable'), [Parent]);
    Exit;
  end;

  // The chosen folder is, or lies inside, a clipuh installation: installing into
  // it would nest one install inside the other, and uninstalling the outer one
  // deletes both.
  Up := Parent;
  while Up <> '' do
  begin
    if IsClipuhInstall(Up) then
    begin
      Result := FmtMessage(CustomMessage('ErrIsInstall'), [Up]);
      Exit;
    end;
    if ExtractFileDir(Up) = Up then
      Break;
    Up := ExtractFileDir(Up);
  end;

  Existing := ExistingInstall;
  if (Existing <> '') and IsUnder(Parent, Existing) then
  begin
    Result := FmtMessage(CustomMessage('ErrIsInstall'), [Existing]);
    Exit;
  end;

  // Velopack replaces and, on uninstall, deletes the whole folder. An existing
  // clipuh install is fine (reinstall); anything else is somebody's data.
  if FileExists(Target) or (DirExists(Target) and DirHasEntries(Target) and
     not IsClipuhInstall(Target) and not SameText(Target, Existing)) then
  begin
    Result := FmtMessage(CustomMessage('ErrOccupied'), [Target]);
    Exit;
  end;

  // One installation per user: Velopack's "Apps & features" entry and the Start
  // menu shortcut are shared, a second install would orphan the first.
  if (Existing <> '') and not SameText(Existing, Target) then
  begin
    if SameText(ExtractFileName(Existing), AppFolder) then
      Result := FmtMessage(CustomMessage('ErrElsewhereFolder'), [Existing, ExtractFileDir(Existing)])
    else
      Result := FmtMessage(CustomMessage('ErrElsewhere'), [Existing]);
  end;
end;

function HasParam(Name: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), Name) = 0 then
      Result := True;
end;

// Runs scripts\release\clipuh-processes.ps1; False if it could not run at all.
function RunProcessHelper(Action: String; var Code: Integer): Boolean;
var
  PowerShell: String;
begin
  Result := False;
  PowerShell := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
  if not FileExists(PowerShell) then
    Exit;
  ExtractTemporaryFile('clipuh-processes.ps1');
  Result := Exec(PowerShell, '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' +
    ExpandConstant('{tmp}\clipuh-processes.ps1') + '" -Action ' + Action + ' -Target "' +
    InstallDir('') + '" -TimeoutSeconds ' + IntToStr(CloseTimeout) + ' -QuitTimeoutSeconds ' +
    IntToStr(QuitTimeout), '', SW_HIDE,
    ewWaitUntilTerminated, Code);
end;

// If the check itself fails, Setup goes on: Velopack then reports a locked folder.
function ClipuhRunning: Boolean;
var
  Code: Integer;
begin
  Result := False;
  if not RunProcessHelper('List', Code) then
    Log('Could not run the check for a running clipuh')
  else if Code = 10 then
    Result := True
  else if Code <> 0 then
    Log('The check for a running clipuh failed with exit code ' + IntToStr(Code));
  if Result then
    Log('clipuh is running from ' + InstallDir(''));
end;

// Asks clipuh to exit and waits (it never gets killed): through its quit request,
// which does what "Exit clipuh" in the tray menu does, or for older versions
// through WM_CLOSE, which with "minimize to tray" on only hides its window.
procedure CloseClipuh;
var
  Code: Integer;
begin
  Log('Asking clipuh to close');
  if not RunProcessHelper('Close', Code) then
    Log('Could not run the helper that closes clipuh')
  else
    Log('The helper that closes clipuh returned ' + IntToStr(Code));
end;

// Wizard: ask, close, and let the user finish the job through the tray menu.
function EnsureClipuhClosed: Boolean;
begin
  Result := True;
  if not ClipuhRunning then
    Exit;
  if MsgBox(CustomMessage('RunningAsk'), mbConfirmation, MB_YESNO) <> IDYES then
  begin
    Result := False;
    Exit;
  end;
  while ClipuhRunning do
  begin
    CloseClipuh;
    if ClipuhRunning then
      if MsgBox(CustomMessage('RunningStuck'), mbError, MB_RETRYCANCEL) <> IDRETRY then
      begin
        Result := False;
        Exit;
      end;
  end;
end;

procedure UpdateDirResult;
begin
  DirResultLabel.Caption := CustomMessage('DirResult') + #13#10 + InstallDir('');
end;

procedure DirEditChange(Sender: TObject);
begin
  if OldDirEditChange <> nil then
    OldDirEditChange(Sender);
  UpdateDirResult;
end;

procedure InitializeWizard;
begin
  WizardForm.SelectDirLabel.Caption := CustomMessage('DirIntro');
  WizardForm.DiskSpaceLabel.Visible := False;

  DirResultLabel := TNewStaticText.Create(WizardForm);
  DirResultLabel.Parent := WizardForm.SelectDirPage;
  DirResultLabel.AutoSize := False;
  DirResultLabel.WordWrap := True;
  DirResultLabel.Left := WizardForm.DirEdit.Left;
  DirResultLabel.Width := WizardForm.DirEdit.Width;
  DirResultLabel.Top := WizardForm.DirEdit.Top + WizardForm.DirEdit.Height + ScaleY(16);
  DirResultLabel.Height := ScaleY(40);
  DirResultLabel.Font.Style := [fsBold];

  OldDirEditChange := WizardForm.DirEdit.OnChange;
  WizardForm.DirEdit.OnChange := @DirEditChange;
  UpdateDirResult;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectDir then
    UpdateDirResult;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  Reason: String;
begin
  Result := True;
  // Silent installs are checked in PrepareToInstall; a message box would hang them.
  if WizardSilent then
    Exit;
  if CurPageID = wpSelectDir then
  begin
    Reason := ValidateTarget;
    if Reason <> '' then
    begin
      MsgBox(Reason, mbError, MB_OK);
      Result := False;
    end;
  end
  else if CurPageID = wpReady then
    // Cancel keeps the user on this page.
    Result := EnsureClipuhClosed;
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo, MemoTypeInfo,
  MemoComponentsInfo, MemoGroupInfo, MemoTasksInfo: String): String;
begin
  Result := CustomMessage('ReadyDest') + NewLine + Space + InstallDir('');
  if MemoTasksInfo <> '' then
    Result := Result + NewLine + NewLine + MemoTasksInfo;
end;

// Also runs for /VERYSILENT /DIR=..., which skips the pages above. A running
// clipuh fails the install, unless /CLOSEAPPS is given and it closes in time.
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := ValidateTarget;
  if Result <> '' then
  begin
    Log('Refusing to install: ' + Result);
    Exit;
  end;
  if ClipuhRunning then
  begin
    if WizardSilent and HasParam('/CLOSEAPPS') then
      CloseClipuh;
    if ClipuhRunning then
    begin
      Result := CustomMessage('ErrRunning');
      Log('Refusing to install: clipuh is running');
    end;
  end;
end;

function LastChars(const Text: String; Count: Integer): String;
begin
  if Length(Text) > Count then
    Result := '...' + Copy(Text, Length(Text) - Count + 1, Count)
  else
    Result := Text;
end;

procedure RunVelopackSetup;
var
  Setup, LogFile, Target, Excerpt, Failure: String;
  Output: AnsiString;
  ExitCode: Integer;
begin
  Target := InstallDir('');
  // Not in the Setup temp folder: it is deleted when Setup exits, and the user needs the log.
  LogFile := ExpandConstant('{%TEMP}\clipuh-velopack-setup.log');
  DeleteFile(LogFile);
  WizardForm.StatusLabel.Caption := CustomMessage('Installing');
  WizardForm.FilenameLabel.Caption := '';
  WizardForm.ProgressGauge.Style := npbstMarquee;

  ExtractTemporaryFile('{#VelopackSetupName}');
  Setup := ExpandConstant('{tmp}\{#VelopackSetupName}');
  // --silent also keeps Velopack from starting clipuh; the Finish page does that.
  Log('Running ' + Setup + ' --silent --installto ' + Target);
  if not Exec(Setup, '--silent --installto "' + Target + '" --log "' + LogFile + '"', '',
              SW_HIDE, ewWaitUntilTerminated, ExitCode) then
    ExitCode := -1;
  Log('Velopack setup exit code: ' + IntToStr(ExitCode));

  if ExitCode <> 0 then
  begin
    Excerpt := '';
    if LoadStringFromFile(LogFile, Output) then
      Excerpt := LastChars(String(Output), 1500);
    Failure := FmtMessage(CustomMessage('ErrSetup'), [IntToStr(ExitCode), LogFile, Excerpt]);
    Log(Failure);
    SuppressibleMsgBox(Failure, mbCriticalError, MB_OK, IDOK);
    Abort;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    RunVelopackSetup;
end;
