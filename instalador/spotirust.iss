; Instalador do SpotiRust, para o Inno Setup 6. Instala só para a pessoa, sem pedir administrador.
;   iscc /DVersao=0.5.0 instalador\spotirust.iss
#ifndef Versao
  #error Informe a versao com /DVersao=x.y.z
#endif

[Setup]
AppId={{7B1E6B0C-5E0E-4B0B-9C57-3A7D1F2C8E41}
AppName=SpotiRust
AppVersion={#Versao}
AppPublisher=zmalux
AppPublisherURL=https://github.com/zmalux/SpotiRust
AppSupportURL=https://github.com/zmalux/SpotiRust/issues
VersionInfoVersion={#Versao}
DefaultDirName={localappdata}\Programs\SpotiRust
DisableDirPage=auto
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
; O app cria este mutex, então o instalador pede para fechar antes de trocar o arquivo.
AppMutex=SpotiRust-aberto
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\SpotiRust.exe
LicenseFile=..\LICENSE
OutputDir=..\target\instalador
OutputBaseFilename=SpotiRust-instalador
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "pt"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
pt.Inicio=Abrir junto com o Windows, minimizado
en.Inicio=Open with Windows, minimized

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "inicio"; Description: "{cm:Inicio}"; Flags: unchecked

[Files]
Source: "..\target\release\spotirust.exe"; DestDir: "{app}"; DestName: "SpotiRust.exe"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\NOTICE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\SpotiRust"; Filename: "{app}\SpotiRust.exe"
Name: "{autodesktop}\SpotiRust"; Filename: "{app}\SpotiRust.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "SpotiRust"; ValueData: """{app}\SpotiRust.exe"" --minimizado"; Tasks: inicio
; Também some se a opção tiver sido ligada dentro do app.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "SpotiRust"; Flags: uninsdeletevalue dontcreatekey

[Run]
Filename: "{app}\SpotiRust.exe"; Description: "{cm:LaunchProgram,SpotiRust}"; Flags: nowait postinstall skipifsilent
