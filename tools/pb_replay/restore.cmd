@echo off
setlocal DisableDelayedExpansion
"%~dp0runtime\python.exe" -B -X utf8 "%~dp0restore_bench.py" %*
set "rc=%errorlevel%"
if "%~1"=="" pause
exit /b %rc%
