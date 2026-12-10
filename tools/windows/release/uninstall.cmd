@echo off
rem Pyn uninstaller. Extra arguments go to uninstall.ps1 (e.g. uninstall.cmd -RemoveUserData).
if not exist "%~dp0uninstall.ps1" goto :missing
rem Keep this on one line: uninstall.ps1 deletes this file, and cmd re-reads the file for every new line.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0uninstall.ps1" %* & (if errorlevel 1 if not errorlevel 2 pause) & exit /b

:missing
chcp 65001 >nul
echo 找不到 uninstall.ps1：请在 Pyn 的安装目录或完整解压的安装包里运行 uninstall.cmd。
pause
exit /b 1
