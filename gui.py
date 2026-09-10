#!/usr/bin/env python3
"""
gui.py - Modern, lightweight graphical user interface for Logitech MX DPI Manager.
Features:
- macOS Menu Bar (System Tray) support: stays visible in the top menu bar (🖱️ 1400).
- Single-worker thread architecture: eliminates handle contention.
- Full preset cycling via top button (e.g. 1000 -> 1400 -> 1800 -> 2400).
- Instant live updates of slider, menu bar, battery, and notifications.
"""

import os
import sys
import time
import json
import struct
import queue
import platform
import threading
import subprocess
import tkinter as tk
from tkinter import ttk, messagebox
from typing import List, Optional, Tuple, Dict, Any

from mx_dpi import (
    find_all_logitech_devices,
    load_config,
    save_config,
    is_service_installed,
    cmd_install,
    cmd_uninstall,
    show_notification,
    CID_TOP_BUTTON,
    FEATURE_REPROG_CONTROLS_V4,
    FEATURE_ADJUSTABLE_DPI,
    REPORT_SHORT,
    REPORT_LONG,
    HIDPPDevice,
)

# Optional PyObjC for native macOS Status Bar (Menu Bar / Tray)
HAVE_PYOBJC = False
if sys.platform == "darwin":
    try:
        import objc
        from AppKit import NSStatusBar, NSMenu, NSMenuItem, NSObject
        HAVE_PYOBJC = True
    except ImportError:
        HAVE_PYOBJC = False


