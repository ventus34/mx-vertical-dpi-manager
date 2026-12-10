# MX DPI Manager

A lightweight, tray-first, cross-platform Rust utility for managing DPI and top-button preset cycling on the **Logitech MX Vertical** and compatible HID++ 2.0 MX-series mice — without Logi Options+ background bloat.

> **Migration Status:** The core Rust implementation is complete and verified against mock HID++ transports, IPC/lock integration tests, and local macOS arm64 builds. Physical hardware verification across Bluetooth / USB / Unifying / Bolt is still pending (no MX DPI mouse was attached during development). Legacy Python reference files (`mx_dpi.py`, `gui.py`, `test_protocol.py`, `launcher*.c`) remain in the repository until physical hardware parity is signed off. See [docs/migration-baseline.md](docs/migration-baseline.md) and [docs/MANUAL_TEST_CHECKLIST.md](docs/MANUAL_TEST_CHECKLIST.md).

---

## Architecture & Key Improvements

- **Tray-first, zero-window startup:** Launches straight into the macOS menu bar (live DPI text + template icon), Windows notification area, or Linux StatusNotifierItem tray (`ksni`).
- **On-demand settings window:** Clicking **Configure presets…** spawns a separate `eframe` (`egui`) subprocess over local IPC; closing it exits the subprocess and releases UI/GPU memory while the tray engine stays running.
- **Single HID owner & shared engine:** One `HidWorker` owns `HidApi` and physical transport handles (`TransportPool` keyed by path/identity, supporting multiple logical devices on one receiver). CLI commands (`status`, `set`, `reconnect`) talk to the running engine over local IPC (Unix domain socket / Windows named pipe) instead of opening competing HID handles.
- **Central HID++ 2.0 request/event dispatcher:** Correlates `(device_index, feature_index, function_id, software_id)`, handles HID++ 2.0 (`0xFF`) and 1.0 (`0x8F`) error reports, and queues unsolicited button/battery notifications arriving mid-request instead of dropping them.
- **Honest DPI & wake-reset handling:** Separates desired DPI from observed sensor DPI (`Confirmed`, `UnverifiedAck`, `Mismatch`). Reconciliation after mouse/host sleep restores `desired_dpi` without advancing presets or firing spurious notifications.
- **Optional headless build:** Compiling with `--no-default-features` strips all tray/GUI dependencies (`winit`, `tray-icon`, `eframe`) for headless Linux servers or `systemd --user` daemons.

---

## Building & Packaging

### Prerequisites
- **Rust toolchain** (`1.95+` for full GUI/tray features; `rustup` recommended)
- **macOS:** Xcode Command Line Tools (`hidapi` builds statically/natively against IOKit/AppKit)
- **Linux:** `pkg-config libudev-dev libusb-1.0-0-dev` (plus `libxkbcommon-dev libwayland-dev libgl-dev` for full tray/settings builds)
- **Windows:** MSVC build tools (no external C library install required)

### Build Commands

```sh
# Full build (tray + on-demand settings UI + CLI/daemon)
cargo build --release

# Headless-only build (no GUI/tray/windowing crates; CLI + daemon + IPC only)
cargo build --release --no-default-features
```

### Platform Packaging

- **macOS (`MX DPI Manager.app`):**
  ```sh
  ./packaging/macos/build_app.sh
  ```
  Produces an ad-hoc signed agent bundle (`CFBundleIdentifier = com.local.mxdpi`, `LSUIElement = true`) using `target/release/mxdpi`.
- **Windows:**
  ```powershell
  .\packaging\windows\package.ps1
  ```
  Stages `mxdpi.exe` (CLI/daemon), `mxdpi-tray.exe` (GUI subsystem binary with no console flash), `README.md`, and `SHA256SUMS.txt`.
- **Linux:**
  Copy `target/release/mxdpi` into `/usr/local/bin/` and install the udev rule for unprivileged `hidraw` access:
  ```sh
  sudo cp packaging/linux/99-logitech-mxdpi.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules && sudo udevadm trigger
  ```

---

## Permissions & Platform Notes

- **macOS (TCC Input Monitoring):** Opening raw Logitech HID interfaces requires **System Settings → Privacy & Security → Input Monitoring** permission for **MX DPI Manager** (or your terminal when testing CLI commands). Note that ad-hoc signing (`codesign -s -`) ties TCC trust to the local build's CDHash; unlike Developer ID signing + notarization, rebuilding the `.app` may require re-approving TCC permission.
- **Linux (`hidraw` & tray host):** Requires udev `uaccess` (or `plugdev`) access to `/dev/hidraw*`. Tray mode uses `tray-icon`'s `ksni` (D-Bus StatusNotifierItem) backend so GTK is not required; if your desktop lacks a StatusNotifier watcher, use `mxdpi daemon` (or build `--no-default-features`).
- **Windows:** Logitech HID++ vendor collections are accessible to standard user accounts without administrator rights. Use `mxdpi-tray.exe` for tray startup without a console window, and `mxdpi.exe` for terminal CLI commands.
- **Logi Options / Logi Options+:** Close Logi Options+ before running `mxdpi` to avoid concurrent HID++ writes and button-diversion conflicts.

