@echo off
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0flash-g1.ps1" %*
exit /b %errorlevel%
