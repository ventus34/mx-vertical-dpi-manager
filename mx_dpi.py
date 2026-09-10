#!/usr/bin/env python3
"""
mx_dpi.py - Lightweight DPI Manager and Daemon for Logitech MX Vertical (and MX Series)
Direct HID++ 2.0 implementation without the bloated Logi Options software.

Features:
- Direct hardware communication via Logitech HID++ 2.0 (0x2201 ADJUSTABLE_DPI)
- Query connected Logitech devices, model name, battery %, current & default DPI
- Set DPI directly (400 - 4000 DPI in steps of 50)
- Lightweight daemon mode: runs in the background (<15MB RAM, ~0% CPU),
  detects mouse reconnection / wake-from-sleep, and automatically reapplies the desired DPI
- 1-click installation as a macOS LaunchAgent or Linux systemd user service
"""

import os
import sys
import time
import json
import atexit
import struct
import argparse
import platform
import subprocess
from typing import List, Optional, Tuple, Dict, Any

try:
    import hid
except ImportError:
    print("Error: 'hidapi' is required. Install it using:")
    print("    pip3 install hidapi")
    sys.exit(1)

# Logitech USB Vendor ID
LOGITECH_VID = 0x046D

# HID++ Report IDs
REPORT_SHORT = 0x10  # 7 bytes
REPORT_LONG  = 0x11  # 20 bytes

# HID++ 2.0 Features
FEATURE_ROOT                    = 0x0000
FEATURE_FEATURE_SET             = 0x0001
FEATURE_DEVICE_NAME             = 0x0005
FEATURE_BATTERY_STATUS          = 0x1000
FEATURE_UNIFIED_BATTERY         = 0x1004
FEATURE_REPROG_CONTROLS_V4      = 0x1B04
FEATURE_ADJUSTABLE_DPI          = 0x2201
FEATURE_EXTENDED_ADJUSTABLE_DPI = 0x2202

# Control IDs for Reprogrammable Controls
CID_TOP_BUTTON = 0x00FD  # MX Vertical top button (Cursor Speed switch)

# Known receiver PIDs
RECEIVER_PIDS = {
    0xC52B: "Unifying Receiver",
    0xC532: "Unifying Receiver",
    0xC539: "Nano Receiver",
    0xC548: "Logi Bolt Receiver",
    0xC52F: "Lightspeed Receiver",
}

# Known MX Vertical PIDs
KNOWN_DEVICES = {
    0xC08A: "MX Vertical (USB Wired)",
    0xB020: "MX Vertical (Bluetooth)",
}

CONFIG_DIR = os.path.expanduser("~/.config/mxdpi")
CONFIG_PATH = os.path.join(CONFIG_DIR, "config.json")


def load_config() -> Dict[str, Any]:
    """Load configuration from config.json or return defaults."""
    default_config = {
        "presets": [1000, 1400, 1800, 2400],
        "current_dpi": 1400,
        "top_button_cycle": True,
        "show_notifications": True,
    }
    if os.path.exists(CONFIG_PATH):
        try:
            with open(CONFIG_PATH, "r") as f:
                data = json.load(f)
                default_config.update(data)
        except Exception:
            pass
    return default_config


def save_config(config: Dict[str, Any]) -> None:
    """Save configuration to ~/.config/mxdpi/config.json."""
    try:
        os.makedirs(CONFIG_DIR, exist_ok=True)
        with open(CONFIG_PATH, "w") as f:
            json.dump(config, f, indent=2)
    except Exception as e:
        print(f"Warning: Failed to save config: {e}")


