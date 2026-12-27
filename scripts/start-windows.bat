@echo off
setlocal
rem Fast start for the Airlink node daemon on Windows.
rem Double-click this file, or run: start-windows.bat [dev] [airlinkd flags]
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0start-windows.ps1" %*
set "CODE=%ERRORLEVEL%"
if not "%CODE%"=="0" (
  echo.
  echo Airlinkd stopped with exit code %CODE%.
  pause
)
exit /b %CODE%
