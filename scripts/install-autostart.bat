@echo off
rem xyntate - install the headless proxy into this user's login autostart folder.
set TARGET=%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\xyntate.vbs
copy /y "%~dp0start-hidden.vbs" "%TARGET%" >nul
echo installed: %TARGET%
pause
