# Manual Hardware & Platform Verification Checklist

Automated mock tests verify packet encoding, request/event routing, discovery deduplication, config migration, preset cycling, state reconciliation, single-instance locking, and local IPC. Physical hardware behavior, OS permissions, and power-cycle persistence **must** be verified manually on real devices before archiving/removing the legacy Python reference files.

> **Prerequisite:** Quit **Logi Options / Logi Options+** before testing so it does not contend for HID++ vendor collections (also test the conflict case explicitly below).

---

## 1. Hardware Matrix

Record **Pass / Fail / Not Available**, OS version, firmware/connection type, and any observed quirks for each row.

| Scenario | Windows 10/11 | macOS (arm64 / x86_64) | Linux (X11 / Wayland) |
|---|---|---|---|
| MX Vertical — Bluetooth (`0xB020`) | [ ] | [ ] | [ ] |
| MX Vertical — USB-C wired (`0xC08A`) | [ ] | [ ] | [ ] |
| MX Vertical — Unifying Receiver (`0xC52B` / `0xC532`) | [ ] | [ ] | [ ] |
| Logi Bolt MX-series mouse (`0xC548`, if available) | [ ] | [ ] | [ ] |
| Startup with mouse OFF, then power ON & connect | [ ] | [ ] | [ ] |
| Mouse sleep/wake & host sleep/wake | [ ] | [ ] | [ ] |
| Top-button preset cycling & wraparound | [ ] | [ ] | [ ] |
| Battery % & charging / discharging status | [ ] | [ ] | [ ] |
| Clean quit restores native button behavior | [ ] | [ ] | [ ] |
| Autostart & tray/settings window lifecycle | [ ] | [ ] | [ ] |

---

## 2. Step-by-Step Verification Procedures

### A. Initial Discovery, Status & Permissions
1. **macOS TCC Input Monitoring**:
   - Build and launch `MX DPI Manager.app` (`./packaging/macos/build_app.sh`).
   - If prompted, enable **System Settings → Privacy & Security → Input Monitoring → MX DPI Manager**.
   - Verify whether ad-hoc signed rebuilds require re-toggling TCC permission (expected limitation compared to Developer ID signing + notarization).
2. **Linux `hidraw` / udev**:
   - Install `packaging/linux/99-logitech-mxdpi.rules` to `/etc/udev/rules.d/` and reload udev rules.
   - Verify `mxdpi status` runs as an unprivileged user without `sudo`.
3. **Device Query (`status`)**:
   - Run `mxdpi status` (and `mxdpi status --json`) across Bluetooth, USB wired, and Unifying receiver.
   - Verify reported device name, connection type, device index (`0xFF` or `0x00` direct; `0x01..0x06` receiver), current DPI, default DPI, supported DPI min/max/step, and battery %/charging status match actual hardware state.
   - Plug in USB-C charging cable while connected via Bluetooth/Unifying and verify charging state updates (`Charging` / `Slow Charging` / `Full`) rather than remaining stuck on `Discharging`.

### B. DPI Read/Set & Verification Policy
1. Run `mxdpi set 1600` (and confirm cursor sensitivity noticeably increases).
2. Run `mxdpi set 400` and `mxdpi set 4000` (or device min/max); verify cursor speed matches min/max.
3. Run `mxdpi set 99999` (or out-of-range DPI); verify exit code `2` and no sensor change.
4. Power-cycle the mouse (switch OFF for 5s, switch ON) without daemon/tray running; run `mxdpi status` to verify whether hardware resets to factory default (`1000` DPI) or persists across power cycles.

### C. Top Button Diversion & Preset Cycling
1. Start tray mode (`mxdpi tray` or `MX DPI Manager.app`) with presets `[1000, 1400, 1800, 2400]` and `Cycle with top button` enabled.
2. Press the physical top button once:
   - Verify DPI advances by **exactly one** preset (`1400 -> 1800`).
   - Verify desktop notification + subtle audio feedback play once.
3. Hold the top button down for 2 seconds, then release:
   - Verify only **one** preset step occurred (held repeats and release events do not trigger extra advances).
4. Rapidly press the top button multiple times through the end of the list (`2400 -> 1000`):
   - Verify smooth wraparound and tray title/checkmark updates.
5. Set a custom DPI via slider (e.g. `1500`, not in presets), then press the top button once:
   - Verify next preset is `1800` (next higher preset in list order).
6. Uncheck `Cycle with top button` or quit via `Quit MX DPI Manager`:
   - Verify the physical top button immediately reverts to its native firmware toggle (`800 / 1000 DPI`).

### D. Startup Without Device, Sleep/Wake & Reconnect
1. Turn mouse OFF (and unplug receiver if testing direct BT).
2. Launch `mxdpi tray` (or `mxdpi daemon`).
   - Verify tray icon remains visible (`--` on macOS) with ~0% idle CPU and no error crash.
3. Turn mouse ON:
   - Verify automatic discovery, restoration of persisted `current_dpi` (not advancing to the next preset!), and top-button diversion re-applied.
4. Put host (or mouse) to sleep for >2 minutes, wake it, and move the mouse:
   - Verify `desired_dpi` is restored within `check_interval` (default `3s`) **without** advancing presets and **without** firing spurious notifications.
5. Test receiver slot change / USB unplug & replug while tray is running:
   - Verify automatic recovery (`Reconnecting` → `Connected`) and no handle leaks.

### E. Tray-First UX, On-Demand Settings Window & Single Ownership
1. Verify launching `mxdpi` / `MX DPI Manager.app` opens **no window** on startup (menu-bar / tray icon only; no macOS Dock icon).
2. Open `Configure presets…` from the tray menu:
   - Verify settings window opens, displays device/battery/DPI accurately, slider snaps to step and applies on release, preset editing validates & persists to `~/.config/mxdpi/config.json`.
3. Close the settings window (`X` or `Close to tray`):
   - Verify the settings subprocess exits while the tray icon and HID engine remain active.
4. While tray is running, run `mxdpi status`, `mxdpi set 1800`, and `mxdpi reconnect` from a terminal:
   - Verify commands succeed via local IPC without opening competing HID handles, and tray reflects the new DPI.
5. Attempt to start a second `mxdpi daemon` while tray is running:
   - Verify exit code `1` with single-instance lock error.
6. **Windows Explorer restart test**:
   - Restart `explorer.exe` via Task Manager while `mxdpi-tray.exe` is running; verify tray icon reappears or check `tray-icon` behavior and menu checkmarks.
7. **Logi Options+ conflict test**:
   - Launch Logi Options+ alongside `mxdpi` and document observed behavior (e.g., whether HID++ writes fail/revert or button diversion is overridden).

### F. Autostart & Legacy Migration
1. Test `mxdpi install` and `mxdpi uninstall` (and tray `Launch at login` toggle) on each OS:
   - **macOS**: Verify `~/Library/LaunchAgents/com.local.mxdpi.plist` and clean login startup (if `~/Library/LaunchAgents/com.logitech.mxdpi.plist` exists, test `mxdpi install --migrate-legacy`).
   - **Windows**: Verify `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\MX_DPI_Manager` (and migration of legacy `MX_DPI_Daemon`).
   - **Linux**: Verify `~/.config/autostart/mxdpi.desktop` (tray) and `mxdpi install --headless` (`~/.config/systemd/user/mxdpi.service`).
2. Confirm interactive tray stays running cleanly when toggling autostart (installing/uninstalling does not kill the active GUI session).
