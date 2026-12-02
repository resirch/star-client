#ifndef MyAppVersion
  #define MyAppVersion "1.0.13"
#endif

[Setup]
AppId={{5E7C3A1D-9B42-4F68-8C1E-2D9A7F4B6E81}
AppName=Star Client
AppVersion={#MyAppVersion}
AppPublisher=resirch
AppPublisherURL=https://github.com/resirch/star-client
AppSupportURL=https://github.com/resirch/star-client/issues
AppUpdatesURL=https://github.com/resirch/star-client/releases
DefaultDirName={autopf}\Star Client
DefaultGroupName=Star Client
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\dist
OutputBaseFilename=star-client-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\star-client.exe
#ifdef MyAppIcon
SetupIconFile={#MyAppIcon}
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start Star Client automatically at sign-in"; GroupDescription: "Startup:"; Flags: unchecked
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\star-client.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Star Client"; Filename: "{app}\star-client.exe"
Name: "{autodesktop}\Star Client"; Filename: "{app}\star-client.exe"; Tasks: desktopicon

[Registry]
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Star Client"; ValueData: """{app}\star-client.exe"""; Flags: uninsdeletevalue; Tasks: autostart
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Star Client"; Flags: deletevalue; Tasks: not autostart

[Run]
Filename: "{app}\star-client.exe"; Description: "{cm:LaunchProgram,Star Client}"; Flags: nowait postinstall skipifsilent

[Code]
procedure StopRunningApp();
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM star-client.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningApp();
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopRunningApp();
end;
