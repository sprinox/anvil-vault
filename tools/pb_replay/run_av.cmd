@echo off
setlocal DisableDelayedExpansion
"%~dp0runtime\python.exe" -B -X utf8 "%~dp0replay.py" --restore-sample --pb-baseline "%~dp0baseline" %*
set "rc=%errorlevel%"
if "%~1"=="" pause
exit /b %rc%
