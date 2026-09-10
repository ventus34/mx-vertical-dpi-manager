#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <shellapi.h>

int WINAPI WinMain(HINSTANCE hInstance, HINSTANCE hPrevInstance, LPSTR lpCmdLine, int nCmdShow) {
    // Attempt to launch pythonw.exe gui.py silently without a console window
    HINSTANCE res = ShellExecuteA(NULL, "open", "pythonw.exe", "gui.py", NULL, SW_HIDE);
    if ((INT_PTR)res <= 32) {
        // Fallback to python.exe if pythonw.exe is not in PATH
        res = ShellExecuteA(NULL, "open", "python.exe", "gui.py", NULL, SW_NORMAL);
        if ((INT_PTR)res <= 32) {
            MessageBoxA(NULL,
                "Failed to launch Python.\nPlease make sure Python 3 is installed and added to your PATH.",
                "MX DPI Manager",
                MB_ICONERROR | MB_OK);
            return 1;
        }
    }
    return 0;
}