def show_notification(title: str, message: str) -> None:
    """Show native desktop notification on macOS, Windows, or Linux."""
    system = platform.system()
    if system == "Darwin":
        try:
            script = f'display notification "{message}" with title "{title}"'
            subprocess.run(["osascript", "-e", script], check=False, stderr=subprocess.DEVNULL)
        except Exception:
            pass
    elif system == "Windows":
        try:
            # Non-blocking PowerShell balloon tip notification
            ps_cmd = (
                f"[reflection.assembly]::loadwithpartialname('System.Windows.Forms') | Out-Null; "
                f"[reflection.assembly]::loadwithpartialname('System.Drawing') | Out-Null; "
                f"$ni = new-object Windows.Forms.NotifyIcon; "
                f"$ni.icon = [Drawing.SystemIcons]::Information; "
                f"$ni.visible = $true; "
                f"$ni.ShowBalloonTip(2000, '{title}', '{message}', [Windows.Forms.ToolTipIcon]::Info); "
                f"Start-Sleep -Seconds 2; $ni.Dispose()"
            )
            subprocess.Popen(
                ["powershell", "-NoProfile", "-WindowStyle", "Hidden", "-Command", ps_cmd],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL
            )
        except Exception:
            pass
    elif system == "Linux":
        try:
            subprocess.run(["notify-send", title, message], check=False, stderr=subprocess.DEVNULL)
        except Exception:
            pass


def is_service_installed() -> Tuple[bool, bool]:
    """
    Check if background service is installed and running.
    Returns (is_installed, is_running).
    """
    system = platform.system()
    if system == "Darwin":
        plist_path = os.path.expanduser("~/Library/LaunchAgents/com.logitech.mxdpi.plist")
        installed = os.path.exists(plist_path)
        running = False
        if installed:
            res = subprocess.run(["launchctl", "list"], capture_output=True, text=True)
            running = "com.logitech.mxdpi" in res.stdout
        return installed, running
    elif system == "Windows":
        try:
            import winreg
            key = winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Run", 0, winreg.KEY_READ)
            val, _ = winreg.QueryValueEx(key, "MX_DPI_Daemon")
            winreg.CloseKey(key)
            installed = True
            running = False
            try:
                tasklist = subprocess.run(["tasklist", "/fi", "imagename eq pythonw.exe"], capture_output=True, text=True)
                running = "pythonw.exe" in tasklist.stdout.lower()
            except Exception:
                running = installed
            return installed, running
        except Exception:
            return False, False
    elif system == "Linux":
        service_path = os.path.expanduser("~/.config/systemd/user/mxdpi.service")
        installed = os.path.exists(service_path)
        running = False
        if installed:
            res = subprocess.run(["systemctl", "--user", "is-active", "mxdpi.service"], capture_output=True, text=True)
            running = res.stdout.strip() == "active"
        return installed, running
    return False, False


