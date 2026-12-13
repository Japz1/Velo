#define MyAppName "rust-win11-player"
#define MyAppVersion "0.1.0"
#define MyAppPublisher "rust-win11-player"
#define MyAppExeName "rust-win11-player.exe"
#define MyProgId "rust-win11-player.media"

[Setup]
AppId={{8D42E63F-64A9-4F08-B8A1-73E0511C9D21}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=rust-win11-player-setup-win64
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ChangesAssociations=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\dist\rust-win11-player\rust-win11-player.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\rust-win11-player\avcodec-62.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\rust-win11-player\avformat-62.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\rust-win11-player\avutil-60.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\rust-win11-player\swresample-6.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\rust-win11-player\swscale-9.dll"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
; 1. ProgID definition
Root: HKA; Subkey: "Software\Classes\{#MyProgId}"; ValueType: string; ValueName: ""; ValueData: "Media File ({#MyAppName})"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\{#MyProgId}"; ValueType: string; ValueName: "FriendlyTypeName"; ValueData: "Media File ({#MyAppName})"
Root: HKA; Subkey: "Software\Classes\{#MyProgId}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"",0"
Root: HKA; Subkey: "Software\Classes\{#MyProgId}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""

; 2. Application entry for "Open with" menu
Root: HKA; Subkey: "Software\Classes\Applications\{#MyAppExeName}"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "{#MyAppName}"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\Applications\{#MyAppExeName}\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"",0"
Root: HKA; Subkey: "Software\Classes\Applications\{#MyAppExeName}\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""

#sub RegisterExt
  Root: HKA; Subkey: "Software\Classes\Applications\{#MyAppExeName}\SupportedTypes"; ValueType: string; ValueName: "{#Ext}"; ValueData: ""
  Root: HKA; Subkey: "Software\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: "{#Ext}"; ValueData: "{#MyProgId}"
  Root: HKA; Subkey: "Software\Classes\{#Ext}\OpenWithProgids"; ValueType: string; ValueName: "{#MyProgId}"; ValueData: ""; Flags: uninsdeletevalue
#endsub

; 3. Capabilities & Windows 11 Default Apps registration
Root: HKA; Subkey: "Software\{#MyAppName}"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\{#MyAppName}\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "{#MyAppName}"
Root: HKA; Subkey: "Software\{#MyAppName}\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Windows 11 High-Performance Video Player"
Root: HKA; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "{#MyAppName}"; ValueData: "Software\{#MyAppName}\Capabilities"; Flags: uninsdeletevalue

#define Ext ".mkv"
#emit RegisterExt
#define Ext ".mp4"
#emit RegisterExt
#define Ext ".m4v"
#emit RegisterExt
#define Ext ".avi"
#emit RegisterExt
#define Ext ".mov"
#emit RegisterExt
#define Ext ".webm"
#emit RegisterExt
#define Ext ".flv"
#emit RegisterExt
#define Ext ".ts"
#emit RegisterExt
#define Ext ".m2ts"
#emit RegisterExt
#define Ext ".mts"
#emit RegisterExt
#define Ext ".wmv"
#emit RegisterExt
#define Ext ".mpg"
#emit RegisterExt
#define Ext ".mpeg"
#emit RegisterExt
#define Ext ".3gp"
#emit RegisterExt
#define Ext ".ogv"
#emit RegisterExt
#define Ext ".mp3"
#emit RegisterExt
#define Ext ".flac"
#emit RegisterExt
#define Ext ".wav"
#emit RegisterExt
#define Ext ".m4a"
#emit RegisterExt
#define Ext ".aac"
#emit RegisterExt
#define Ext ".ogg"
#emit RegisterExt
#define Ext ".opus"
#emit RegisterExt
#define Ext ".ac3"
#emit RegisterExt
#define Ext ".dts"
#emit RegisterExt
#define Ext ".mka"
#emit RegisterExt

[Run]
Filename: "ms-settings:defaultapps"; Description: "Open Windows Default Apps settings to set {#MyAppName} as default"; Flags: postinstall shellexec skipifsilent unchecked
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent
