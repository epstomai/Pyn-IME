@echo off
rem Pyn installer: double-click to install. Extra arguments go to install.ps1 (e.g. install.cmd -DryRun).
if not exist "%~dp0install.ps1" goto :missing
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1" %*
rem Exit code 1 means PowerShell could not run the script at all (e.g. blocked by policy): keep the window open.
if %errorlevel% equ 1 pause
exit /b %errorlevel%

:missing
chcp 65001 >nul
echo 找不到 install.ps1：请先把压缩包完整解压到一个文件夹，再双击里面的 install.cmd。
pause
exit /b 1