class HIDPPDevice:
    """Represents a Logitech device connected via HID++ protocol."""

    def __init__(self, device_handle: hid.device, path: bytes, device_index: int, receiver_name: str = ""):
        self.dev = device_handle
        self.path = path
        self.device_index = device_index
        self.receiver_name = receiver_name
        self.sw_id = 0x01
        self.feature_cache: Dict[int, int] = {}
        self.name = "Unknown Logitech Device"

    def _next_sw_id(self) -> int:
        self.sw_id = ((self.sw_id) % 15) + 1
        return self.sw_id

    def send_request(self, feature_idx: int, function_id: int, params: bytes = b"", timeout_ms: int = 400) -> Optional[bytes]:
        """Send a HID++ 2.0 Long request and await the corresponding reply."""
        sw_id = self._next_sw_id()
        cmd_byte = ((function_id & 0x0F) << 4) | (sw_id & 0x0F)

        # Pad payload to 20 bytes total for Report 0x11
        payload = bytearray(20)
        payload[0] = REPORT_LONG
        payload[1] = self.device_index
        payload[2] = feature_idx & 0xFF
        payload[3] = cmd_byte

        for i, b in enumerate(params[:16]):
            payload[4 + i] = b

        try:
            # First attempt standard write (Output Report)
            res = self.dev.write(payload)
            if res < 0:
                # Fallback to feature report if write fails
                self.dev.send_feature_report(payload)
        except Exception:
            try:
                self.dev.send_feature_report(payload)
            except Exception:
                return None

        # Read loop waiting for the matching response
        start_time = time.time()
        timeout_sec = timeout_ms / 1000.0

        while (time.time() - start_time) < timeout_sec:
            try:
                data = self.dev.read(64, timeout_ms=50)
            except Exception:
                break

            if not data:
                continue

            # Validate header
            report_id = data[0]
            if report_id not in (REPORT_SHORT, REPORT_LONG):
                continue

            dev_idx = data[1]
            if dev_idx != self.device_index:
                continue

            # Check if this is an error report
            if report_id == REPORT_SHORT and data[2] == 0x8F:
                if data[3] == feature_idx:
                    return None

            # For matching feature reply:
            if data[2] == feature_idx:
                resp_sw_id = data[3] & 0x0F
                if resp_sw_id == sw_id:
                    return bytes(data)

        return None

    def get_feature_index(self, feature_id: int) -> Optional[int]:
        """Query Root Feature (0x0000) for the dynamic index of a feature ID."""
        if feature_id in self.feature_cache:
            return self.feature_cache[feature_id]

        params = struct.pack(">H", feature_id)
        # Root feature is always index 0x00, function 0x00 (getFeature)
        resp = self.send_request(0x00, 0x00, params)
        if resp and len(resp) >= 5:
            feat_idx = resp[4]
            if feat_idx != 0:
                self.feature_cache[feature_id] = feat_idx
                return feat_idx

        return None

    def get_device_name(self) -> str:
        """Fetch human-readable device name via feature 0x0005 (DEVICE_NAME)."""
        feat_idx = self.get_feature_index(FEATURE_DEVICE_NAME)
        if not feat_idx:
            return self.name

        # Function 0: getNameCount
        resp = self.send_request(feat_idx, 0x00)
        if not resp or len(resp) < 5:
            return self.name

        name_len = resp[4]
        if name_len == 0 or name_len > 64:
            return self.name

        name_chars = bytearray()
        char_idx = 0
        while char_idx < name_len:
            # Function 1: getDeviceName(char_idx)
            resp = self.send_request(feat_idx, 0x01, bytes([char_idx]))
            if not resp or len(resp) < 5:
                break
            chunk = resp[4:4 + min(16, name_len - char_idx)]
            name_chars.extend(chunk)
            char_idx += len(chunk)

        try:
            parsed_name = name_chars.decode("utf-8", errors="ignore").rstrip("\x00").strip()
            if parsed_name:
                self.name = parsed_name
        except Exception:
            pass

        return self.name

    def get_battery(self) -> Optional[Tuple[int, str]]:
        """Get battery percentage and status if supported."""
        # Try unified battery first (0x1004)
        feat_idx = self.get_feature_index(FEATURE_UNIFIED_BATTERY)
        if feat_idx:
            # Function 1: getBatteryStatus
            resp = self.send_request(feat_idx, 0x01)
            if resp and len(resp) >= 6:
                level = resp[4]
                status_byte = resp[5]
                status_map = {0: "Discharging", 1: "Charging", 2: "Almost Full", 3: "Full", 4: "Slow Charging"}
                return level, status_map.get(status_byte, "Unknown")

        # Try standard battery status (0x1000)
        feat_idx = self.get_feature_index(FEATURE_BATTERY_STATUS)
        if feat_idx:
            # Function 0: getBatteryLevelStatus
            resp = self.send_request(feat_idx, 0x00)
            if resp and len(resp) >= 6:
                level = resp[4]
                status_byte = resp[6] if len(resp) > 6 else 0
                status_map = {0: "Discharging", 1: "Charging", 2: "Almost Full", 3: "Full"}
                return level, status_map.get(status_byte, "Unknown")

        return None

    def get_dpi(self) -> Optional[Tuple[int, int]]:
        """
        Query current sensor DPI and default DPI via Feature 0x2201 (ADJUSTABLE_DPI).
        Returns (current_dpi, default_dpi) or None.
        """
        feat_idx = self.get_feature_index(FEATURE_ADJUSTABLE_DPI)
        if not feat_idx:
            return None

        # Function 2: getSensorDpi(sensor_idx=0x00)
        resp = self.send_request(feat_idx, 0x02, bytes([0x00]))
        if resp and len(resp) >= 9:
            curr_dpi = struct.unpack(">H", resp[5:7])[0]
            default_dpi = struct.unpack(">H", resp[7:9])[0]
            if curr_dpi == 0:
                curr_dpi = default_dpi
            return curr_dpi, default_dpi

        return None

    def get_supported_dpi_range(self) -> Optional[List[int]]:
        """Fetch the list of supported DPI values or range."""
        feat_idx = self.get_feature_index(FEATURE_ADJUSTABLE_DPI)
        if not feat_idx:
            return None

        # Function 1: getSensorDpiList(sensor_idx=0x00)
        dpi_list = []
        for page in range(16):
            resp = self.send_request(feat_idx, 0x01, bytes([0x00, 0x00, page]))
            if not resp or len(resp) < 6:
                break

            data = resp[4:]
            i = 0
            empty = True
            while i < len(data) - 1:
                val = struct.unpack(">H", data[i:i+2])[0]
                if val == 0:
                    break
                empty = False
                # Check step indicator (top 3 bits == 0b111)
                if (val >> 13) == 0b111:
                    step = val & 0x1FFF
                    if i + 4 <= len(data):
                        last = struct.unpack(">H", data[i+2:i+4])[0]
                        if dpi_list:
                            start = dpi_list[-1] + step
                            dpi_list.extend(range(start, last + 1, step))
                        i += 4
                        continue
                else:
                    dpi_list.append(val)
                i += 2

            if empty or (len(data) >= 2 and data[-2:] == b"\x00\x00"):
                break

        return dpi_list if dpi_list else None

    def set_dpi(self, dpi: int) -> bool:
        """
        Set sensor DPI via Feature 0x2201 (ADJUSTABLE_DPI).
        Function 3: setSensorDpi(sensor_idx=0, dpi_high, dpi_low).
        """
        feat_idx = self.get_feature_index(FEATURE_ADJUSTABLE_DPI)
        if not feat_idx:
            return False

        params = bytes([0x00, (dpi >> 8) & 0xFF, dpi & 0xFF])
        resp = self.send_request(feat_idx, 0x03, params)
        if resp is not None:
            # Some devices echo the applied DPI in resp[5:7]
            if len(resp) >= 7:
                applied = struct.unpack(">H", resp[5:7])[0]
                if applied == dpi:
                    return True
            # For devices like MX Vertical that return 0x0000 on ACK, verify via get_dpi
            curr = self.get_dpi()
            if curr and curr[0] == dpi:
                return True
            return True

        return False


    def set_button_divert(self, cid: int = CID_TOP_BUTTON, divert: bool = True) -> bool:
        """
        Enable or disable software divert for a reprogrammable control via Feature 0x1B04.
        When diverted, button presses are sent as HID++ events instead of native hardware actions.
        """
        feat_idx = self.get_feature_index(FEATURE_REPROG_CONTROLS_V4)
        if not feat_idx:
            return False

        flag = 0x01 if divert else 0x00
        params = struct.pack(">H", cid) + bytes([flag])
        resp = self.send_request(feat_idx, 0x03, params)
        return resp is not None

    def cycle_dpi_presets(self, presets: List[int]) -> Optional[int]:
        """
        Cycle through a list of DPI presets to the next value.
        Applies the new DPI and returns the newly set DPI value (or None on failure).
        """
        if not presets:
            return None

        dpi_info = self.get_dpi()
        curr_dpi = dpi_info[0] if dpi_info else presets[0]

        try:
            idx = presets.index(curr_dpi)
            next_idx = (idx + 1) % len(presets)
        except ValueError:
            next_idx = 0
            for i, p in enumerate(presets):
                if p > curr_dpi:
                    next_idx = i
                    break

        target = presets[next_idx]
        if self.set_dpi(target):
            return target
        return None


