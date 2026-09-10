@echo off
setlocal
cd /d "%~dp0"

echo [*] Building MX DPI Manager for Windows...

where gcc >nul 2>nul
if %ERRORLEVEL% equ 0 (
    echo [*] Found GCC, compiling with MinGW...
    gcc -O2 -mwindows launcher_win.c -o "MX DPI Manager.exe" -luser32 -lshell32
    if %ERRORLEVEL% equ 0 (
        echo [OK] Successfully built "MX DPI Manager.exe"!
        goto end
    )
)

where cl >nul 2>nul
if %ERRORLEVEL% equ 0 (
    echo [*] Found MSVC cl.exe, compiling...
    cl /O2 /nologo launcher_win.c /link /subsystem:windows user32.lib shell32.lib /out:"MX DPI Manager.exe"
    if %ERRORLEVEL% equ 0 (
        echo [OK] Successfully built "MX DPI Manager.exe"!
        goto end
    )
)

echo [!] Neither gcc (MinGW) nor cl (MSVC) found in PATH.
echo     You can still run the app directly using MX_DPI.bat or 'pythonw gui.py'.

:end
