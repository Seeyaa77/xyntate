@echo off
rem xyntate - local build. Produces ..\xyntate.exe next to config.json.
rem WHY: rusqlite uses bundled sqlite, which needs a C compiler -> mingw gcc on PATH.
set PATH=C:\Users\fakeg\AppData\Local\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin;%PATH%
cd /d "%~dp0..\crate"
cargo build --release || goto :eof
copy /y "target\release\xyntate.exe" "..\xyntate.exe" >nul
echo built: %~dp0..\xyntate.exe