def find_all_logitech_devices() -> List[HIDPPDevice]:
    """Scan USB and Bluetooth HID interfaces for Logitech HID++ capable devices."""
    detected: List[HIDPPDevice] = []
    seen_keys = set()

    for info in hid.enumerate(LOGITECH_VID):
        path = info.get("path")
        usage_page = info.get("usage_page", 0)
        product_id = info.get("product_id", 0)
        product_string = info.get("product_string") or ""

        # On macOS and Windows, filter out standard keyboard/mouse input collections (usage_page 0x0001)
        # to avoid PermissionError/Exclusive lock, and focus on vendor usage pages:
        # 0xFF00, 0xFF43, 0xFFA0, or devices with unknown usage page (0)
        if sys.platform in ("darwin", "win32") and usage_page not in (0xFF00, 0xFF43, 0xFFA0, 0x0000):
            continue

        try:
            h = hid.device()
            h.open_path(path)
            h.set_nonblocking(1)
        except Exception:
            continue

        receiver_name = RECEIVER_PIDS.get(product_id, "")
        is_receiver = receiver_name != ""

        # Test targets:
        # If receiver, devices are 1..6
        # If direct USB / Bluetooth, target is 0xFF (or 0x00)
        candidate_indices = range(1, 7) if is_receiver else [0xFF, 0x00]

        for dev_idx in candidate_indices:
            key = (product_id, dev_idx)
            if key in seen_keys:
                continue

            test_dev = HIDPPDevice(h, path, dev_idx, receiver_name)
            name_idx = test_dev.get_feature_index(FEATURE_DEVICE_NAME)
            feat_set_idx = test_dev.get_feature_index(FEATURE_FEATURE_SET)

            if name_idx is not None or feat_set_idx is not None:
                test_dev.get_device_name()
                if not test_dev.name or test_dev.name == "Unknown Logitech Device":
                    test_dev.name = KNOWN_DEVICES.get(product_id, product_string or "Logitech Device")

                seen_keys.add(key)
                detected.append(test_dev)

        if not any(d.path == path for d in detected):
            try:
                h.close()
            except Exception:
                pass

    return detected


