@echo off
rem Runs ci/ffmpeg/build.sh in MSYS2's bash inside Visual Studio's x64 build
rem environment, passing its arguments on.
rem Usage: ci\ffmpeg\msvc-env.bat [--offline] [--work DIR] [--out DIR] [--jobs N]
rem MSYS2 is looked for in C:\msys64 unless MSYS2_ROOT names another folder.
setlocal

set "VSINSTALLER=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer"
set "VSWHERE=%VSINSTALLER%\vswhere.exe"
if not exist "%VSWHERE%" (
  echo vswhere.exe is missing: install Visual Studio with the C++ desktop tools 1>&2
  exit /b 1
)
set "VSDIR="
for /f "usebackq delims=" %%i in (`"%VSWHERE%" -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath`) do set "VSDIR=%%i"
if not defined VSDIR (
  echo No Visual Studio has the x64 C++ tools 1>&2
  exit /b 1
)
rem vcvars64.bat finds MSBuild through vswhere.exe on PATH
set "PATH=%VSINSTALLER%;%PATH%"
call "%VSDIR%\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1

if not defined MSYS2_ROOT set "MSYS2_ROOT=C:\msys64"
if not exist "%MSYS2_ROOT%\usr\bin\bash.exe" (
  echo MSYS2 is missing from %MSYS2_ROOT%: install it or set MSYS2_ROOT 1>&2
  exit /b 1
)

set "VSCMAKE=%VSDIR%\Common7\IDE\CommonExtensions\Microsoft\CMake"
rem MSYS2's tools first, then Visual Studio's CMake and Ninja, then MSYS2's
rem native nasm
set "PATH=%MSYS2_ROOT%\usr\bin;%VSCMAKE%\CMake\bin;%VSCMAKE%\Ninja;%MSYS2_ROOT%\mingw64\bin;%PATH%"

set "SCRIPT=%~dp0build.sh"
set "SCRIPT=%SCRIPT:\=/%"
rem bash runs without a login profile. MSYS2's logout script clears the
rem console when a login shell exits. That would erase the build's errors.
"%MSYS2_ROOT%\usr\bin\bash.exe" --noprofile --norc "%SCRIPT%" %*
exit /b %errorlevel%
