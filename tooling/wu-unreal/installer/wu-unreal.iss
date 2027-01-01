; Installer for the folder that script/package-unreal.ps1 makes.
; Build it with script/build-unreal-installer.ps1, which sets these:
;   PackageDir  that folder
;   OutputDir   where the installer goes
;   Version     the version to show in Windows

#define AppName "Wu for Unreal"
#define ExtensionDir "{localappdata}\Wu\extensions\installed\unreal"

[Setup]
AppId={{D56C50D2-76CD-4C6C-9FA2-1F6EA6E0E1B7}
AppName={#AppName}
AppVersion={#Version}
AppVerName={#AppName} {#Version}
AppPublisher=Dan Treble
AppPublisherURL=https://github.com/dantreble/wu
AppUpdatesURL=https://github.com/dantreble/wu/releases
VersionInfoVersion={#Version}
; For the current user only, so that it needs no administrator.
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\{#AppName}
DisableProgramGroupPage=yes
DisableReadyPage=yes
OutputDir={#OutputDir}
OutputBaseFilename=wu-unreal-setup-x86_64
SetupIconFile=..\..\..\crates\wu\resources\windows\app-icon.ico
UninstallDisplayIcon={app}\Wu.exe
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
MinVersion=10.0.16299
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
ChangesEnvironment=yes
ChangesAssociations=yes
; The package is built for the dev channel, which never updates itself. This must
; match `app_identifier()` in crates/release_channel/src/lib.rs.
AppMutex=Wu-Editor-Dev-Instance-Mutex
; Language servers can outlive the window for a moment.
CloseApplications=force
RestartApplications=no

[Messages]
FinishedLabel=[name] is installed.%n%nTo open an Unreal project, right-click its .uproject file in Explorer and choose "Open with Wu". Windows 11 lists it under "Show more options".%n%nThe first time, Wu asks Unreal how your project is built, which can take several minutes.

[Tasks]
Name: "explorer"; Description: "Add ""Open with Wu"" to the Explorer menu of .uproject files"
Name: "desktopicon"; Description: "Create a desktop icon"; Flags: unchecked

[InstallDelete]
; clangd reads every header in its own include folder, so none may be left over.
Type: filesandordirs; Name: "{app}\bin\clangd"

[Files]
; install.* and README.txt are for the zip.
Source: "{#PackageDir}\*"; DestDir: "{app}"; Excludes: "\install.cmd,\install.ps1,\README.txt,\extension"; Flags: ignoreversion recursesubdirs
Source: "{#PackageDir}\extension\*"; DestDir: "{#ExtensionDir}"; Flags: ignoreversion recursesubdirs

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\Wu.exe"; AppUserModelID: "Farshed.Wu.Dev"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\Wu.exe"; AppUserModelID: "Farshed.Wu.Dev"; Tasks: desktopicon

[Run]
Filename: "{app}\bin\wu-unreal.exe"; Parameters: "register"; Flags: runhidden; Tasks: explorer
; Through Explorer, because programs that setup starts do not get the new PATH.
Filename: "{win}\explorer.exe"; Parameters: """{app}\Wu.exe"""; Description: "Start {#AppName}"; Flags: nowait postinstall skipifsilent unchecked

[UninstallRun]
Filename: "{app}\bin\wu-unreal.exe"; Parameters: "unregister"; Flags: runhidden; RunOnceId: "unregister"; Tasks: explorer

[Code]
const
  ReparsePoint = $400;

// Puts Folder first in the user's PATH, or removes it. First, because the
// extension starts the first wu-unreal it finds. Entries such as
// %USERPROFILE%\bin stay unexpanded.
procedure UpdatePath(Folder: String; Add: Boolean);
var
  Path, Entry, Kept: String;
  Separator: Integer;
begin
  if not RegQueryStringValue(HKCU, 'Environment', 'Path', Path) then
    Path := '';
  Kept := '';
  while Path <> '' do begin
    Separator := Pos(';', Path);
    if Separator = 0 then
      Separator := Length(Path) + 1;
    Entry := Copy(Path, 1, Separator - 1);
    Delete(Path, 1, Separator);
    if (Entry <> '') and (CompareText(RemoveBackslashUnlessRoot(Entry), Folder) <> 0) then begin
      if Kept <> '' then
        Kept := Kept + ';';
      Kept := Kept + Entry;
    end;
  end;
  if Add then begin
    if Kept <> '' then
      Kept := ';' + Kept;
    Kept := Folder + Kept;
  end;
  RegWriteExpandStringValue(HKCU, 'Environment', 'Path', Kept);
end;

// A dev extension is a link to its source folder: remove the link only.
procedure RemoveExtension(Folder: String);
var
  Found: TFindRec;
  IsLink: Boolean;
begin
  if not FindFirst(Folder, Found) then
    exit;
  IsLink := (Found.Attributes and ReparsePoint) <> 0;
  FindClose(Found);
  if IsLink then
    RemoveDir(Folder)
  else
    DelTree(Folder, True, True, True);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    RemoveExtension(ExpandConstant('{#ExtensionDir}'));
  if CurStep = ssPostInstall then
    UpdatePath(ExpandConstant('{app}\bin'), True);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    UpdatePath(ExpandConstant('{app}\bin'), False);
end;