---

## CLI Reference & Exit Codes

Running `mxdpi` with no subcommand starts tray mode (equivalent to `mxdpi tray`).

| Command | Description |
|---|---|
| `mxdpi` / `mxdpi tray` | Start tray-first mode (single-instance; if already running, opens settings window via IPC) |
| `mxdpi gui` / `mxdpi settings` | Open the settings window (starts tray mode if not already running) |
| `mxdpi status [--json]` | Query connected device, battery, and DPI (via IPC if running, else one-shot lock) |
| `mxdpi set <DPI> [--no-persist]` | Set DPI directly (`--no-persist` skips saving `current_dpi` to `config.json`) |
| `mxdpi daemon [--dpi N] [--presets CSV] [--no-button] [--interval SECS]` | Run headless background daemon + local IPC server |
| `mxdpi reconnect` | Trigger immediate device rediscovery on the running engine |
| `mxdpi install [--headless] [--dpi N] [--migrate-legacy]` | Install user-scoped autostart (`--migrate-legacy` removes old Python startup entries) |
| `mxdpi uninstall [--include-legacy]` | Remove user-scoped autostart entry |
| `mxdpi diagnostics [--json]` | Print OS/arch, config status, lock/IPC state, autostart/legacy entries, and candidate HID interfaces |

### Exit Codes

- `0`: Operation succeeded (or DPI confirmed / unverified ACK accepted; `status` found a device)
- `1`: Operational failure (no device found, DPI read-back mismatch, another instance running, IPC/transport error)
- `2`: Invalid CLI input (e.g. out-of-range DPI or malformed preset CSV)

---

## Configuration (`~/.config/mxdpi/config.json`)

Default path is `~/.config/mxdpi/config.json` across macOS, Linux, and Windows (overridable with `MXDPI_CONFIG`, and runtime socket/lock directory overridable with `MXDPI_STATE_DIR`).

```json
{
  "schema_version": 1,
  "current_dpi": 1400,
  "presets": [1000, 1400, 1800, 2400],
  "top_button_cycle": true,
  "show_notifications": true,
  "auto_restore": true,
  "check_interval": 3
}
```

- **Backward compatibility:** Legacy Python/README aliases `target_dpi` (→ `current_dpi`) and `notify` (→ `show_notifications`) are honored when canonical keys are absent; canonical keys win if both exist. A `.legacy.bak` backup is written on first migration.
- **Safe failure handling:** Invalid JSON is backed up to `config.json.corrupt.<timestamp>.bak` and never silently overwritten on load.
- **Atomic writes:** Updates write to a temporary file (`0600` on Unix), `sync_all()`, and atomically rename, skipping disk writes when unchanged.

---

## Autostart & Migrating from Legacy Python Daemons

`mxdpi install` configures user-scoped startup without touching the currently running interactive session:

- **macOS:** `~/Library/LaunchAgents/com.local.mxdpi.plist` (detects legacy `com.logitech.mxdpi.plist`)
- **Windows:** `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\MX_DPI_Manager` (detects legacy `MX_DPI_Daemon`)
- **Linux:** `~/.config/autostart/mxdpi.desktop` for tray mode, or `~/.config/systemd/user/mxdpi.service` with `--headless` (detects legacy Python `mxdpi.service`)

If a legacy Python startup entry is detected, `mxdpi install` warns rather than silently deleting it; pass `--migrate-legacy` (or `mxdpi uninstall --include-legacy`) to cleanly remove the old Python daemon entry and avoid competing HID engines.

---

## Measured Local Benchmarks (macOS arm64)

Measured on **macOS (`Darwin 27.0.0`, `aarch64`)** using release binaries (`lto = "thin"`, `opt-level = "s"`, `strip = "symbols"`) in an isolated `MXDPI_STATE_DIR` with no Logitech DPI mouse connected (host had a Unifying Receiver `0xC52B` and Keyboard K380 `0xB342` present).