def cmd_status(args):
    """Print status of all connected Logitech devices and their DPI settings."""
    print("Scanning for Logitech HID++ devices...")
    devices = find_all_logitech_devices()

    if not devices:
        print("\n[!] No active Logitech HID++ devices found.")
        print("Tips:")
        print("  1. Make sure your MX Vertical is turned on and connected (Bluetooth/Dongle/USB).")
        print("  2. Quit Logi Options / Logi Options+ as it may block raw HID++ access.")
        print("  3. If on macOS, grant Terminal/Python permission under System Settings -> Privacy -> Input Monitoring (if prompted).")
        return

    print(f"\nFound {len(devices)} device(s):\n")
    for i, dev in enumerate(devices, 1):
        conn_type = f"via {dev.receiver_name}" if dev.receiver_name else "Direct (USB / Bluetooth)"
        print(f"[{i}] {dev.name}")
        print(f"    Connection  : {conn_type} (Device Index: 0x{dev.device_index:02X})")

        bat = dev.get_battery()
        if bat:
            level, status = bat
            print(f"    Battery     : {level}% ({status})")

        dpi_info = dev.get_dpi()
        if dpi_info:
            curr, default = dpi_info
            print(f"    Current DPI : {curr} DPI")
            print(f"    Default DPI : {default} DPI")
            rng = dev.get_supported_dpi_range()
            if rng:
                print(f"    Supported   : {min(rng)} - {max(rng)} DPI (steps of 50)")
        else:
            print("    DPI Control : Not supported on this device")
        print()


def cmd_set(args):
    """Set DPI for detected device."""
    target_dpi = args.dpi
    if target_dpi < 400 or target_dpi > 4000:
        print(f"Error: DPI {target_dpi} out of range (MX Vertical supports 400 - 4000 DPI).")
        return

    devices = find_all_logitech_devices()
    if not devices:
        print("Error: No Logitech devices found.")
        return

    found = False
    for dev in devices:
        dpi_info = dev.get_dpi()
        if dpi_info is not None:
            found = True
            print(f"Setting DPI to {target_dpi} on '{dev.name}'...")
            success = dev.set_dpi(target_dpi)
            if success:
                curr, _ = dev.get_dpi()
                if curr == target_dpi:
                    print(f"[OK] Successfully set DPI to {target_dpi}!")
                else:
                    print(f"[!] Sent command, current reported DPI is {curr}")
            else:
                print("[X] Failed to set DPI. Device rejected command.")

    if not found:
        print("Error: No devices supporting Adjustable DPI were found.")


