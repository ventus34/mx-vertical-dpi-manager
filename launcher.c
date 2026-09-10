#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <mach-o/dyld.h>
#include <limits.h>
#include <libgen.h>
#include <stdio.h>

int main(int argc, char *argv[]) {
    char exe_path[PATH_MAX];
    uint32_t size = sizeof(exe_path);
    if (_NSGetExecutablePath(exe_path, &size) != 0) {
        return 1;
    }
    char dir[PATH_MAX];
    strncpy(dir, exe_path, sizeof(dir));
    char *macos_dir = dirname(dir);
    char *contents_dir = dirname(macos_dir);

    Py_Initialize();

    char pycode[PATH_MAX + 512];
    snprintf(pycode, sizeof(pycode),
        "import sys, os\n"
        "contents = '%s'\n"
        "res_dir = os.path.join(contents, 'Resources')\n"
        "if res_dir not in sys.path:\n"
        "    sys.path.insert(0, res_dir)\n"
        "os.chdir(res_dir)\n"
        "import gui\n"
        "gui.main()\n",
        contents_dir
    );

    int res = PyRun_SimpleString(pycode);
    Py_Finalize();
    return res;
}