class HIDController(threading.Thread):
    """
    Dedicated worker thread for all HID++ device communication.
    Only one handle is ever opened, eliminating handle locking conflicts.
    """

    def __init__(self, app: "MXDPIApp"):
        super().__init__(daemon=True)
        self.app = app
        self.cmd_queue = queue.Queue()
        self.device: Optional[HIDPPDevice] = None
        self.running = True
        self.target_dpi = app.config.get("current_dpi", 1400)
        self.last_preset_idx = 0

        # Initialize preset index matching target_dpi if possible
        presets = self.app.config.get("presets", [1000, 1400, 1800, 2400])
        if self.target_dpi in presets:
            self.last_preset_idx = presets.index(self.target_dpi)

    def run(self):
        self._connect_device()
        last_battery_poll = time.time()
        last_button_poll = time.time()

        while self.running:
            # 1. Process pending commands from GUI or Tray
            while not self.cmd_queue.empty():
                try:
                    cmd_type, payload = self.cmd_queue.get_nowait()
                    self._execute_command(cmd_type, payload)
                except queue.Empty:
                    break

            if not self.device:
                time.sleep(1.0)
                self._connect_device()
                continue

            now = time.time()

            # 2. Fast button / DPI change check (every 100ms)
            if now - last_button_poll >= 0.1:
                last_button_poll = now
                self._check_dpi_or_button_event()

            # 3. Read incoming packets from device (diverted HID++ events)
            try:
                data = self.device.dev.read(64, timeout_ms=30)
            except Exception:
                data = None
                self._disconnect_device()
                continue

            if data:
                self._handle_incoming_packet(bytes(data))

            # 4. Periodic battery poll (every 10s)
            if now - last_battery_poll >= 10.0:
                last_battery_poll = now
                bat = self.device.get_battery()
                if bat:
                    self.app.post_battery_update(bat)

            time.sleep(0.01)

        self._disconnect_device()

    def _connect_device(self):
        """Scan and connect to the primary Logitech HID++ device."""
        try:
            devices = find_all_logitech_devices()
        except Exception:
            devices = []

        if not devices:
            self.device = None
            self.app.post_device_status(None)
            return

        self.device = devices[0]
        for extra in devices[1:]:
            try:
                extra.dev.close()
            except Exception:
                pass

        name = self.device.name
        conn = f"via {self.device.receiver_name}" if self.device.receiver_name else "Direct (USB / Bluetooth)"
        bat = self.device.get_battery()
        dpi_info = self.device.get_dpi()

        # Apply target DPI on connection
        if dpi_info:
            curr_dpi, default_dpi = dpi_info
            if curr_dpi != self.target_dpi:
                self.device.set_dpi(self.target_dpi)
                curr_dpi = self.target_dpi
        else:
            curr_dpi, default_dpi = self.target_dpi, 1000

        # Divert both 0x00FD and 0x00D7 for top button support
        if self.app.config.get("top_button_cycle", True):
            self.device.set_button_divert(0x00FD, True)
            self.device.set_button_divert(0x00D7, True)

        self.app.post_device_status({
            "name": name,
            "conn": conn,
            "battery": bat,
            "current_dpi": curr_dpi,
            "default_dpi": default_dpi,
        })

    def _disconnect_device(self):
        if self.device:
            try:
                self.device.set_button_divert(0x00FD, False)
                self.device.set_button_divert(0x00D7, False)
                self.device.dev.close()
            except Exception:
                pass
            self.device = None
            self.app.post_device_status(None)

    def _execute_command(self, cmd_type: str, payload: Any):
        if cmd_type == "SET_DPI":
            new_dpi = payload
            self.target_dpi = new_dpi
            if self.device:
                success = self.device.set_dpi(new_dpi)
                self.app.post_dpi_applied(new_dpi, success)
            else:
                self.app.post_dpi_applied(new_dpi, False)

        elif cmd_type == "REFRESH":
            if not self.device:
                self._connect_device()
            else:
                bat = self.device.get_battery()
                dpi_info = self.device.get_dpi()
                curr_dpi = dpi_info[0] if dpi_info else self.target_dpi
                default_dpi = dpi_info[1] if dpi_info else 1000
                conn = f"via {self.device.receiver_name}" if self.device.receiver_name else "Direct (USB / Bluetooth)"
                self.app.post_device_status({
                    "name": self.device.name,
                    "conn": conn,
                    "battery": bat,
                    "current_dpi": curr_dpi,
                    "default_dpi": default_dpi,
                })

        elif cmd_type == "UPDATE_DIVERT":
            enable = payload
            if self.device:
                self.device.set_button_divert(0x00FD, enable)
                self.device.set_button_divert(0x00D7, enable)

        elif cmd_type == "QUIT":
            self.running = False

    def _check_dpi_or_button_event(self):
        """
        Check if the hardware toggled between 800/1000 DPI from a physical button press,
        or reset after sleep.
        """
        if not self.device:
            return

        dpi_info = self.device.get_dpi()
        if not dpi_info:
            return

        curr_dpi, _ = dpi_info
        if curr_dpi != self.target_dpi:
            # Physical button was clicked (mouse toggled in hardware to 800/1000)!
            if self.app.config.get("top_button_cycle", True):
                self._trigger_next_preset()
            else:
                # Button cycle disabled, restore target DPI
                self.device.set_dpi(self.target_dpi)

    def _handle_incoming_packet(self, r_bytes: bytes):
        """Parse incoming HID++ notification packets."""
        if len(r_bytes) < 7:
            return

        report_id = r_bytes[0]
        if report_id not in (REPORT_SHORT, REPORT_LONG):
            return

        dev_idx = r_bytes[1]
        feat_idx = r_bytes[2]

        if not self.device or dev_idx != self.device.device_index:
            return

        feat_1b04_idx = self.device.get_feature_index(FEATURE_REPROG_CONTROLS_V4)
        feat_2201_idx = self.device.get_feature_index(FEATURE_ADJUSTABLE_DPI)

        # Check button divert event (0x1B04)
        if feat_1b04_idx is not None and feat_idx == feat_1b04_idx:
            cid = struct.unpack(">H", r_bytes[4:6])[0]
            pressed = bool(r_bytes[6] & 0x01)
            if cid in (0x00FD, 0x00D7) and pressed:
                if self.app.config.get("top_button_cycle", True):
                    self._trigger_next_preset()

        # Check hardware DPI change event (0x2201)
        elif feat_2201_idx is not None and feat_idx == feat_2201_idx:
            if self.app.config.get("top_button_cycle", True):
                self._trigger_next_preset()

    def _trigger_next_preset(self):
        """Advance to the next user-defined DPI preset and apply it."""
        presets = self.app.config.get("presets", [1000, 1400, 1800, 2400])
        if not presets:
            return

        self.last_preset_idx = (self.last_preset_idx + 1) % len(presets)
        new_dpi = presets[self.last_preset_idx]

        if self.device:
            self.device.set_dpi(new_dpi)
            self.target_dpi = new_dpi
            self.app.config["current_dpi"] = new_dpi
            save_config(self.app.config)

            self.app.post_button_cycle_event(new_dpi)

            if self.app.config.get("show_notifications", True):
                show_notification(self.device.name, f"DPI: {new_dpi}")
                # Play subtle click sound
                if sys.platform == "darwin":
                    try:
                        subprocess.Popen(["afplay", "/System/Library/Sounds/Tink.aiff"], stderr=subprocess.DEVNULL)
                    except Exception:
                        pass
                elif sys.platform == "win32":
                    try:
                        import winsound
                        winsound.MessageBeep(winsound.MB_ICONASTERISK)
                    except Exception:
                        pass

    def stop(self):
        self.cmd_queue.put(("QUIT", None))


if HAVE_PYOBJC:
    class TrayMenuHandler(NSObject):
        def init(self):
            self = objc.super(TrayMenuHandler, self).init()
            if self is None:
                return None
            self.app = None
            return self

        def toggleWindow_(self, sender):
            if self.app:
                self.app.toggle_window()

        def setPreset_(self, sender):
            if self.app:
                try:
                    val = int(sender.title().replace(" DPI", "").replace("● ", "").strip())
                    self.app.apply_dpi(val)
                except Exception:
                    pass

        def quitApp_(self, sender):
            if self.app:
                self.app.quit_completely()