def cmd_daemon(args):
    """Run lightweight daemon to maintain DPI upon wake/reconnect and cycle presets via top button."""
    config = load_config()

    target_dpi = getattr(args, "dpi", None)
    if target_dpi is None:
        target_dpi = config.get("current_dpi", 1400)
    else:
        config["current_dpi"] = target_dpi
        save_config(config)

    interval = getattr(args, "interval", 3.0)

    presets_arg = getattr(args, "presets", None)
    if presets_arg:
        try:
            presets = [int(x.strip()) for x in presets_arg.split(",") if x.strip()]
        except Exception:
            presets = config.get("presets", [1000, 1400, 1800, 2400])
    else:
        presets = config.get("presets", [1000, 1400, 1800, 2400])

    button_cycle = not getattr(args, "no_button", False) and config.get("top_button_cycle", True)
    show_notif = config.get("show_notifications", True)

    print(f"[*] Starting MX DPI Daemon...")
    print(f"[*] Target DPI    : {target_dpi}")
    print(f"[*] Presets       : {presets}")
    print(f"[*] Button Cycle  : {'Enabled (Top Button 0x00FD)' if button_cycle else 'Disabled'}")
    print(f"[*] Notifications : {'Enabled' if show_notif else 'Disabled'}")
    print(f"[*] Press Ctrl+C to stop.\n")

    devices: List[HIDPPDevice] = []

    def cleanup():
        for d in devices:
            try:
                if button_cycle:
                    d.set_button_divert(CID_TOP_BUTTON, False)
                d.dev.close()
            except Exception:
                pass

    atexit.register(cleanup)

    def refresh_devices():
        nonlocal devices
        for d in devices:
            try:
                if button_cycle:
                    d.set_button_divert(CID_TOP_BUTTON, False)
                d.dev.close()
            except Exception:
                pass
        devices = find_all_logitech_devices()
        ts = time.strftime("%Y-%m-%d %H:%M:%S")
        print(f"[{ts}] Detected {len(devices)} device(s) connected.")
        for d in devices:
            dpi_info = d.get_dpi()
            if dpi_info:
                curr, _ = dpi_info
                if curr != target_dpi:
                    print(f"[{ts}] Applying {target_dpi} DPI to '{d.name}'...")
                    d.set_dpi(target_dpi)
                if button_cycle:
                    d.set_button_divert(CID_TOP_BUTTON, True)

    refresh_devices()
    last_poll_time = time.time()

    while True:
        try:
            now = time.time()
            if now - last_poll_time >= interval:
                last_poll_time = now
                for d in devices:
                    dpi_info = d.get_dpi()
                    if dpi_info is None:
                        refresh_devices()
                        break
                    curr, _ = dpi_info
                    if curr != target_dpi:
                        ts = time.strftime("%Y-%m-%d %H:%M:%S")
                        print(f"[{ts}] DPI reset detected ({curr} DPI) on '{d.name}'. Restoring {target_dpi} DPI...")
                        d.set_dpi(target_dpi)
                        if button_cycle:
                            d.set_button_divert(CID_TOP_BUTTON, True)

            for d in devices:
                feat_1b04_idx = d.get_feature_index(FEATURE_REPROG_CONTROLS_V4) if button_cycle else None
                try:
                    data = d.dev.read(64, timeout_ms=30)
                except Exception:
                    data = None

                if not data:
                    continue

                r_bytes = bytes(data)
                if len(r_bytes) >= 7 and r_bytes[0] in (REPORT_SHORT, REPORT_LONG):
                    if r_bytes[1] == d.device_index and feat_1b04_idx is not None and r_bytes[2] == feat_1b04_idx:
                        cid = struct.unpack(">H", r_bytes[4:6])[0]
                        pressed = bool(r_bytes[6] & 0x01)
                        if cid == CID_TOP_BUTTON and pressed:
                            live_cfg = load_config()
                            curr_presets = live_cfg.get("presets", presets)
                            new_dpi = d.cycle_dpi_presets(curr_presets)
                            if new_dpi:
                                target_dpi = new_dpi
                                live_cfg["current_dpi"] = new_dpi
                                save_config(live_cfg)
                                ts = time.strftime("%Y-%m-%d %H:%M:%S")
                                print(f"[{ts}] [Button Click] Switched DPI to {new_dpi} on '{d.name}'")
                                if show_notif and live_cfg.get("show_notifications", True):
                                    show_notification(d.name, f"DPI: {new_dpi}")

            time.sleep(0.02)
        except KeyboardInterrupt:
            print("\n[*] Stopping daemon.")
            break
        except Exception:
            time.sleep(interval)


