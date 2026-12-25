; Per-user installer of TeamsRelay Windows, compiled by tools/installer.ps1 (Inno Setup 6) from the portable ZIP.
; No administrator rights: program in %LOCALAPPDATA%\Programs, uninstaller in HKCU. Settings and logs
; (%LOCALAPPDATA%\TeamsRelayWindows) and the data of the relay are never removed. Command line, besides the standard switches:
;   /MERGETASKS=!startup   does not start the app at sign-in
;   /DATAFOLDER=path       folder with relay.env and state of an existing relay; without it the app makes its own
;   /DATADIR=path          folder of settings and logs other than the default one (tests)

#ifndef AppVersion
  #error AppVersion is required
#endif
#ifndef PayloadDir
  #error PayloadDir is required
#endif
#ifndef IconFile
  #error IconFile is required
#endif

#define AppName "TeamsRelay Windows"
#define AppExe "TeamsRelay.Windows.exe"

[Setup]
AppId={{4f3a1c52-6d0e-4b8e-9a77-2f1c0de5b6a4}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Everbright
AppPublisherURL=https://teams.everbright.it
VersionInfoVersion={#AppVersion}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} setup
DefaultDirName={autopf}\{#AppName}
DisableDirPage=yes
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputBaseFilename=TeamsRelay-Windows-x64-Setup
SetupIconFile={#IconFile}
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; a running copy closes in PrepareToInstall, where it stops the relay first, never through Restart Manager
CloseApplications=no
RestartApplications=no
SetupMutex=TeamsRelayWindowsSetup

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
en.StartupTask=Start at sign-in to Windows
en.StillOpen=TeamsRelay Windows is still running. Choose Exit from its tray icon and try again.
en.SettingsFailed=The program is installed, but its settings could not be saved.
en.LaunchApp=Start TeamsRelay Windows

[Tasks]
Name: "startup"; Description: "{cm:StartupTask}"

[Files]
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

; packages of the relay that this version no longer has
[InstallDelete]
Type: filesandordirs; Name: "{app}\relay"

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Comment: "Runs the Teams relay and shows its state"

[Run]
Filename: "{app}\{#AppExe}"; Parameters: "{code:DataArgument}"; WorkingDir: "{app}"; Description: "{cm:LaunchApp}"; Flags: postinstall nowait skipifsilent

; automatic updates can add files listed in the package manifest
[UninstallDelete]
Type: files; Name: "{app}\*.exe"
Type: files; Name: "{app}\*.config"
Type: files; Name: "{app}\*.txt"
Type: files; Name: "{app}\*.ps1"
Type: files; Name: "{app}\*.old"
Type: files; Name: "{app}\*.new"
Type: filesandordirs; Name: "{app}\relay"
Type: filesandordirs; Name: "{app}\relay.*"
Type: files; Name: "{app}\package-manifest.json"
Type: dirifempty; Name: "{app}"
Type: filesandordirs; Name: "{localappdata}\TeamsRelayWindows\Updates"

[Code]
const
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{4f3a1c52-6d0e-4b8e-9a77-2f1c0de5b6a4}_is1';
  // --close-running: 0 nothing was running, 1 it stays open, 3 it was running and has closed
  StaysOpen = 1;
  HasClosed = 3;

var
  WasRunning: Boolean;

function Quoted(Name, Value: String): String;
begin
  if Value = '' then Result := '' else Result := ' ' + Name + ' "' + Value + '"';
end;

function DataDir: String;
begin
  Result := ExpandConstant('{param:DATADIR|}');
end;

function DataArgument(Param: String): String;
begin
  Result := Quoted('--data-dir', DataDir);
end;

procedure RegisterPreviousData(PreviousDataKey: Integer);
begin
  SetPreviousData(PreviousDataKey, 'DataDir', DataDir);
end;

// the new program, extracted to {tmp}, closes the copy running on this data folder, whatever its version
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  ExtractTemporaryFiles('{app}\{#AppExe}*');
  if Exec(ExpandConstant('{tmp}\') + '{app}\{#AppExe}', '--close-running' + DataArgument(''), '', SW_HIDE, ewWaitUntilTerminated, Code) then
  begin
    WasRunning := Code = HasClosed;
    if Code = StaysOpen then Result := CustomMessage('StillOpen');
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
  Startup: String;
begin
  if CurStep <> ssPostInstall then Exit;
  if WizardIsTaskSelected('startup') then Startup := 'on' else Startup := 'off';
  if not Exec(ExpandConstant('{app}\{#AppExe}'), '--install-settings --startup ' + Startup + Quoted('--data-folder', ExpandConstant('{param:DATAFOLDER|}')) + DataArgument(''), '', SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    SuppressibleMsgBox(CustomMessage('SettingsFailed'), mbError, MB_OK, IDOK);
  // a silent setup over a running copy leaves it running; the wizard asks on its last page
  if WasRunning and WizardSilent then
    Exec(ExpandConstant('{app}\{#AppExe}'), DataArgument(''), ExpandConstant('{app}'), SW_SHOWNORMAL, ewNoWait, Code);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
  Dir, Exe: String;
begin
  if CurUninstallStep <> usUninstall then Exit;
  if not RegQueryStringValue(HKCU, UninstallKey, 'Inno Setup CodeFile: DataDir', Dir) then Dir := '';
  Exe := ExpandConstant('{app}\{#AppExe}');
  if Exec(Exe, '--close-running' + Quoted('--data-dir', Dir), '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = StaysOpen) then
  begin
    SuppressibleMsgBox(CustomMessage('StillOpen'), mbError, MB_OK, IDOK);
    Abort;
  end;
  // the start at sign-in goes only when it starts this copy
  Exec(Exe, '--uninstall-cleanup', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;
