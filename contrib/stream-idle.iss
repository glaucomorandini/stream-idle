; Inno Setup script for the per-user Windows installer, stream-idle-setup-x64.exe.
; Build: ISCC.exe /DBin=<folder with stream-idle.exe and stream-idled.exe> /O<output folder> contrib\stream-idle.iss
; It installs to the same folder and creates the same shortcuts as install.ps1,
; so it upgrades an install made with that script.

#ifndef Bin
  #define Bin "..\target\x86_64-pc-windows-msvc\release"
#endif
#ifndef Version
  #define Version "0.1.0"
#endif

[Setup]
AppId={{6B0F1E2A-7C3D-4E59-9A8B-2D4C6E8F1A35}
AppName=stream-idle
AppVersion={#Version}
AppPublisher=stream-idle
DefaultDirName={localappdata}\Programs\stream-idle
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputBaseFilename=stream-idle-setup-x64
UninstallDisplayIcon={app}\stream-idle.exe
UninstallDisplayName=stream-idle
CloseApplications=yes
RestartApplications=no
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Files]
Source: "{#Bin}\stream-idle.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Bin}\stream-idled.exe"; DestDir: "{app}"; Flags: ignoreversion

[InstallDelete]
; GNU builds needed this loader. The MSVC build links it statically.
Type: files; Name: "{app}\WebView2Loader.dll"

[Icons]
Name: "{userprograms}\stream-idle"; Filename: "{app}\stream-idle.exe"; WorkingDir: "{app}"
; Same hidden start as install.ps1: the daemon is a console program.
Name: "{userstartup}\stream-idled"; Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; \
  Parameters: "-NoProfile -NonInteractive -WindowStyle Hidden -Command ""Start-Process -FilePath (Join-Path $env:LOCALAPPDATA 'Programs\stream-idle\stream-idled.exe') -ArgumentList run -WindowStyle Hidden"""; \
  WorkingDir: "{app}"

[Run]
Filename: "{app}\stream-idled.exe"; Parameters: "run"; Flags: nowait runhidden
Filename: "{app}\stream-idle.exe"; Description: "Open stream-idle"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM stream-idle.exe"; Flags: runhidden; RunOnceId: "StopWindow"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM stream-idled.exe"; Flags: runhidden; RunOnceId: "StopDaemon"

[Code]
// Stop the running daemon so its executable can be replaced.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM stream-idled.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Sleep(500);
  Result := '';
end;