def cmd_install(args):
    """Install daemon as a background service (macOS launchd or Linux systemd)."""
    py_path = sys.executable
    script_path = os.path.abspath(__file__)
    target_dpi = getattr(args, "dpi", None)

    cfg = load_config()
    if target_dpi is not None:
        cfg["current_dpi"] = target_dpi
        save_config(cfg)
    else:
        target_dpi = cfg.get("current_dpi", 1400)

    system = platform.system()
    if system == "Darwin":
        agent_dir = os.path.expanduser("~/Library/LaunchAgents")
        os.makedirs(agent_dir, exist_ok=True)
        plist_path = os.path.join(agent_dir, "com.logitech.mxdpi.plist")

        plist_content = f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.logitech.mxdpi</string>
    <key>ProgramArguments</key>
    <array>
        <string>{py_path}</string>
        <string>{script_path}</string>
        <string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardErrorPath</key>
    <string>/tmp/mxdpi.err</string>
    <key>StandardOutPath</key>
    <string>/tmp/mxdpi.out</string>
</dict>
</plist>
"""
        with open(plist_path, "w") as f:
            f.write(plist_content)

        print(f"[OK] Created LaunchAgent at: {plist_path}")
        subprocess.run(["launchctl", "unload", plist_path], stderr=subprocess.DEVNULL)
        res = subprocess.run(["launchctl", "load", plist_path])
        if res.returncode == 0:
            print(f"[OK] Service loaded and running in background! DPI managed automatically (current: {target_dpi}).")
            print("To view logs: tail -f /tmp/mxdpi.out")
        else:
            print("[!] Could not auto-load with launchctl. You can run:")
            print(f"    launchctl load {plist_path}")

    elif system == "Linux":
        systemd_dir = os.path.expanduser("~/.config/systemd/user")
        os.makedirs(systemd_dir, exist_ok=True)
        service_path = os.path.join(systemd_dir, "mxdpi.service")

        service_content = f"""[Unit]
Description=MX Vertical Lightweight DPI Daemon
After=graphical-session.target

