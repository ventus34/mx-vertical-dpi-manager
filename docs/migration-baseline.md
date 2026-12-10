# Migration Baseline (`ventus34/mx-vertical-dpi-manager`)

- **Upstream repository**: `https://github.com/ventus34/mx-vertical-dpi-manager`
- **Baseline commit**: `c3457697952be1127bf83b7c825b628dfb8ceefc` (`main`)
- **Migration branch**: `rust-migration`
- **Status**: Legacy Python/C files listed below have been removed from the repository post-migration; runtime migration for legacy config aliases and autostart entries remains supported in Rust.

## Inventory of Removed Python Baseline

| File | Role | Lines | Notes |
|---|---|---:|---|
| `mx_dpi.py` | HID++ 2.0 transport, feature discovery, DPI/battery/divert, CLI, daemon, config, autostart | ~900 | Reference baseline for CLI & protocol constants |
| `gui.py` | Tkinter GUI, `HIDController` worker thread, PyObjC macOS status bar, ctypes Win32 tray | ~1043 | Contains Polish UI labels; spawns a second daemon when autostart is enabled |
| `test_protocol.py` | Unit tests with `MockHIDHandle` | ~192 | Covers feature index cache, get/set DPI, divert, preset wrap |
| `launcher.c` / `build_app.sh` | Embedded Python macOS `.app` bundle (`com.local.mxdpi`) | — | Replaced by native Rust `.app` bundle in `packaging/macos/` |
| `launcher_win.c` / `build_windows.bat` | Win32 Python launcher | — | Replaced by native `mxdpi.exe` and `mxdpi-tray.exe` |
| `README.md` | User-facing documentation & claims | — | Claims (memory, compatibility, persistence) need physical verification |

## Protocol & Architecture Issues Identified in Baseline (Fixed in Rust)

1. **`0x1004` Unified Battery charging byte offset**: `mx_dpi.py` read `resp[5]` as charging status; in HID++ `0x1004` `get_status`, `resp[4]` is state of charge (`0..=100`), `resp[5]` is coarse level bitmask (`8`=Full, `4`=Good, `2`=Low, `1`=Critical), and `resp[6]` is charging status (`0`=Discharging, `1`=Charging, `2`=SlowCharging/AlmostFull, `3`=Full, `4`=Error).
2. **`0x1B04` `divertedButtonsEvent` (Event 0) payload**: `mx_dpi.py`/`gui.py` parsed `(cid, resp[6] & 0x01)`. Actual Event 0 payload `resp[4..12]` contains 4 big-endian `u16` currently pressed CIDs (zero-padded; all zeros on release). Rising-edge transitions must be tracked per device.
3. **`0x1B04` `setCidReporting` (Fn 3) `dvalid` bit**: `mx_dpi.py` sent `flags = 0x01` / `0x00`, omitting `dvalid` (`0x02`). HID++ `setCidReporting` requires `dvalid` (`0x03` to divert, `0x02` to undivert) plus `remap = 0x0000`, and controls must be verified `DIVERTABLE` (`0x0020`) before diverting.
4. **`0x2201` `getSensorDpiList` (Fn 1) payload offset**: `mx_dpi.py` parsed from `resp[4:]`, ignoring `resp[4] = sensorIdx`. DPI entries start at `resp[5..19]`, and `0xE000 | step` ranges must validate `step > 0`, valid preceding start DPI, `last > prev`, and bounded expansion.
5. **`0x2201` `setSensorDpi` verification**: `mx_dpi.py` returned `True` unconditionally after an ACK even if read-back disagreed. Rust distinguishes `Confirmed`, `UnverifiedAck`, and `Mismatch`.
6. **Request/event routing & errors**: `mx_dpi.py` dropped unsolicited packets arriving during `send_request()`, omitted `function_id` matching, ignored HID++ 2.0 `0xFF` error reports, used wall-clock timing, and silently truncated payloads `>16` bytes. Rust uses a central per-transport `TransportDispatcher`.
7. **Transport ownership & deduplication**: `mx_dpi.py` shared a raw handle across receiver slots (`gui.py` closed extra slots' handles, invalidating the active device) and deduplicated by `(product_id, device_index)`. Rust owns physical handles in `TransportPool` keyed by `TransportId` and models `LogicalDevice` separately.
8. **Wake/reset cycling & competing daemons**: `gui.py` polled DPI every 100 ms and cycled presets on any DPI mismatch (causing sleep/wake resets to advance presets), while `mx_dpi.py daemon` failed to rediscover devices if launched with none connected. Rust unifies tray, CLI, and daemon around one `HidWorker` state machine, single-instance lock, and local IPC.
