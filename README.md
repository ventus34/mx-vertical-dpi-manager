# MX DPI Manager

A lightweight, tray-first, cross-platform utility for managing mouse DPI and top-button preset cycling on the **Logitech MX Vertical** and compatible HID++ 2.0 MX-series mice — without Logi Options+ background bloat.

---

## macOS Screenshots

| Menu bar | Settings |
| :---: | :---: |
| <img src="docs/screenshots/macos-menu-bar.png" alt="MX DPI Manager menu with the 1200 DPI preset selected" width="245"> | <img src="docs/screenshots/macos-settings.png" alt="MX DPI Manager settings showing battery status, DPI presets, and startup options" width="370"> |

---

## Why Rust?

- **Single native binary:** Compiles down to a small self-contained executable with no Python or external runtime dependencies.
- **Minimal resource usage:** Stays around ~0% idle CPU and a few megabytes of memory in the background.
- **Direct HID++ 2.0 communication:** Speaks Logitech's native HID++ protocol over USB, Bluetooth, Unifying, and Logi Bolt receivers with serialized request/event handling.
- **Optional headless build:** Compiling with `--no-default-features` strips all GUI and tray crates for minimal background daemons.
- **Cross-platform:** Supports macOS, Windows, and Linux from one codebase.

---

## Key Features

- **Tray-first startup:** Launches directly into the macOS menu bar (with live DPI readout), Windows notification area, or Linux StatusNotifierItem tray (`ksni`) with no startup window.
- **On-demand settings window:** Opening **Configure presets…** spawns a lightweight `eframe` (`egui`) window over local IPC; closing it exits the UI process and frees GPU/UI memory while the tray engine keeps running.
- **Top-button preset cycling:** Intercepts the hardware top button via HID++ `0x1B04` to cycle through your configured DPI presets (with desktop notifications and subtle audio feedback).
- **Automatic DPI restoration:** Detects mouse sleep/wake resets or reconnects and restores your desired DPI without advancing presets or firing spurious notifications.
- **Single-owner engine + local IPC:** One background engine owns the HID transport handles; CLI commands (`status`, `set`, `reconnect`) communicate over a local Unix socket or Windows named pipe instead of opening competing device handles.
- **User-scoped autostart:** Built-in `install` / `uninstall` support for macOS LaunchAgents, Windows HKCU Run, and Linux XDG Autostart / `systemd --user`.

---

## Installation & Building

### Prerequisites

- **Rust toolchain** (`1.95+` recommended via `rustup`)
- **macOS:** Xcode Command Line Tools
- **Linux:** `pkg-config libudev-dev libusb-1.0-0-dev` (plus `libxkbcommon-dev libwayland-dev libgl-dev` for full tray/settings builds)
- **Windows:** MSVC build tools

### Build from Source

```sh
# Full build (tray + on-demand settings UI + CLI/daemon)
cargo build --release

# Headless-only build (CLI + daemon + IPC only, no GUI/tray dependencies)
cargo build --release --no-default-features
```

### Platform Packaging

- **macOS (`MX DPI Manager.app`):**
  ```sh
  ./packaging/macos/build_app.sh
  ```
- **Windows (`mxdpi.exe` & `mxdpi-tray.exe`):**
  ```powershell
  .\packaging\windows\package.ps1
  ```
- **Linux (`udev` rule for unprivileged `hidraw` access):**
  ```sh
  sudo cp target/release/mxdpi /usr/local/bin/
  sudo cp packaging/linux/69-logitech-mxdpi.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules
  ```
  Reconnect the mouse or USB receiver after reloading the rules.

---

## Usage

Running `mxdpi` with no subcommand starts tray mode (equivalent to `mxdpi tray`).

| Command | Description |
|---|---|
| `mxdpi` / `mxdpi tray` | Start tray mode (if already running, opens the settings window) |
| `mxdpi gui` / `mxdpi settings` | Open the settings window (starts tray mode if not already running) |
| `mxdpi status [--json]` | Show connected device, battery, and DPI information |
| `mxdpi set <DPI> [--no-persist]` | Set DPI or queue it until a mouse connects to the running engine. `--no-persist` skips saving `current_dpi` to `config.json`. |
| `mxdpi daemon [--dpi N] [--presets CSV] [--no-button] [--interval SECS]` | Run headless background daemon + local IPC server |
| `mxdpi reconnect` | Trigger immediate device rediscovery on the running engine |
| `mxdpi install [--headless] [--dpi N]` | Install user-scoped autostart. Builds without tray support register the daemon automatically. |
| `mxdpi uninstall` | Remove user-scoped autostart entry |
| `mxdpi diagnostics [--json]` | Print OS, config, lock/IPC, autostart, and HID interface diagnostics |

### Platform & Permission Notes

- **macOS:** Accessing raw Logitech HID devices requires **System Settings → Privacy & Security → Input Monitoring** permission for **MX DPI Manager** (or your terminal when using the CLI).
- **Linux:** Requires `udev` access to `/dev/hidraw*` (provided by `packaging/linux/69-logitech-mxdpi.rules`). Tray mode uses D-Bus StatusNotifierItem (`ksni`); for minimal sessions without a tray host, use `mxdpi daemon`.
- **Windows:** Use `mxdpi-tray.exe` for tray startup without a console window, and `mxdpi.exe` for terminal commands.
- **Logi Options / Logi Options+:** Close Logi Options+ before running `mxdpi` to avoid concurrent HID++ writes and button-diversion conflicts.

---

## Configuration

Configuration is stored at `~/.config/mxdpi/config.json` across macOS, Linux, and Windows (overridable via `MXDPI_CONFIG`, and runtime socket/lock directory overridable via `MXDPI_STATE_DIR`):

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

---

## License

MIT License