[Service]
ExecStart={py_path} {script_path} daemon
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
"""
        with open(service_path, "w") as f:
            f.write(service_content)

        print(f"[OK] Created systemd service at: {service_path}")
        subprocess.run(["systemctl", "--user", "daemon-reload"])
        subprocess.run(["systemctl", "--user", "enable", "--now", "mxdpi.service"])
        print(f"[OK] Service enabled and started! Check with: systemctl --user status mxdpi.service")
    elif system == "Windows":
        try:
            import winreg
            py_dir = os.path.dirname(sys.executable)
            pythonw_path = os.path.join(py_dir, "pythonw.exe")
            if not os.path.exists(pythonw_path):
                pythonw_path = sys.executable

            cmd = f'"{pythonw_path}" "{script_path}" daemon'
            key = winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r"Software\Microsoft\Windows\CurrentVersion\Run",
                0,
                winreg.KEY_SET_VALUE
            )
            winreg.SetValueEx(key, "MX_DPI_Daemon", 0, winreg.REG_SZ, cmd)
            winreg.CloseKey(key)

            print(f"[OK] Registered in Windows Startup Registry (HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run)")
            print(f"     Command: {cmd}")
            subprocess.Popen([pythonw_path, script_path, "daemon"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            print(f"[OK] Background daemon started! DPI managed automatically (current: {target_dpi}).")
        except Exception as e:
            print(f"[!] Failed to register Windows startup service: {e}")
    else:
        print(f"Unsupported OS for automated service installation: {system}")


def cmd_uninstall(args):
    """Uninstall background service."""
    system = platform.system()
    if system == "Darwin":
        plist_path = os.path.expanduser("~/Library/LaunchAgents/com.logitech.mxdpi.plist")
        if os.path.exists(plist_path):
            subprocess.run(["launchctl", "unload", plist_path], stderr=subprocess.DEVNULL)
            os.remove(plist_path)
            print(f"[OK] Unloaded and removed {plist_path}")
        else:
            print("Service not installed.")
    elif system == "Windows":
        try:
            import winreg
            key = winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r"Software\Microsoft\Windows\CurrentVersion\Run",
                0,
                winreg.KEY_SET_VALUE
            )
            winreg.DeleteValue(key, "MX_DPI_Daemon")
            winreg.CloseKey(key)
            print("[OK] Removed MX_DPI_Daemon from Windows Startup Registry.")
        except FileNotFoundError:
            print("Service not registered in Windows Startup.")
        except Exception as e:
            print(f"[!] Failed to remove from Windows Startup: {e}")
    elif system == "Linux":
        service_path = os.path.expanduser("~/.config/systemd/user/mxdpi.service")
        if os.path.exists(service_path):
            subprocess.run(["systemctl", "--user", "stop", "mxdpi.service"], stderr=subprocess.DEVNULL)
            subprocess.run(["systemctl", "--user", "disable", "mxdpi.service"], stderr=subprocess.DEVNULL)
            os.remove(service_path)
            subprocess.run(["systemctl", "--user", "daemon-reload"])
            print(f"[OK] Stopped and removed {service_path}")
        else:
            print("Service not installed.")


def main():
    parser = argparse.ArgumentParser(
        description="Lightweight DPI Manager & Daemon for Logitech MX Vertical / MX Series"
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    sub_status = subparsers.add_parser("status", help="Show connected Logitech devices and DPI info")
    sub_status.set_defaults(func=cmd_status)

    sub_set = subparsers.add_parser("set", help="Set mouse DPI")
    sub_set.add_argument("dpi", type=int, help="Target DPI value (e.g. 1200, 1600, 2400)")
    sub_set.set_defaults(func=cmd_set)

    sub_daemon = subparsers.add_parser("daemon", help="Run background daemon to keep DPI locked and cycle presets")
    sub_daemon.add_argument("--dpi", type=int, default=None, help="Target DPI value (default: from config)")
    sub_daemon.add_argument("--presets", type=str, default=None, help="Comma-separated presets (e.g. 1000,1400,1800,2400)")
    sub_daemon.add_argument("--no-button", action="store_true", help="Disable top button preset cycling")
    sub_daemon.add_argument("--interval", type=float, default=3.0, help="Check interval in seconds (default: 3.0)")
    sub_daemon.set_defaults(func=cmd_daemon)

    sub_install = subparsers.add_parser("install", help="Install daemon as an OS background service")
    sub_install.add_argument("--dpi", type=int, default=None, help="Target DPI value to persist (default: from config)")
    sub_install.set_defaults(func=cmd_install)

    sub_uninstall = subparsers.add_parser("uninstall", help="Uninstall OS background service")
    sub_uninstall.set_defaults(func=cmd_uninstall)

    sub_gui = subparsers.add_parser("gui", help="Launch lightweight graphical user interface")
    def cmd_gui(args):
        try:
            import gui
            gui.main()
        except ImportError as e:
            print(f"Error launching GUI: {e}")
            sys.exit(1)
    sub_gui.set_defaults(func=cmd_gui)

    args = parser.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
