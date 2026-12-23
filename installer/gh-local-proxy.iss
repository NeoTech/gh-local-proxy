; Built by release.ps1, which passes Version, Source and Output.
#ifndef Version
  #error Run release.ps1 to build this
#endif

[Setup]
AppId={{6B0E3C2A-7D41-4B7E-9C55-2F1D8A94E0B7}
AppName=GH Local Proxy
AppVersion={#Version}
AppPublisher=NeoTech
AppPublisherURL=https://github.com/NeoTech/gh-local-proxy
VersionInfoVersion={#Version}
; For this user only, so no administrator is needed.
PrivilegesRequired=lowest
DefaultDirName={autopf}\GH Local Proxy
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile={#Source}\LICENSE.txt
SetupIconFile=icon.ico
UninstallDisplayIcon={app}\icon.ico
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
; The app stays in the tray when asked to close, so it is told to quit below.
CloseApplications=no
OutputDir={#Output}
OutputBaseFilename=gh-local-proxy-{#Version}-setup

[Tasks]
Name: desktop; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "{#Source}\*"; DestDir: "{app}"; Flags: ignoreversion
Source: "icon.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\GH Local Proxy"; Filename: "{app}\gh-local-proxy.exe"; IconFilename: "{app}\icon.ico"
Name: "{autodesktop}\GH Local Proxy"; Filename: "{app}\gh-local-proxy.exe"; IconFilename: "{app}\icon.ico"; Tasks: desktop

[Run]
Filename: "{app}\gh-local-proxy.exe"; Description: "{cm:LaunchProgram,GH Local Proxy}"; Flags: nowait postinstall skipifsilent
; The app started this to update itself.
Filename: "{app}\gh-local-proxy.exe"; Flags: nowait; Check: Relaunch

; Settings and local repositories stay in the user's folder: they are the only copy.
[UninstallRun]
Filename: "{app}\gh-local-proxy.exe"; Parameters: "--quit"; RunOnceId: "Quit"
Filename: "{app}\gh-proxyd.exe"; Parameters: "unroute"; Flags: runhidden; RunOnceId: "Unroute"

[Code]
function Relaunch: Boolean;
begin
  Result := ExpandConstant('{param:RELAUNCH|0}') = '1';
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  App: String;
  Code: Integer;
begin
  App := ExpandConstant('{app}\gh-local-proxy.exe');
  if FileExists(App) then
    Exec(App, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;
