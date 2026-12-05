; ChatMux Windows installer (T-16). Built by .github/workflows/release.yml with
; Inno Setup 6. The app embeds the Go sidecar, so this installs a single exe.

#ifndef MyAppVersion
  #define MyAppVersion "0.0.0"
#endif
#ifndef SourceExe
  #define SourceExe "..\..\target\release\app-ui.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

[Setup]
AppId={{7B2F5C4E-9A31-4D2B-8F6E-3C1A9E7D2B40}
AppName=ChatMux
AppVersion={#MyAppVersion}
DefaultDirName={autopf}\ChatMux
DefaultGroupName=ChatMux
DisableProgramGroupPage=yes
OutputDir={#OutputDir}
OutputBaseFilename=ChatMux-{#MyAppVersion}-x64
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\app-ui.exe

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\ChatMux"; Filename: "{app}\app-ui.exe"
Name: "{autodesktop}\ChatMux"; Filename: "{app}\app-ui.exe"; Tasks: desktopicon

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Additional icons:"

[Run]
Filename: "{app}\app-ui.exe"; Description: "Launch ChatMux"; Flags: nowait postinstall skipifsilent
