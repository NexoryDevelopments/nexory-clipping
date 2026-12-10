; Nexory Clipping — Windows x64 Inno Setup 6 Installer
; Build via: .\installer\build-installer.ps1

#ifndef AppVersion
  #define AppVersion "1.0.0"
#endif
#ifndef AppVersionQuad
  #define AppVersionQuad "1.0.0.0"
#endif
#ifndef ExeSource
  #define ExeSource "..\target\release\Nexory Clipping.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\target\release"
#endif

#define AppName "Nexory Clipping"
#define AppExe "Nexory Clipping.exe"
#define AppPublisher "Nexory Developments"
#define AppURL "https://github.com/NexoryDevelopments/nexory-clipping"
#define SetupBaseName "Nexory-Clipping-" + AppVersion + "-x64-setup"

[Setup]
; Stable GUID for upgrade detection. Never change after the first public release.
AppId={{8F6C2C4E-5E1B-4A9A-9D4A-6F2E9B7C4A10}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; Per-user install by default (no UAC prompt and no extra install-mode dialog).
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename={#SetupBaseName}
SetupIconFile=..\assets\icons\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=zip
SolidCompression=no
WizardStyle=modern
AppMutex=Local\NexoryClipping
CloseApplications=yes
RestartApplications=yes
VersionInfoVersion={#AppVersionQuad}
VersionInfoProductVersion={#AppVersionQuad}
VersionInfoProductName={#AppName}
VersionInfoCompany={#AppPublisher}
VersionInfoDescription={#AppName} Installer
VersionInfoCopyright=Copyright (c) {#AppPublisher}
VersionInfoOriginalFileName={#SetupBaseName}.exe

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Components]
Name: "core"; Description: "{#AppName}"; Types: full compact custom; Flags: fixed
Name: "languages"; Description: "Language packs"; Types: full custom
Name: "languages\en"; Description: "English (EN.json)"; Types: full custom
Name: "languages\sv"; Description: "Swedish / Svenska (SV.json)"; Types: full custom

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "startup"; Description: "Start {#AppName} when Windows starts"; GroupDescription: "Startup:"; Flags: unchecked

[Files]
Source: "{#ExeSource}"; DestDir: "{app}"; DestName: "{#AppExe}"; Components: core; Flags: ignoreversion
Source: "..\TRANSLATIONS.md"; DestDir: "{app}\languages"; Components: core; Flags: ignoreversion
Source: "..\assets\languages\EN.json"; DestDir: "{app}\languages"; Components: languages\en; Flags: ignoreversion
Source: "..\assets\languages\SV.json"; DestDir: "{app}\languages"; Components: languages\sv; Flags: ignoreversion
Source: "..\upload\*.js"; DestDir: "{app}\upload"; Components: core; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#AppName}"; ValueData: """{app}\{#AppExe}"" --tray"; Tasks: startup; Flags: uninsdeletevalue

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{app}\games.json"
Type: filesandordirs; Name: "{app}\languages"
Type: filesandordirs; Name: "{app}\upload"

[Code]
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if (CurUninstallStep = usPostUninstall) and (not UninstallSilent) then
  begin
    DataDir := ExpandConstant('{localappdata}\Nexory');
    if FileExists(DataDir + '\config.toml') then
    begin
      if MsgBox(
        'Do you also want to delete your {#AppName} settings and cache in:' + #13#10 +
        DataDir + '?' + #13#10#13#10 +
        '(Your saved clips and screenshots folder will not be deleted.)',
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDYES then
      begin
        DeleteFile(DataDir + '\config.toml');
        DeleteFile(DataDir + '\games.toml');
        DeleteFile(DataDir + '\uploads.json');
        DeleteFile(DataDir + '\diagnostics.json');
        DeleteFile(DataDir + '\update-check.json');
        DeleteFile(DataDir + '\crash.log');
        DeleteFile(DataDir + '\crash.log.old');
        DeleteFile(DataDir + '\pending-media-move.json');
        DelTree(DataDir + '\replay', True, True, True);
        DelTree(DataDir + '\exports', True, True, True);
        DelTree(DataDir + '\upload-templates', True, True, True);
        RemoveDir(DataDir);
      end;
    end;
  end;
end;
