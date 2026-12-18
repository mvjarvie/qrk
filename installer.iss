[Setup]
AppName=Qrk
AppVersion=0.1.0
AppPublisher=Qrk
DefaultDirName={autopf}\Qrk
PrivilegesRequired=lowest
DefaultGroupName=Qrk
SetupIconFile=assets\qrk.ico
UninstallDisplayIcon={app}\qrk.exe
OutputDir=dist
OutputBaseFilename=Qrk-Setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesInstallIn64BitMode=x64compatible
ChangesAssociations=yes

[Files]
Source: "target\release\qrk.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Qrk"; Filename: "{app}\qrk.exe"
Name: "{autodesktop}\Qrk"; Filename: "{app}\qrk.exe"; Tasks: desktop

[Tasks]
Name: desktop; Description: "Icono en el escritorio"

[Run]
Filename: "{app}\qrk.exe"; Description: "Abrir Qrk"; Flags: postinstall nowait skipifsilent

[Registry]
Root: HKCU; Subkey: "Software\Classes\QrkHTML"; ValueType: string; ValueData: "Qrk HTML Document"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\QrkHTML"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\QrkHTML\DefaultIcon"; ValueType: string; ValueData: """{app}\qrk.exe"",0"
Root: HKCU; Subkey: "Software\Classes\QrkHTML\shell\open\command"; ValueType: string; ValueData: """{app}\qrk.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk"; ValueType: string; ValueData: "Qrk"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\DefaultIcon"; ValueType: string; ValueData: """{app}\qrk.exe"",0"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\shell\open\command"; ValueType: string; ValueData: """{app}\qrk.exe"""
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Qrk"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Navegador web rápido y minimalista"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: """{app}\qrk.exe"",0"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\URLAssociations"; ValueType: string; ValueName: "http"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\URLAssociations"; ValueType: string; ValueName: "https"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations"; ValueType: string; ValueName: ".htm"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations"; ValueType: string; ValueName: ".html"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations"; ValueType: string; ValueName: ".shtml"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations"; ValueType: string; ValueName: ".xhtml"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations"; ValueType: string; ValueName: ".xht"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations"; ValueType: string; ValueName: ".webp"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\Clients\StartMenuInternet\Qrk\Capabilities\FileAssociations"; ValueType: string; ValueName: ".svg"; ValueData: "QrkHTML"
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "Qrk"; ValueData: "Software\Clients\StartMenuInternet\Qrk\Capabilities"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\qrk.exe"; ValueType: string; ValueData: "{app}\qrk.exe"; Flags: uninsdeletekey
