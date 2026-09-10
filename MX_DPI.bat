@echo off
setlocal
cd /d "%~dp0"

where pythonw >nul 2>nul
if %ERRORLEVEL% equ 0 (
    start "" pythonw gui.py
) else (
    start "" python gui.py
)
