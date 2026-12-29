; DryPath Audio — Windows 64-bit Installer (Inno Setup 6)
; Compiles with: iscc /DMyAppVersion=0.1.0 installer\DryPathAudio.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
#endif

#define MyAppName "DryPath Audio"
#define MyAppPublisher "DryPath Audio"
#define MyAppURL "https://benfourie.com/drypath"
#define MyRepoURL "https://github.com/benfo/drypath"
#define MyPanelExeName "DryPathPanel.exe"
#define MyDriverDllName "DryPath.dll"

[Setup]
AppId={{0E036023-DF4F-4D87-B03C-5793D79544CB}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyRepoURL}/issues
AppUpdatesURL={#MyRepoURL}/releases
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
LicenseFile=..\LICENSE
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=DryPathAudio-{#MyAppVersion}-Setup
SetupIconFile=..\crates\panel\assets\DryPathPanel.ico
UninstallDisplayIcon={app}\{#MyPanelExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; Self-registering 64-bit COM ASIO driver DLL (calls DllRegisterServer on install and DllUnregisterServer on uninstall).
Source: "..\target\release\{#MyDriverDllName}"; DestDir: "{app}"; Flags: ignoreversion regserver 64bit
Source: "..\target\release\{#MyPanelExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName} Control Panel"; Filename: "{app}\{#MyPanelExeName}"
Name: "{group}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName} Control Panel"; Filename: "{app}\{#MyPanelExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyPanelExeName}"; Description: "Launch {#MyAppName} Control Panel"; Flags: nowait postinstall skipifsilent