| Artifact / Mode | Binary Size | Idle CPU (after 5s) | Physical Footprint (`top -l 1` `MEM`) | `ps` RSS | Sampling Method |
|---|---:|---:|---:|---:|---|
| Headless `mxdpi` (`--no-default-features`) | `1,981,952 B` (~1.89 MiB) | `0.0%` | `3,104 KB` (~3.0 MiB) | `9,936 KB` (~9.7 MiB) | `stat -f`, `ps -o pid,rss,vsz,%cpu`, `top -l 1 -stats pid,mem,cpu` |
| Full `mxdpi` (`daemon` mode) | `6,888,416 B` (~6.57 MiB) | `0.0%` (`top`) / `0.4%` (`ps`) | `3,200 KB` (~3.1 MiB) | `10,448 KB` (~10.2 MiB) | Same as above |
| Full `mxdpi` (`tray` mode, settings closed) | `6,888,416 B` (`mxdpi-tray`: `6,475,680 B`) | `0.0%` | `13 MB` | `78,816 KB` (~77.0 MiB) | Same as above |
| Active on-demand `settings-window` | — | Not measured | Not measured | Not measured | Requires interactive GUI session test |

*Note on macOS `ps` RSS vs physical footprint:* In `tray` mode, macOS `ps` RSS (`~77 MiB`) includes shared system framework mappings (AppKit, CoreGraphics, Foundation, OpenGL/Metal) loaded by `winit`/`eframe`, whereas `top` physical footprint (`MEM = 13 MB`) stays within the 5–15 MB design target while idle with the settings window closed. Linux, Windows, and active connected-mouse latency benchmarks have not yet been collected.

---

## Verification & Hardware Status

### Automated Test Coverage
`cargo test` and `cargo test --no-default-features` pass **24/24** tests with mock transports and deterministic clocks covering:
- Packet validation (short/long/truncated/oversize reports), `sw_id` wraparound, `0xFF` & `0x8F` error correlation, output-to-feature-report fallback, and interleaved unsolicited notifications (`tests/protocol.rs`).
- Multi-device receiver transport sharing, duplicate PID receiver separation, macOS multi-usage OS path deduplication, `0x2201` range bounds, `0x1004`/`0x1000` battery decoding, `0x1B04` `dvalid` flags & rising-edge button tracking (`tests/discovery.rs`).
- Legacy config migration, alias conflict priority, corrupt JSON backups, atomic writes, and preset wraparound rules (`tests/presets.rs`).
- No-device startup, exponential reconnect backoff, wake-reset restoration without cycling, button press deduplication, `Mismatch` handling, command coalescing, and clean shutdown undiversion (`tests/reconnect.rs`).
- OS file lock mutual exclusion and live local IPC client/server commands (`tests/ipc_and_instance.rs`).
- Cross-platform autostart template rendering and legacy entry detection (`src/platform/*.rs`), plus tray title/tooltip formatting (`src/ui/tray.rs`).

### Physical Hardware Matrix

| Target / Scenario | Windows | macOS | Linux |
|---|---|---|---|
| MX Vertical — Unifying Receiver (`0xC52B`) | Not tested yet | Verified (`MX Vertical Advanced Ergonomic Mouse`, arm64) | Not tested yet |
| MX Vertical — Bluetooth / USB-C wired | Not tested yet | Not tested yet | Not tested yet |
| Logi Bolt MX-series mouse | Not tested yet | Not tested yet | Not tested yet |
| Sleep/wake, button cycling, battery & clean quit | Not tested yet | Battery (`50% Discharging`) & DPI (`1000`) verified; sleep/wake & cycling checklist pending | Not tested yet |

Run through [docs/MANUAL_TEST_CHECKLIST.md](docs/MANUAL_TEST_CHECKLIST.md) when physical devices are connected on each target OS.

---

## Known Limitations

- **Unverified physical hardware:** All HID++ protocol interactions in this Rust rewrite are currently verified via mock fixtures and Solaar/HID++ 2.0 cross-checks; live mouse testing (especially `0x2202` Extended Adjustable DPI fallback and specific receiver slot behaviors) is pending.
- **Devices without `0x1B04` button diversion:** If a device does not expose a divertable top button via `0x1B04`, DPI reconciliation (`check_interval`, default `3s`) restores `desired_dpi` when hardware toggles or wakes reset it; there is no high-frequency 100 ms DPI-mismatch-to-cycle heuristic (which caused accidental preset advances on wake in the Python GUI).
- **macOS ad-hoc code signing:** `packaging/macos/build_app.sh` ad-hoc signs the `.app` bundle; TCC Input Monitoring persistence across rebuilds/upgrades requires proper Developer ID signing and notarization.
- **Linux tray host dependency:** Tray mode assumes a Desktop Environment supporting D-Bus StatusNotifierItem (`org.kde.StatusNotifierWatcher`); headless or minimal sessions should run `mxdpi daemon`.

---

## License

MIT License
