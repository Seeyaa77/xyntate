; One-file setup for Windows: the app, its launchers, shortcuts and an uninstaller.
; Built by CI (choco install innosetup) so nobody has to run Inno Setup by hand.
; Everything it ships is staged in dist/ first:
;   ISCC.exe /DMyVersion=0.4.0 installer\xyntate.iss

#ifndef MyVersion
  #define MyVersion "0.0.0"
#endif

; Staging folder: xyntate.exe, config.example.json, README.md, scripts/, assets/.
#define Stage "..\dist"

[Setup]
AppId={{2C6F1B84-77A2-4C31-9AD8-4E5B2C1F0A73}
AppName=xyntate
AppVersion={#MyVersion}
AppVerName=xyntate {#MyVersion}
AppPublisher=xyntate
AppPublisherURL=https://github.com/Seeyaa77/xyntate
AppSupportURL=https://github.com/Seeyaa77/xyntate/issues
AppUpdatesURL=https://github.com/Seeyaa77/xyntate/releases
; Per-user, writable: the proxy, the updater and the stats all write next to the exe.
DefaultDirName={localappdata}\Programs\xyntate
DefaultGroupName=xyntate
DisableProgramGroupPage=yes
; No admin prompt, and no all-users mode: an elevated install into Program Files leaves a copy
; the user cannot write, which kills the log, the usage stats and the self-update.
PrivilegesRequired=lowest
OutputDir={#Stage}
OutputBaseFilename=xyntate-setup-{#MyVersion}
SetupIconFile={#Stage}\assets\xyntate.ico
UninstallDisplayIcon={app}\xyntate.exe
UninstallDisplayName=xyntate
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
VersionInfoVersion={#MyVersion}.0
VersionInfoProductName=xyntate
VersionInfoCompany=xyntate
VersionInfoDescription=xyntate setup

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Run xyntate in the background when Windows starts"; GroupDescription: "Startup:"; Flags: checkedonce
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "{#Stage}\xyntate.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\config.example.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\scripts\start-hidden.vbs"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\xyntate"; Filename: "{app}\xyntate.exe"
Name: "{group}\xyntate folder"; Filename: "{app}"
Name: "{group}\Uninstall xyntate"; Filename: "{uninstallexe}"
Name: "{userdesktop}\xyntate"; Filename: "{app}\xyntate.exe"; Tasks: desktopicon
; The window brings the proxy up itself when nothing is serving yet, so autostart stays headless.
Name: "{userstartup}\xyntate"; Filename: "{app}\start-hidden.vbs"; Tasks: autostart

[Run]
Filename: "{app}\xyntate.exe"; Description: "Open xyntate"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM xyntate.exe"; Flags: runhidden; RunOnceId: "stopxyntate"

[UninstallDelete]
Type: files; Name: "{app}\xyntate.log"
Type: files; Name: "{app}\usage.json"
Type: files; Name: "{app}\burned.json"
Type: files; Name: "{app}\config.json"
Type: files; Name: "{app}\config.json.broken"
Type: files; Name: "{app}\xyntate.old.exe"
Type: files; Name: "{app}\xyntate.new.exe"

[Code]
{ The proxy holds its own exe open while it runs, and the window app has no visible main
  window for the Restart Manager to find, so an upgrade over a running copy ended in
  "file in use". Stop it here instead. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM xyntate.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Result := '';
end;
