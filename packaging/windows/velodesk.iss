; VeloDesk Windows Click-to-Install Inno Setup Script
; Produces VeloDesk-Setup.exe with automatic LocalSystem Windows Service (lock-screen login!)

#define MyAppName "VeloDesk"
#ifndef MyAppVersion
  #define MyAppVersion "0.1.2"
#endif
#define MyAppPublisher "VeloDesk"
#define MyAppExeName "velodesk-app.exe"

[Setup]
AppId={{8D62A1C7-4A9E-4B18-A2C4-91F2E44B0101}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
PrivilegesRequired=admin
OutputDir=..\..\dist
OutputBaseFilename=VeloDesk-{#MyAppVersion}-Windows-Setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern

[Files]
Source: "..\..\target\release\velodesk-app.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\velodesk-host.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"

[Run]
; Automatically register LocalSystem background Windows Service for Winlogon lock-screen access!
Filename: "{app}\velodesk-host.exe"; Parameters: "install-service"; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyAppExeName}"; Description: "启动 {#MyAppName}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\velodesk-host.exe"; Parameters: "uninstall-service"; Flags: runhidden waituntilterminated
