@echo off
rem Install pcms and pcms-gui from the latest GitHub release into the
rem user's own directory (no administrator rights, no system changes).
rem
rem Overrides:
rem   PCMS_INSTALL_DIR   install directory (default: %LOCALAPPDATA%\pcms\bin)
rem   PCMS_VERSION       release version to install (default: latest)
setlocal

if /i not "%PROCESSOR_ARCHITECTURE%"=="AMD64" (
    echo error: only Windows x86_64 release builds are published 1>&2
    exit /b 1
)

if not defined PCMS_INSTALL_DIR set "PCMS_INSTALL_DIR=%LOCALAPPDATA%\pcms\bin"
if not defined PCMS_VERSION set "PCMS_VERSION=latest"

powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$ErrorActionPreference = 'Stop';" ^
  "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12;" ^
  "$repo = 'mhs003/pcms';" ^
  "$installDir = $env:PCMS_INSTALL_DIR;" ^
  "$version = $env:PCMS_VERSION;" ^
  "if ($version -eq 'latest') { $base = \"https://github.com/$repo/releases/latest/download\" } else { $base = \"https://github.com/$repo/releases/download/v\" + $version.TrimStart('v') };" ^
  "$tmp = Join-Path ([IO.Path]::GetTempPath()) ('pcms-install-' + [Guid]::NewGuid().ToString('N'));" ^
  "New-Item -ItemType Directory -Force -Path $tmp | Out-Null;" ^
  "New-Item -ItemType Directory -Force -Path $installDir | Out-Null;" ^
  "try {" ^
  "  foreach ($name in @('pcms', 'pcms-gui')) {" ^
  "    $asset = \"$name-windows-x86_64.exe\";" ^
  "    Write-Host \"Downloading $asset ($version)...\";" ^
  "    Invoke-WebRequest -Uri \"$base/$asset\" -OutFile (Join-Path $tmp $asset);" ^
  "    Invoke-WebRequest -Uri \"$base/$asset.sha256\" -OutFile (Join-Path $tmp \"$asset.sha256\");" ^
  "    $expected = ((Get-Content (Join-Path $tmp \"$asset.sha256\") -Raw).Trim() -split '\s+')[0].ToLowerInvariant();" ^
  "    $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $tmp $asset)).Hash.ToLowerInvariant();" ^
  "    if ($expected -ne $actual) { throw \"checksum mismatch for $asset\" };" ^
  "    Move-Item -Force (Join-Path $tmp $asset) (Join-Path $installDir \"$name.exe\");" ^
  "    Write-Host \"Installed $(Join-Path $installDir \"$name.exe\")\";" ^
  "  }" ^
  "} finally {" ^
  "  Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue;" ^
  "}" ^
  "$userPath = [Environment]::GetEnvironmentVariable('Path', 'User');" ^
  "if (($userPath -split ';') -notcontains $installDir) {" ^
  "  $newPath = if ($userPath) { \"$userPath;$installDir\" } else { $installDir };" ^
  "  [Environment]::SetEnvironmentVariable('Path', $newPath, 'User');" ^
  "  Write-Host \"Added $installDir to your user PATH (open a new terminal to use it).\";" ^
  "}" ^
  "try {" ^
  "  $startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs';" ^
  "  New-Item -ItemType Directory -Force -Path $startMenu | Out-Null;" ^
  "  $shortcutPath = Join-Path $startMenu 'Power Control Manager.lnk';" ^
  "  $shell = New-Object -ComObject WScript.Shell;" ^
  "  $shortcut = $shell.CreateShortcut($shortcutPath);" ^
  "  $shortcut.TargetPath = Join-Path $installDir 'pcms-gui.exe';" ^
  "  $shortcut.WorkingDirectory = $installDir;" ^
  "  $shortcut.Description = 'Power Control Manager';" ^
  "  $shortcut.Save();" ^
  "  Write-Host \"Installed Start Menu shortcut $shortcutPath\";" ^
  "} catch {" ^
  "  Write-Warning \"Could not create Start Menu shortcut: $($_.Exception.Message)\";" ^
  "}" ^
  "& (Join-Path $installDir 'pcms.exe') --version;"

if errorlevel 1 (
    echo error: installation failed 1>&2
    exit /b 1
)

endlocal
