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
english.ErrIsInstall=The folder "%1" is itself a clipuh installation. Choose the folder that contains it, or another folder.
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
german.ErrIsInstall=Der Ordner "%1" ist selbst eine clipuh-Installation. Wählen Sie den Ordner, der ihn enthält, oder einen anderen Ordner.
german.ErrOccupied=Der Ordner "%1" existiert bereits und enthält andere Dateien. Sie würden beim Deinstallieren von clipuh gelöscht. Wählen Sie einen anderen Ordner.
german.ErrSetup=Die Installation von clipuh ist fehlgeschlagen (Exitcode %1).%n%nProtokolldatei: %2%n%n%3

[Tasks]
Name: "desktopicon"; Description: "{cm:DesktopIcon}"; Flags: unchecked

[Files]
; Extracted to a temporary folder by [Code], not installed.
Source: "{#VelopackSetup}"; Flags: dontcopy

[Icons]
; Same target and working folder as Velopack's own Start menu shortcut. Velopack
; keeps "current" stable across updates; whether it removes this shortcut on
; uninstall is checked by scripts/release/test-installer.ps1.
Name: "{autodesktop}\{#DesktopLinkName}"; Filename: "{code:InstallDir}\current\clipuh.exe"; WorkingDir: "{code:InstallDir}\current"; Tasks: desktopicon

[Run]
Filename: "{code:InstallDir}\current\clipuh.exe"; WorkingDir: "{code:InstallDir}\current"; Description: "{cm:LaunchClipuh}"; Flags: nowait postinstall skipifsilent

[Code]
const
  AppFolder = 'ClipuhApp';

var
  DirResultLabel: TNewStaticText;

function ParentDir: String;
begin
  Result := RemoveBackslashUnlessRoot(ExpandFileName(WizardDirValue));
end;

{ The folder that Velopack installs into; also used by [Icons] and [Run]. }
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

function DirHasEntries(Dir: String): Boolean;
var
  Found: TFindRec;
begin
  Result := False;
  if FindFirst(AddBackslash(Dir) + '*', Found) then
  begin
    try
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

{ The closest folder at or above Path that exists, or '' if the drive is missing. }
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

{ '' when <chosen folder>\ClipuhApp can be installed into, else the reason. }
function ValidateTarget: String;
var
  Raw, Parent, Target, Ancestor: String;
begin
  Result := '';
  Raw := Trim(WizardDirValue);
  if (Length(Raw) < 3) or (Raw[2] <> ':') or (Raw[3] <> '\') then
  begin
    Result := FmtMessage(CustomMessage('ErrNotAbsolute'), [Raw]);
    Exit;
  end;
  Parent := ParentDir;
  Target := InstallDir('');

  if IsUnder(Parent, ExpandConstant('{commonpf32}')) or IsUnder(Parent, ExpandConstant('{commonpf64}')) or
     IsUnder(Parent, ExpandConstant('{win}')) or IsUnder(Parent, ExpandConstant('{sys}')) then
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

  { The chosen folder is itself a clipuh installation: installing into it would
    nest one install inside the other, and uninstalling the outer one deletes both. }
  if FileExists(AddBackslash(Parent) + 'Update.exe') and DirExists(AddBackslash(Parent) + 'current') then
  begin
    Result := FmtMessage(CustomMessage('ErrIsInstall'), [Parent]);
    Exit;
  end;

  { Velopack replaces and, on uninstall, deletes the whole folder. An existing
    clipuh install is fine (reinstall); anything else is somebody's data. }
  if FileExists(Target) or (DirExists(Target) and DirHasEntries(Target) and
     not FileExists(AddBackslash(Target) + 'Update.exe')) then
    Result := FmtMessage(CustomMessage('ErrOccupied'), [Target]);
end;

procedure UpdateDirResult;
begin
  DirResultLabel.Caption := CustomMessage('DirResult') + #13#10 + InstallDir('');
end;

procedure DirEditChange(Sender: TObject);
begin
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
  if CurPageID = wpSelectDir then
  begin
    Reason := ValidateTarget;
    if Reason <> '' then
    begin
      MsgBox(Reason, mbError, MB_OK);
      Result := False;
    end;
  end;
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo, MemoTypeInfo,
  MemoComponentsInfo, MemoGroupInfo, MemoTasksInfo: String): String;
begin
  Result := CustomMessage('ReadyDest') + NewLine + Space + InstallDir('');
  if MemoTasksInfo <> '' then
    Result := Result + NewLine + NewLine + MemoTasksInfo;
end;

{ Also runs for /VERYSILENT /DIR=..., which skips the folder page. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := ValidateTarget;
  if Result <> '' then
    Log('Refusing to install: ' + Result);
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
  { Not in the Setup temp folder: it is deleted when Setup exits, and the user needs the log. }
  LogFile := ExpandConstant('{%TEMP}\clipuh-velopack-setup.log');
  DeleteFile(LogFile);
  WizardForm.StatusLabel.Caption := CustomMessage('Installing');
  WizardForm.FilenameLabel.Caption := '';
  WizardForm.ProgressGauge.Style := npbstMarquee;

  ExtractTemporaryFile('{#VelopackSetupName}');
  Setup := ExpandConstant('{tmp}\{#VelopackSetupName}');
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