class Win32TrayIcon:
    """
    Native Win32 System Tray implementation using standard ctypes.
    Zero external pip dependencies on Windows.
    """
    def __init__(self, app: "MXDPIApp"):
        self.app = app
        self.hwnd = None
        self.nid = None
        self.thread = None
        self.running = True
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        try:
            import ctypes
            from ctypes import wintypes

            user32 = ctypes.windll.user32
            shell32 = ctypes.windll.shell32
            kernel32 = ctypes.windll.kernel32

            WM_USER = 0x0400
            WM_TRAY = WM_USER + 20
            WM_COMMAND = 0x0111
            WM_DESTROY = 0x0002
            WM_LBUTTONUP = 0x0202
            WM_RBUTTONUP = 0x0205
            WM_LBUTTONDBLCLK = 0x0203

            NIM_ADD = 0x00000000
            NIM_MODIFY = 0x00000001
            NIM_DELETE = 0x00000002

            NIF_MESSAGE = 0x00000001
            NIF_ICON = 0x00000002
            NIF_TIP = 0x00000004
            NIF_INFO = 0x00000010
            NIIF_INFO = 0x00000001

            class NOTIFYICONDATAW(ctypes.Structure):
                _fields_ = [
                    ("cbSize", wintypes.DWORD),
                    ("hWnd", wintypes.HWND),
                    ("uID", wintypes.UINT),
                    ("uFlags", wintypes.UINT),
                    ("uCallbackMessage", wintypes.UINT),
                    ("hIcon", wintypes.HICON),
                    ("szTip", wintypes.WCHAR * 128),
                    ("dwState", wintypes.DWORD),
                    ("dwStateMask", wintypes.DWORD),
                    ("szInfo", wintypes.WCHAR * 256),
                    ("uTimeoutOrVersion", wintypes.UINT),
                    ("szInfoTitle", wintypes.WCHAR * 64),
                    ("dwInfoFlags", wintypes.DWORD),
                ]

            WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_long, wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM)

            def wnd_proc(hwnd, msg, wparam, lparam):
                if msg == WM_TRAY:
                    if lparam in (WM_LBUTTONUP, WM_LBUTTONDBLCLK):
                        self.app.root.after(0, self.app.toggle_window)
                        return 0
                    elif lparam == WM_RBUTTONUP:
                        self._show_menu(hwnd)
                        return 0
                elif msg == WM_COMMAND:
                    cmd_id = wparam & 0xFFFF
                    if cmd_id == 2001:
                        self.app.root.after(0, self.app.toggle_window)
                    elif cmd_id == 2002:
                        self.app.root.after(0, self.app.quit_completely)
                    elif 400 <= cmd_id <= 4000:
                        self.app.root.after(0, lambda d=cmd_id: self.app.apply_dpi(d))
                    return 0
                elif msg == WM_DESTROY:
                    if self.nid:
                        shell32.Shell_NotifyIconW(NIM_DELETE, ctypes.byref(self.nid))
                    user32.PostQuitMessage(0)
                    return 0
                return user32.DefWindowProcW(hwnd, msg, wparam, lparam)

            self._wnd_proc = WNDPROC(wnd_proc)

            class WNDCLASSEXW(ctypes.Structure):
                _fields_ = [
                    ("cbSize", wintypes.UINT),
                    ("style", wintypes.UINT),
                    ("lpfnWndProc", WNDPROC),
                    ("cbClsExtra", ctypes.c_int),
                    ("cbWndExtra", ctypes.c_int),
                    ("hInstance", wintypes.HINSTANCE),
                    ("hIcon", wintypes.HICON),
                    ("hCursor", wintypes.HANDLE),
                    ("hbrBackground", wintypes.HBRUSH),
                    ("lpszMenuName", wintypes.LPCWSTR),
                    ("lpszClassName", wintypes.LPCWSTR),
                    ("hIconSm", wintypes.HICON),
                ]

            hinst = kernel32.GetModuleHandleW(None)
            class_name = f"MXDPI_Tray_Class_{os.getpid()}"

            wcex = WNDCLASSEXW()
            wcex.cbSize = ctypes.sizeof(WNDCLASSEXW)
            wcex.lpfnWndProc = self._wnd_proc
            wcex.hInstance = hinst
            wcex.lpszClassName = class_name
            user32.RegisterClassExW(ctypes.byref(wcex))

            hwnd = user32.CreateWindowExW(
                0, class_name, "MXDPI_Tray_Window", 0,
                0, 0, 0, 0, 0, 0, hinst, None
            )
            self.hwnd = hwnd

            hicon = user32.LoadIconW(0, 32512)  # IDI_APPLICATION

            nid = NOTIFYICONDATAW()
            nid.cbSize = ctypes.sizeof(NOTIFYICONDATAW)
            nid.hWnd = hwnd
            nid.uID = 1
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP
            nid.uCallbackMessage = WM_TRAY
            nid.hIcon = hicon
            init_dpi = self.app.config.get("current_dpi", 1400)
            nid.szTip = f"Logitech MX: {init_dpi} DPI"

            shell32.Shell_NotifyIconW(NIM_ADD, ctypes.byref(nid))
            self.nid = nid

            msg = wintypes.MSG()
            while self.running and user32.GetMessageW(ctypes.byref(msg), 0, 0, 0) > 0:
                user32.TranslateMessage(ctypes.byref(msg))
                user32.DispatchMessageW(ctypes.byref(msg))
        except Exception as e:
            print(f"[!] Win32 tray error: {e}")

    def _show_menu(self, hwnd):
        try:
            import ctypes
            from ctypes import wintypes
            user32 = ctypes.windll.user32

            MF_STRING = 0x0000
            MF_SEPARATOR = 0x0800
            MF_GRAYED = 0x0001
            MF_CHECKED = 0x0008
            TPM_BOTTOMALIGN = 0x0020
            TPM_RIGHTALIGN = 0x0008

            hmenu = user32.CreatePopupMenu()
            curr_dpi = self.app.config.get("current_dpi", 1400)

            # Header item
            user32.AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 100, f"MX Vertical: {curr_dpi} DPI")
            user32.AppendMenuW(hmenu, MF_SEPARATOR, 0, None)

            # Presets
            presets = self.app.config.get("presets", [1000, 1400, 1800, 2400])
            for p in presets:
                flags = MF_STRING
                if p == curr_dpi:
                    flags |= MF_CHECKED
                user32.AppendMenuW(hmenu, flags, p, f"{p} DPI")

            user32.AppendMenuW(hmenu, MF_SEPARATOR, 0, None)

            # Window toggle
            is_hidden = self.app.root.state() == "withdrawn"
            toggle_label = "Pokaż okno" if is_hidden else "Ukryj okno"
            user32.AppendMenuW(hmenu, MF_STRING, 2001, toggle_label)

            user32.AppendMenuW(hmenu, MF_SEPARATOR, 0, None)
            user32.AppendMenuW(hmenu, MF_STRING, 2002, "Zakończ")

            pt = wintypes.POINT()
            user32.GetCursorPos(ctypes.byref(pt))
            user32.SetForegroundWindow(hwnd)
            user32.TrackPopupMenuEx(hmenu, TPM_RIGHTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, hwnd, None)
            user32.DestroyMenu(hmenu)
        except Exception as e:
            print(f"[!] Win32 menu error: {e}")

    def update_tooltip(self, dpi: int):
        if not self.nid or not self.hwnd:
            return
        try:
            import ctypes
            shell32 = ctypes.windll.shell32
            NIM_MODIFY = 0x00000001
            NIF_TIP = 0x00000004
            self.nid.uFlags = NIF_TIP
            self.nid.szTip = f"Logitech MX: {dpi} DPI"
            shell32.Shell_NotifyIconW(NIM_MODIFY, ctypes.byref(self.nid))
        except Exception:
            pass

    def show_balloon(self, title: str, message: str):
        if not self.nid or not self.hwnd:
            return
        try:
            import ctypes
            shell32 = ctypes.windll.shell32
            NIM_MODIFY = 0x00000001
            NIF_INFO = 0x00000010
            NIIF_INFO = 0x00000001
            self.nid.uFlags = NIF_INFO
            self.nid.szInfo = message[:255]
            self.nid.szInfoTitle = title[:63]
            self.nid.dwInfoFlags = NIIF_INFO
            shell32.Shell_NotifyIconW(NIM_MODIFY, ctypes.byref(self.nid))
        except Exception:
            pass

    def destroy(self):
        self.running = False
        if self.hwnd:
            try:
                import ctypes
                user32 = ctypes.windll.user32
                WM_DESTROY = 0x0002
                user32.PostMessageW(self.hwnd, WM_DESTROY, 0, 0)
            except Exception:
                pass


