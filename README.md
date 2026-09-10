# MX Vertical & MX Series - Lightweight DPI Manager

A lightweight, open-source, zero-bloat utility replacing **Logi Options / Logi Options+** for the **Logitech MX Vertical** (and other MX-series mice). Works on **macOS**, **Windows 10 & 11**, and **Linux**.

---

## Why Replace Logi Options+?

1. **No On-Board Memory (EEPROM):**
   Unlike Logitech G-series gaming mice, office productivity mice (MX Vertical, MX Master, MX Anywhere) **do not save custom DPI in persistent onboard EEPROM memory**.
   Every time the mouse wakes from sleep, powers on, or reconnects via Bluetooth / Unifying / Bolt receiver, the hardware firmware reverts to its default speed (typically 1000 DPI).

2. **Logi Options+ Resource Bloat:**
   To retain your chosen DPI, official Logitech software spawns 4–6 background processes (`logioptionsplus_agent`, updater, analytics, crashpad):
   - Consumes **500 MB – 1 GB of RAM**,
   - Runs constantly in the background,
   - Transmits telemetry and can introduce cursor micro-stutters.

---

## The Solution: Direct HID++ 2.0 Control

This utility communicates directly with the mouse sensor via the **Logitech HID++ 2.0 protocol** (features `0x2201 ADJUSTABLE_DPI`, `0x1B04 REPROG_CONTROLS_V4`, and `0x1000 BATTERY_STATUS`).

- **Ultra-lightweight:** ~50 MB RAM (instead of 500–1000 MB).
- **CPU footprint:** 0.00% idle.
- **Zero telemetry, zero cloud, zero accounts required.**
- **Connection support:** Bluetooth, Unifying Receiver, Logi Bolt, and USB-C wired.
- **Cross-platform OS support:**
  - **macOS:** Native Menu Bar (Status Bar) widget & standalone `.app` bundle.
  - **Windows 10 / 11:** Native Taskbar Notification Area (System Tray) icon & Registry autostart.
  - **Linux:** CLI daemon & `systemd` user service.

---

## Key Features

- 🎯 **Preset Cycling via Top Hardware Button:**
  Diverts hardware controls (`0x00FD` and `0x00D7`) from the hardcoded 800/1000 DPI firmware toggle, enabling the physical top button to cycle seamlessly through your own custom presets (e.g., `1000 -> 1400 -> 1800 -> 2400 DPI`).
- 📌 **Native System Tray / Menu Bar Widget:**
  - **macOS:** Live indicator in the top menu bar (`🖱️ 1400`) with quick preset menu.
  - **Windows:** Native Notification Area (Tray) icon next to the clock with right-click menu, checkmarked presets, and tooltip status.
  - Closing the main window with `X` minimizes the app to the tray instead of quitting.
- 🔔 **OS Notifications & Audio Feedback:**
  Native desktop notifications and audio feedback ("Tink" on macOS, native chime on Windows) whenever DPI changes.
- 🛡️ **macOS TCC Permission Isolation (`MX DPI Manager.app`):**
  Includes a compiled Mach-O launcher signed with bundle ID `com.local.mxdpi`. Grants *Input Monitoring* permissions strictly to **MX DPI Manager**, without exposing generic access to Python 3.x.
- 🔋 **Accurate Battery & Charging Status:**
  Direct HID++ battery status reporting, including live charging state detection (`⚡ Charging`).
- ⚡ **Wake-from-Sleep Auto-Restoration:**
  Runs silently as a background daemon (via macOS `LaunchAgent`, Windows `Registry Startup`, or Linux `systemd`), instantly restoring your preferred DPI upon mouse reconnection or wake-from-sleep.

---

## Quick Start

> **Note:** Before running, close or disable **Logi Options+** so it does not conflict with HID++ device access.

### 1. Requirements & Installation

```bash
cd /path/to/logitech
pip3 install -r requirements.txt
```

*(Only requires the official `hidapi` library. Windows System Tray, audio, and registry features use built-in standard library modules with **zero extra dependencies**).*

---

### 2. Launching the GUI

#### On Windows:
- **Batch Launcher (Zero Console Window):**
  Double-click **`MX_DPI.bat`**.
