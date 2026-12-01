@echo off
rem xyntate - open the window (live usage, per-ip burn, Rotate IP).
cd /d "%~dp0.."
if exist "xyntate.exe" (
xyntate.exe
) else (
echo xyntate.exe not found - build it with scripts\build.bat
pause
)
