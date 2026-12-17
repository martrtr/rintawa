[Setup]
AppId=RintawaDev
AppName=Rintawa
AppVersion=dev.{#Build}
AppPublisher=Rintawa
AppPublisherURL=https://github.com/martrtr/rintawa
DefaultDirName={localappdata}\Programs\Rintawa
PrivilegesRequired=lowest
SetupArchitecture=x64
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
WizardStyle=modern dynamic
SetupIconFile=payload\rintawa.ico
UninstallDisplayIcon={app}\rintawa.ico
ChangesEnvironment=yes
CloseApplications=no
OutputDir=dist
OutputBaseFilename=RintawaSetup
Compression=lzma2
SolidCompression=yes

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"

[CustomMessages]
en.Kit=Get recommended extensions and Text Roleplay
ru.Kit=Получить рекомендованные расширения и Text Roleplay
en.Permissions=Includes the native browser component, local web server, credential management and signed online updates
ru.Permissions=Включает нативный компонент браузера, локальный веб-сервер, управление ключами и подписанные онлайн-обновления
en.Tools=Command line
ru.Tools=Командная строка
en.AddPath=Add Rintawa CLI to my PATH
ru.AddPath=Добавить Rintawa CLI в мой PATH
en.Conflict=Choose an empty installation folder separate from your Rintawa Home.
ru.Conflict=Выберите пустую папку для программы отдельно от Home Rintawa.
en.Busy=Close Rintawa and finish any pending updates first.
ru.Busy=Завершите обновления и закройте Rintawa.
en.Newer=The installed build is newer or could not be identified. Download the latest installer.
ru.Newer=Установлена более новая сборка или не удалось определить её версию. Скачайте последний установщик.
en.Profile=Could not initialize Rintawa Home in %1.
ru.Profile=Не удалось создать Home Rintawa в %1.

[Tasks]
Name: "recommended"; Description: "{cm:Kit}"; GroupDescription: "{cm:Permissions}"; Check: FreshHome
Name: "addpath"; Description: "{cm:AddPath}"; GroupDescription: "{cm:Tools}"; Flags: unchecked
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "payload\rintawa.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "payload\rintawa-launcher.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "payload\rintawa.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "payload\recommended\*"; DestDir: "{code:StagingDir}"; Flags: recursesubdirs uninsneveruninstall; Tasks: recommended; Check: FreshHome
Source: "payload\terminal\startup.json"; DestDir: "{code:StagingDir}"; Flags: uninsneveruninstall; Tasks: not recommended; Check: FreshHome

[Icons]
Name: "{userprograms}\Rintawa"; Filename: "{app}\rintawa-launcher.exe"; IconFilename: "{app}\rintawa.ico"
Name: "{userdesktop}\Rintawa"; Filename: "{app}\rintawa-launcher.exe"; IconFilename: "{app}\rintawa.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\rintawa-launcher.exe"; Description: "{cm:LaunchProgram,Rintawa}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{app}\.rintawa-update.lock"
Type: files; Name: "{app}\.rintawa-running.lock"

[Code]
const
  SetupKey = 'Software\Rintawa\SetupDev';

var
  ProfileDir, Stage: String;
  NeedsProfile: Boolean;
  Gate, Users: NativeInt;

function OpenLock(Name: String; Access, Share: Cardinal; Security: NativeUInt;
  Creation, Flags: Cardinal; Template: NativeInt): NativeInt;
  external 'CreateFileW@kernel32.dll stdcall';
function ReleaseLock(Handle: NativeInt): Boolean;
  external 'CloseHandle@kernel32.dll stdcall';

function EmptyFolder(const Path: String): Boolean;
var
  Entry: TFindRec;
begin
  Result := True;
  if FindFirst(AddBackslash(Path) + '*', Entry) then
  try
    repeat
      if (Entry.Name <> '.') and (Entry.Name <> '..') then begin
        Result := False;
        Exit;
      end;
    until not FindNext(Entry);
  finally
    FindClose(Entry);
  end;
end;

function InitializeSetup: Boolean;
begin
  ProfileDir := GetEnv('RINTAWA_HOME');
  if ProfileDir = '' then ProfileDir := ExpandConstant('{localappdata}\Rintawa');
  ProfileDir := RemoveBackslashUnlessRoot(ExpandFileName(ProfileDir));
  NeedsProfile := EmptyFolder(ProfileDir);
  Result := True;
end;

function FreshHome: Boolean;
begin
  Result := NeedsProfile;
end;

function StagingDir(Param: String): String;
begin
  Result := Stage;
end;

procedure Unlock;
begin
  if (Users <> 0) and (Users <> -1) then ReleaseLock(Users);
  if (Gate <> 0) and (Gate <> -1) then ReleaseLock(Gate);
  Gate := 0;
  Users := 0;
end;

function Reserve(const Dir: String): Boolean;
begin
  Result := False;
  Unlock;
  // Share delete so the uninstaller can retire the two lock files.
  Gate := OpenLock(Dir + '\.rintawa-update.lock', $C0000000, 4, 0, 4, 0, 0);
  if Gate = -1 then Exit;
  Users := OpenLock(Dir + '\.rintawa-running.lock', $C0000000, 4, 0, 4, 0, 0);
  Result := (Users <> -1) and not DirExists(Dir + '\.rintawa-pending');
  if not Result then Unlock;
end;

function InstalledBuild(const ProgramPath: String): Int64;
var
  Output: TExecOutput;
  Code, Start: Integer;
  Line: String;
begin
  Result := -1;
  if not ExecAndCaptureOutput(ProgramPath, '--build-info', '', SW_HIDE,
    ewWaitUntilTerminated, Code, Output) then Exit;
  if (Code <> 0) or Output.Error or (GetArrayLength(Output.StdOut) <> 1) then Exit;
  Line := Output.StdOut[0];
  Start := Pos('"build":', Line);
  if Start = 0 then Exit;
  Delete(Line, 1, Start + Length('"build":') - 1);
  Result := StrToInt64Def(Copy(Line, 1, Pos(',', Line) - 1), -1);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Dir, Previous: String;
  Current: Int64;
begin
  Dir := ExpandConstant('{app}');
  Result := CustomMessage('Conflict');
  if (Pos(';', Dir) <> 0) or
     (Pos(Lowercase(AddBackslash(Dir)), Lowercase(AddBackslash(ProfileDir))) = 1) or
     (Pos(Lowercase(AddBackslash(ProfileDir)), Lowercase(AddBackslash(Dir))) = 1) then Exit;
  RegQueryStringValue(HKCU, SetupKey, 'Directory', Previous);
  if (Previous <> '') and (CompareText(Previous, Dir) <> 0) then Exit;
  if not EmptyFolder(Dir) then begin
    if Previous = '' then Exit;
    Result := CustomMessage('Busy');
    if not Reserve(Dir) then Exit;
    Result := CustomMessage('Newer');
    Current := InstalledBuild(Dir + '\rintawa.exe');
    if (Current < 1) or (Current > {#Build}) or
       (Current <> InstalledBuild(Dir + '\rintawa-launcher.exe')) then Exit;
  end;
  if NeedsProfile and (Stage = '') then begin
    Result := FmtMessage(CustomMessage('Profile'), [ProfileDir]);
    if not ForceDirectories(ExtractFileDir(ProfileDir)) then Exit;
    Stage := ProfileDir + '.' + ExtractFileName(ExpandConstant('{tmp}'));
    if not CreateDir(Stage) then begin
      Stage := '';
      Exit;
    end;
  end;
  Result := '';
end;

procedure ConfigurePath(Enable: Boolean);
var
  Value, Directory, Owned, Entry, Updated: String;
  Cut: Integer;
begin
  Directory := ExpandConstant('{app}');
  RegQueryStringValue(HKCU, SetupKey, 'PathEntry', Owned);
  RegQueryStringValue(HKCU, 'Environment', 'Path', Value);
  if Enable then begin
    if Pos(';' + Lowercase(Directory) + ';', ';' + Lowercase(Value) + ';') > 0 then Exit;
    if (Value <> '') and (Copy(Value, Length(Value), 1) <> ';') then Value := Value + ';';
    if RegWriteExpandStringValue(HKCU, 'Environment', 'Path', Value + Directory) then
      RegWriteStringValue(HKCU, SetupKey, 'PathEntry', Directory);
  end else if CompareText(Owned, Directory) = 0 then begin
    Updated := '';
    repeat
      Cut := Pos(';', Value);
      if Cut = 0 then Cut := Length(Value) + 1;
      Entry := Copy(Value, 1, Cut - 1);
      Delete(Value, 1, Cut);
      if CompareText(Entry, Owned) <> 0 then Updated := Updated + Entry + ';';
    until Value = '';
    RegWriteExpandStringValue(HKCU, 'Environment', 'Path', Copy(Updated, 1, Length(Updated) - 1));
    RegDeleteValue(HKCU, SetupKey, 'PathEntry');
  end;
end;

procedure CurStepChanged(Step: TSetupStep);
begin
  if Step = ssPostInstall then begin
    if NeedsProfile then begin
      if DirExists(ProfileDir) then RemoveDir(ProfileDir);
      if not RenameFile(Stage, ProfileDir) then
        RaiseException(FmtMessage(CustomMessage('Profile'), [ProfileDir]));
      Stage := '';
    end;
    RegWriteStringValue(HKCU, SetupKey, 'Directory', ExpandConstant('{app}'));
    ConfigurePath(WizardIsTaskSelected('addpath'));
    Unlock;
  end;
end;

procedure DeinitializeSetup;
begin
  Unlock;
  if Stage <> '' then DelTree(Stage, True, True, True);
end;

function InitializeUninstall: Boolean;
begin
  Result := Reserve(ExpandConstant('{app}'));
  if not Result then SuppressibleMsgBox(CustomMessage('Busy'), mbError, MB_OK, IDOK);
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step = usUninstall then begin
    ConfigurePath(False);
    RegDeleteValue(HKCU, SetupKey, 'Directory');
    RegDeleteKeyIfEmpty(HKCU, SetupKey);
  end;
end;

procedure DeinitializeUninstall;
begin
  Unlock;
  if not FileExists(ExpandConstant('{app}\rintawa.exe')) then RemoveDir(ExpandConstant('{app}'));
end;