- **Native Executable:**
  Compile with `build_windows.bat` and run **`MX DPI Manager.exe`**.
- **Command Line:**
  ```cmd
  pythonw gui.py
  ```

#### On macOS:
- **Native macOS Bundle (Recommended):**
  Double-click **`MX DPI Manager.app`** in Finder (or drag it into `/Applications`).
- **Finder Script:**
  Double-click **`MX_DPI.command`**.
- **Terminal:**
  ```bash
  python3 gui.py
  ```

#### On Linux:
```bash
python3 gui.py
```

---

### 3. macOS Input Monitoring Permissions (macOS Only)

When prompted on macOS:
1. Open **System Settings** $\rightarrow$ **Privacy & Security** $\rightarrow$ **Input Monitoring**.
2. Enable the switch next to **MX DPI Manager**.
3. (Optional) Revoke any generic **Python 3.x** entries.

*(Windows does not require special permissions; Logitech HID++ vendor collections are accessible directly by standard user accounts).*

---

### 4. Top Button DPI Preset Cycling

The physical button on the crest of the MX Vertical mouse cycles between your favorite presets on the fly:

1. Default presets: `1000, 1400, 1800, 2400` DPI (customizable in the GUI or via `~/.config/mxdpi/config.json`).
2. Each button press:
   - Immediately sets the mouse sensor to the next preset in your list.
   - Plays a subtle audio chime and displays a desktop notification (e.g., *"MX Vertical: 1400 DPI"*).
3. Works both when the GUI window is open and when running quietly in the tray / background.

---

### 5. CLI Usage

#### Check Device Status
```bash
python3 mx_dpi.py status
```
**Example Output:**
```text
Scanning for Logitech HID++ devices...

Found 1 device(s):

[1] MX Vertical Advanced Ergonomic Mouse
    Connection  : via Unifying Receiver (Device Index: 0x01)
    Battery     : 85% (Discharging)
    Current DPI : 1400 DPI
    Default DPI : 1000 DPI
    Supported   : 400 - 4000 DPI (steps of 50)
```

#### Set DPI Directly
```bash
python3 mx_dpi.py set 1400
```
*(Accepts values from 400 to 4000 in steps of 50 DPI).*

#### Run as Terminal Daemon
```bash
python3 mx_dpi.py daemon
```

---

### 6. Background Service (1-Click Auto-Start)

To have your DPI automatically maintained across reboots, sleep/wake cycles, and reconnections:

#### On Windows (Registry Startup)
Toggle with one click in the GUI, or run:
```cmd
python mx_dpi.py install
```
- Registers `MX_DPI_Daemon` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
- Automatically starts silently via `pythonw.exe` on user login (no console window).
- To uninstall: `python mx_dpi.py uninstall`.

#### On macOS (LaunchAgent)
Toggle with one click in the GUI, or run:
```bash
python3 mx_dpi.py install
```
- Installs `~/Library/LaunchAgents/com.logitech.mxdpi.plist`.
- Automatically starts on user login (<50 MB RAM, 0% CPU).
- To uninstall: `python3 mx_dpi.py uninstall`.

#### On Linux (systemd user unit)
```bash
python3 mx_dpi.py install
# To uninstall:
python3 mx_dpi.py uninstall
```

---

### 7. Configuration File

Settings are stored in `~/.config/mxdpi/config.json`:

```json
{
  "target_dpi": 1400,
  "auto_restore": true,
  "check_interval": 3,
  "notify": true,
  "presets": [1000, 1400, 1800, 2400]
}
```

---

### 8. Building Native Launchers from Source

#### Windows Executable (`MX DPI Manager.exe`)
Run the included build batch script:
```cmd
build_windows.bat
```
*(Detects either MinGW GCC or MSVC `cl.exe` and compiles `launcher_win.c` into a native Win32 executable).*

#### macOS Bundle (`MX DPI Manager.app`)
Run the included macOS build script:
```bash
chmod +x build_app.sh
./build_app.sh
```

---

### 9. Related Projects

If you need advanced gesture mapping or full side-button remapping beyond DPI control, check out [OpenLogi](https://github.com/AprilNEA/OpenLogi) (an open-source project written in Rust).

---

## License

MIT License