class MXDPIApp:
    def __init__(self, root: tk.Tk):
        self.root = root
        self.root.title("Logitech MX DPI Manager")
        self.root.geometry("490x650")
        self.root.minsize(460, 600)

        # Load saved configuration
        self.config = load_config()

        # Configure style
        self.setup_styles()

        # Build UI layout
        self.create_widgets()

        # Start single dedicated HID worker thread
        self.worker = HIDController(self)
        self.worker.start()

        # Setup System Tray item (macOS Menu Bar or Windows Notification Area)
        self.setup_system_tray()

        # Handle window close (minimize to tray instead of quitting)
        self.root.protocol("WM_DELETE_WINDOW", self.hide_to_tray)

    def setup_styles(self):
        style = ttk.Style()
        try:
            if sys.platform == "darwin" and "aqua" in style.theme_names():
                style.theme_use("aqua")
            elif sys.platform == "win32" and "vista" in style.theme_names():
                style.theme_use("vista")
            elif "clam" in style.theme_names():
                style.theme_use("clam")
        except Exception:
            pass

        if sys.platform == "darwin":
            self.font_title = ("SF Pro Display", 16, "bold")
            self.font_bold = ("SF Pro Text", 11, "bold")
            self.font_body = ("SF Pro Text", 11)
            self.font_dpi_large = ("SF Pro Display", 26, "bold")
            self.font_status = ("SF Pro Text", 10)
        elif sys.platform == "win32":
            self.font_title = ("Segoe UI", 15, "bold")
            self.font_bold = ("Segoe UI", 10, "bold")
            self.font_body = ("Segoe UI", 10)
            self.font_dpi_large = ("Segoe UI", 26, "bold")
            self.font_status = ("Segoe UI", 9)
        else:
            self.font_title = ("Helvetica", 14, "bold")
            self.font_bold = ("Helvetica", 10, "bold")
            self.font_body = ("Helvetica", 10)
            self.font_dpi_large = ("Helvetica", 24, "bold")
            self.font_status = ("Helvetica", 9)

    def create_widgets(self):
        container = ttk.Frame(self.root, padding="16 12 16 12")
        container.pack(fill=tk.BOTH, expand=True)

        # Header Frame
        header_frame = ttk.Frame(container)
        header_frame.pack(fill=tk.X, pady=(0, 10))

        title_lbl = ttk.Label(header_frame, text="🖱️ Logitech MX DPI", font=self.font_title)
        title_lbl.pack(side=tk.LEFT)

        btn_box = ttk.Frame(header_frame)
        btn_box.pack(side=tk.RIGHT)

        btn_hide_txt = "Schowaj do zasobnika" if sys.platform == "win32" else "Schowaj do menu"
        btn_hide = ttk.Button(btn_box, text=btn_hide_txt, command=self.hide_to_tray)
        btn_hide.pack(side=tk.LEFT, padx=(0, 4))

        self.btn_refresh = ttk.Button(btn_box, text="🔄 Odśwież", command=self.trigger_refresh)
        self.btn_refresh.pack(side=tk.LEFT)

        # -----------------------------------------------------------------
        # Device & Battery Card
        # -----------------------------------------------------------------
        card_dev = ttk.LabelFrame(container, text=" Urządzenie i Stan Baterii ", padding="10")
        card_dev.pack(fill=tk.X, pady=(0, 10))

        self.lbl_dev_name = ttk.Label(card_dev, text="Łączenie z myszą...", font=self.font_bold)
        self.lbl_dev_name.pack(anchor=tk.W)

        self.lbl_conn_type = ttk.Label(card_dev, text="Połączenie: ...", font=self.font_body)
        self.lbl_conn_type.pack(anchor=tk.W, pady=(2, 4))

        bat_frame = ttk.Frame(card_dev)
        bat_frame.pack(fill=tk.X, pady=(2, 0))

        self.lbl_battery = ttk.Label(bat_frame, text="Bateria: --", font=self.font_body)
        self.lbl_battery.pack(side=tk.LEFT)

        self.bat_bar = ttk.Progressbar(bat_frame, length=140, mode="determinate")
        self.bat_bar.pack(side=tk.RIGHT, fill=tk.X, expand=True, padx=(10, 0))

        # -----------------------------------------------------------------
        # DPI Control Card
        # -----------------------------------------------------------------
        card_dpi = ttk.LabelFrame(container, text=" Czułość Sensora (DPI) ", padding="10")
        card_dpi.pack(fill=tk.X, pady=(0, 10))

        dpi_disp_frame = ttk.Frame(card_dpi)
        dpi_disp_frame.pack(fill=tk.X, pady=(0, 4))

        init_dpi = self.config.get("current_dpi", 1400)
        self.lbl_dpi_val = ttk.Label(dpi_disp_frame, text=f"{init_dpi} DPI", font=self.font_dpi_large)
        self.lbl_dpi_val.pack(side=tk.LEFT)

        self.lbl_dpi_default = ttk.Label(dpi_disp_frame, text="(domyślne: 1000 DPI)", font=self.font_status)
        self.lbl_dpi_default.pack(side=tk.LEFT, padx=(10, 0), pady=(10, 0))

        self.dpi_var = tk.IntVar(value=init_dpi)
        self.slider = ttk.Scale(
            card_dpi,
            from_=400,
            to=4000,
            orient=tk.HORIZONTAL,
            variable=self.dpi_var,
            command=self.on_slider_move,
        )
        self.slider.pack(fill=tk.X, pady=(4, 8))
        self.slider.bind("<ButtonRelease-1>", lambda e: self.on_slider_release())

        presets_box = ttk.Frame(card_dpi)
        presets_box.pack(fill=tk.X, pady=(0, 4))

        quick_presets = [800, 1000, 1200, 1400, 1600, 2000, 2400]
        for p in quick_presets:
            btn = ttk.Button(presets_box, text=str(p), width=5, command=lambda val=p: self.apply_dpi(val))
            btn.pack(side=tk.LEFT, expand=True, padx=1)

        # -----------------------------------------------------------------
        # Top Button & Presets Card
        # -----------------------------------------------------------------
        card_btn = ttk.LabelFrame(container, text=" Przycisk na Górze Myszki ", padding="10")
        card_btn.pack(fill=tk.X, pady=(0, 10))

        self.var_button_cycle = tk.BooleanVar(value=self.config.get("top_button_cycle", True))
        chk_cycle = ttk.Checkbutton(
            card_btn,
            text="Górny przycisk przełącza zdefiniowane presety DPI",
            variable=self.var_button_cycle,
            command=self.on_toggle_button_cycle,
        )
        chk_cycle.pack(anchor=tk.W, pady=(0, 4))

        preset_edit_frame = ttk.Frame(card_btn)
        preset_edit_frame.pack(fill=tk.X, pady=(2, 4))

        ttk.Label(preset_edit_frame, text="Presety (po przecinku):", font=self.font_body).pack(side=tk.LEFT)
        preset_str = ", ".join(str(p) for p in self.config.get("presets", [1000, 1400, 1800, 2400]))
        self.ent_presets = ttk.Entry(preset_edit_frame, font=self.font_body)
        self.ent_presets.insert(0, preset_str)
        self.ent_presets.pack(side=tk.LEFT, fill=tk.X, expand=True, padx=(8, 8))

        btn_save_presets = ttk.Button(preset_edit_frame, text="Zapisz", command=self.save_presets_from_entry)
        btn_save_presets.pack(side=tk.RIGHT)

        self.var_notif = tk.BooleanVar(value=self.config.get("show_notifications", True))
        chk_notif = ttk.Checkbutton(
            card_btn,
            text="Wyświetlaj powiadomienie na ekranie przy zmianie DPI",
            variable=self.var_notif,
            command=self.save_current_settings,
        )
        chk_notif.pack(anchor=tk.W, pady=(2, 0))

        # -----------------------------------------------------------------
        # Autostart / Background Daemon Service Card
        # -----------------------------------------------------------------
        card_service = ttk.LabelFrame(container, text=" Autostart w Systemie (LaunchAgent) ", padding="10")
        card_service.pack(fill=tk.X, pady=(0, 10))

        svc_row = ttk.Frame(card_service)
        svc_row.pack(fill=tk.X)

        self.lbl_svc_status = ttk.Label(svc_row, text="Sprawdzanie stanu...", font=self.font_body)
        self.lbl_svc_status.pack(side=tk.LEFT, fill=tk.X, expand=True)

        self.btn_toggle_svc = ttk.Button(svc_row, text="Włącz autostart", command=self.toggle_service)
        self.btn_toggle_svc.pack(side=tk.RIGHT)

        self.update_service_status_ui()

        # -----------------------------------------------------------------
        # Status Bar
        # -----------------------------------------------------------------
        self.lbl_status = ttk.Label(container, text="Inicjalizacja...", font=self.font_status, foreground="#666666")
        self.lbl_status.pack(side=tk.BOTTOM, fill=tk.X, pady=(4, 0))

    def set_status(self, text: str):
        self.lbl_status.config(text=text)

    # -----------------------------------------------------------------
    # System Tray Integration (macOS Menu Bar / Windows Notification Area)
    # -----------------------------------------------------------------
    def setup_system_tray(self):
        if sys.platform == "darwin":
            self.setup_menu_bar_tray()
        elif sys.platform == "win32":
            self.setup_win32_tray()

    def setup_win32_tray(self):
        try:
            self.win_tray = Win32TrayIcon(self)
        except Exception as e:
            print(f"[!] Win32 tray init failed: {e}")
            self.win_tray = None

    def setup_menu_bar_tray(self):
        if not HAVE_PYOBJC:
            return

        self.tray_handler = TrayMenuHandler.alloc().init()
        self.tray_handler.app = self

        self.status_bar = NSStatusBar.systemStatusBar()
        self.status_item = self.status_bar.statusItemWithLength_(-1)

        init_dpi = self.config.get("current_dpi", 1400)
        self.update_tray_title(init_dpi)
        self.rebuild_tray_menu(init_dpi)

    def update_tray_title(self, dpi: int):
        if sys.platform == "darwin":
            if hasattr(self, "status_item") and self.status_item:
                self.status_item.button().setTitle_(f"🖱️ {dpi}")
        elif sys.platform == "win32":
            if hasattr(self, "win_tray") and self.win_tray:
                self.win_tray.update_tooltip(dpi)

    def rebuild_tray_menu(self, current_dpi: int):
        if sys.platform == "darwin":
            if not HAVE_PYOBJC or not hasattr(self, "status_item") or not self.status_item:
                return

            menu = NSMenu.alloc().init()

            # Header item: Device & Battery
            header_title = f"MX Vertical: {current_dpi} DPI"
            item_header = NSMenuItem.alloc().initWithTitle_action_keyEquivalent_(header_title, None, "")
            menu.addItem_(item_header)

            menu.addItem_(NSMenuItem.separatorItem())

            # Presets list
            presets = self.config.get("presets", [1000, 1400, 1800, 2400])
            for p in presets:
                prefix = "● " if p == current_dpi else "   "
                item_p = NSMenuItem.alloc().initWithTitle_action_keyEquivalent_(f"{prefix}{p} DPI", "setPreset:", "")
                item_p.setTarget_(self.tray_handler)
                menu.addItem_(item_p)

            menu.addItem_(NSMenuItem.separatorItem())

            # Toggle Window item
            is_hidden = self.root.state() == "withdrawn"
            toggle_title = "Pokaż okno konfiguracji" if is_hidden else "Ukryj okno"
            item_toggle = NSMenuItem.alloc().initWithTitle_action_keyEquivalent_(toggle_title, "toggleWindow:", "")
            item_toggle.setTarget_(self.tray_handler)
            menu.addItem_(item_toggle)

            menu.addItem_(NSMenuItem.separatorItem())

            # Quit item
            item_quit = NSMenuItem.alloc().initWithTitle_action_keyEquivalent_("Zakończ", "quitApp:", "q")
            item_quit.setTarget_(self.tray_handler)
            menu.addItem_(item_quit)

            self.status_item.setMenu_(menu)
        elif sys.platform == "win32":
            if hasattr(self, "win_tray") and self.win_tray:
                self.win_tray.update_tooltip(current_dpi)

    def hide_to_tray(self):
        self.root.withdraw()
        self.rebuild_tray_menu(self.dpi_var.get())

    def toggle_window(self):
        if self.root.state() == "withdrawn":
            self.root.deiconify()
            self.root.lift()
        else:
            self.root.withdraw()
        self.rebuild_tray_menu(self.dpi_var.get())

    def quit_completely(self):
        if sys.platform == "darwin":
            if hasattr(self, "status_item") and self.status_item:
                self.status_bar.removeStatusItem_(self.status_item)
        elif sys.platform == "win32":
            if hasattr(self, "win_tray") and self.win_tray:
                self.win_tray.destroy()
        if self.worker:
            self.worker.stop()
        self.root.destroy()
        sys.exit(0)

    # -----------------------------------------------------------------
    # Thread-Safe Post Methods (Called from Worker via root.after)
    # -----------------------------------------------------------------
    def post_device_status(self, info: Optional[Dict[str, Any]]):
        def ui_update():
            if not info:
                self.lbl_dev_name.config(text="Nie wykryto myszy Logitech")
                self.lbl_conn_type.config(text="Upewnij się, że mysz jest włączona.")
                self.lbl_battery.config(text="Bateria: --")
                self.bat_bar["value"] = 0
                self.set_status("Brak aktywnego urządzenia HID++.")
                return

            self.lbl_dev_name.config(text=info["name"])
            self.lbl_conn_type.config(text=f"Połączenie: {info['conn']}")

            bat = info["battery"]
            if bat:
                level, status = bat
                status_pl = {
                    "Charging": "Ładowanie",
                    "Discharging": "Rozładowywanie",
                    "Full": "W pełni naładowana",
                    "Almost Full": "Prawie pełna",
                    "Slow Charging": "Wolne ładowanie",
                }.get(status, status)

                if "Charging" in status:
                    self.lbl_battery.config(text=f"Bateria: ⚡ {level}% ({status_pl})")
                    self.bat_bar["value"] = max(level, 8)
                else:
                    icon = "🪫 " if level <= 15 else "🔋 "
                    self.lbl_battery.config(text=f"Bateria: {icon}{level}% ({status_pl})")
                    self.bat_bar["value"] = level
            else:
                self.lbl_battery.config(text="Bateria: Nieobsługiwana")
                self.bat_bar["value"] = 0

            curr = info["current_dpi"]
            default_val = info["default_dpi"]
            self.dpi_var.set(curr)
            self.lbl_dpi_val.config(text=f"{curr} DPI")
            self.lbl_dpi_default.config(text=f"(domyślne: {default_val} DPI)")
            self.set_status(f"Połączono z: {info['name']}")

            self.update_tray_title(curr)
            self.rebuild_tray_menu(curr)

        self.root.after(0, ui_update)

    def post_battery_update(self, bat: Tuple[int, str]):
        def ui_update():
            level, status = bat
            status_pl = {
                "Charging": "Ładowanie",
                "Discharging": "Rozładowywanie",
                "Full": "W pełni naładowana",
                "Almost Full": "Prawie pełna",
                "Slow Charging": "Wolne ładowanie",
            }.get(status, status)

            if "Charging" in status:
                self.lbl_battery.config(text=f"Bateria: ⚡ {level}% ({status_pl})")
                self.bat_bar["value"] = max(level, 8)
            else:
                icon = "🪫 " if level <= 15 else "🔋 "
                self.lbl_battery.config(text=f"Bateria: {icon}{level}% ({status_pl})")
                self.bat_bar["value"] = level

        self.root.after(0, ui_update)

    def post_dpi_applied(self, dpi: int, success: bool):
        def ui_update():
            if success:
                self.set_status(f"Pomyślnie ustawiono {dpi} DPI.")
                self.config["current_dpi"] = dpi
                save_config(self.config)
                self.update_tray_title(dpi)
                self.rebuild_tray_menu(dpi)
            else:
                self.set_status("Błąd: Urządzenie odrzuciło polecenie zmiany DPI.")

        self.root.after(0, ui_update)

    def post_button_cycle_event(self, new_dpi: int):
        def ui_update():
            self.dpi_var.set(new_dpi)
            self.lbl_dpi_val.config(text=f"{new_dpi} DPI")
            self.set_status(f"🔘 [Górny przycisk] Przełączono DPI na {new_dpi}")
            self.update_tray_title(new_dpi)
            self.rebuild_tray_menu(new_dpi)

        self.root.after(0, ui_update)

    # -----------------------------------------------------------------
    # UI Event Handlers
    # -----------------------------------------------------------------
    def on_slider_move(self, value):
        val = int(float(value))
        val = round(val / 50) * 50
        self.dpi_var.set(val)
        self.lbl_dpi_val.config(text=f"{val} DPI")

    def on_slider_release(self):
        val = self.dpi_var.get()
        self.apply_dpi(val)

    def apply_dpi(self, dpi: int):
        self.dpi_var.set(dpi)
        self.lbl_dpi_val.config(text=f"{dpi} DPI")
        self.set_status(f"Stosowanie DPI: {dpi}...")
        self.worker.cmd_queue.put(("SET_DPI", dpi))

    def trigger_refresh(self):
        self.set_status("Odświeżanie parametrów myszy...")
        self.worker.cmd_queue.put(("REFRESH", None))
        self.update_service_status_ui()

    def on_toggle_button_cycle(self):
        enable = self.var_button_cycle.get()
        self.config["top_button_cycle"] = enable
        save_config(self.config)
        self.worker.cmd_queue.put(("UPDATE_DIVERT", enable))
        self.set_status(f"Górny przycisk: {'Włączony' if enable else 'Wyłączony'}")

    def save_presets_from_entry(self):
        raw = self.ent_presets.get()
        try:
            new_presets = [int(x.strip()) for x in raw.split(",") if x.strip()]
            if not new_presets:
                raise ValueError("Lista presetów nie może być pusta.")
            self.config["presets"] = new_presets
            save_config(self.config)
            self.set_status(f"Zapisano presety: {new_presets}")
            self.rebuild_tray_menu(self.dpi_var.get())
            messagebox.showinfo("Sukces", f"Zapisano presety:\n{new_presets}")
        except Exception as e:
            messagebox.showerror("Błąd", f"Nieprawidłowy format presetów: {e}")

    def save_current_settings(self):
        self.config["show_notifications"] = self.var_notif.get()
        save_config(self.config)
        self.set_status("Zapisano ustawienia powiadomień.")

    def update_service_status_ui(self):
        installed, running = is_service_installed()
        system = platform.system()
        svc_name = "LaunchAgent" if system == "Darwin" else ("Startup Registry" if system == "Windows" else "systemd")
        if running:
            self.lbl_svc_status.config(text=f"🟢 Aktywna ({svc_name})", foreground="#008800")
            self.btn_toggle_svc.config(text="Wyłącz autostart")
        elif installed:
            self.lbl_svc_status.config(text=f"🟡 Zainstalowana ({svc_name})", foreground="#AA6600")
            self.btn_toggle_svc.config(text="Wyłącz autostart")
        else:
            self.lbl_svc_status.config(text="⚪ Wyłączona (uruchamianie ręczne)", foreground="#666666")
            self.btn_toggle_svc.config(text="Włącz autostart")

    def toggle_service(self):
        installed, running = is_service_installed()
        system = platform.system()
        svc_name = "LaunchAgent" if system == "Darwin" else ("Startup Registry" if system == "Windows" else "systemd")
        if installed or running:
            class DummyArgs:
                pass
            cmd_uninstall(DummyArgs())
            self.set_status(f"Odinstalowano usługę autostartu ({svc_name}).")
        else:
            class DummyArgs:
                dpi = self.dpi_var.get()
            cmd_install(DummyArgs())
            self.set_status(f"Zainstalowano i włączono usługę autostartu ({svc_name}).")

        self.update_service_status_ui()


def main():
    root = tk.Tk()
    app = MXDPIApp(root)
    root.mainloop()


if __name__ == "__main__":
    main()
