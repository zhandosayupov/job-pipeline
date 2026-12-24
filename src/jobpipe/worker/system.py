"""Being a good guest on the owner's laptop (ADR 0006): low priority, and optional gates (`--ac-only`,
`--min-idle N`) to work only on AC power or while the owner is away. Windows APIs via ctypes; no-ops elsewhere."""
from __future__ import annotations

import contextlib
import os
import sys


def lower_priority() -> None:
    if sys.platform == "win32":
        import ctypes

        below_normal = 0x00004000
        ctypes.windll.kernel32.SetPriorityClass(ctypes.windll.kernel32.GetCurrentProcess(), below_normal)
    else:
        with contextlib.suppress(OSError):
            os.nice(10)


def on_ac_power() -> bool:
    if sys.platform != "win32":
        return True
    import ctypes

    class SystemPowerStatus(ctypes.Structure):
        _fields_ = [("ACLineStatus", ctypes.c_byte), ("BatteryFlag", ctypes.c_byte),
                    ("BatteryLifePercent", ctypes.c_byte), ("SystemStatusFlag", ctypes.c_byte),
                    ("BatteryLifeTime", ctypes.c_ulong), ("BatteryFullLifeTime", ctypes.c_ulong)]

    st = SystemPowerStatus()
    if not ctypes.windll.kernel32.GetSystemPowerStatus(ctypes.byref(st)):
        return True
    return st.ACLineStatus != 0  # 1 = online, 255 = unknown (desktops): treat as powered


def idle_seconds() -> float:
    if sys.platform != "win32":
        return 1e9
    import ctypes

    class LastInputInfo(ctypes.Structure):
        _fields_ = [("cbSize", ctypes.c_uint), ("dwTime", ctypes.c_uint)]

    info = LastInputInfo()
    info.cbSize = ctypes.sizeof(info)
    if not ctypes.windll.user32.GetLastInputInfo(ctypes.byref(info)):
        return 0.0
    return (ctypes.windll.kernel32.GetTickCount() - info.dwTime) / 1000.0


_ES_CONTINUOUS, _ES_SYSTEM_REQUIRED = 0x80000000, 0x00000001


def _set_execution_state(flags: int) -> int:
    """Windows' SetThreadExecutionState (per calling thread); 0 where it does not exist or failed."""
    if sys.platform != "win32":
        return 0
    import ctypes

    kernel32 = ctypes.windll.kernel32
    kernel32.SetThreadExecutionState.argtypes = [ctypes.c_uint32]
    kernel32.SetThreadExecutionState.restype = ctypes.c_uint32
    return int(kernel32.SetThreadExecutionState(flags))


@contextlib.contextmanager
def keep_awake():
    """The laptop does not go to sleep on its idle timer while a task runs (Windows; nothing elsewhere). The owner's
    laptop is in connected standby most of the time: each entry cut Edge's debugging socket and the link to the VM under
    a running task (2026-12-13, 03:13 to 03:46 UTC: 16 browser and connection errors in 30 minutes, every one at a
    standby entry or exit). The request is the task's own: it ends with it, the lid and the power button still sleep
    the machine, and the display may still turn off."""
    held = _set_execution_state(_ES_CONTINUOUS | _ES_SYSTEM_REQUIRED) != 0
    try:
        yield
    finally:
        if held:
            _set_execution_state(_ES_CONTINUOUS)


# --- the worker's Edge windows ------------------------------------------------------------------------------------
# A background process may not take the foreground on Windows. When Edge asks for it anyway (a new tab, a tab
# brought to the front for the owner) the window is not raised: its taskbar button turns orange and stays so until
# the owner clicks it, hours later (2026-12-13: "what is this orange thing"). So the window is raised by hand, above the
# others but without activation (nothing steals the keyboard focus), and the flash is cleared.

HIDDEN_LEFT = -10000        # a window left of this is one the worker keeps off the screen
_SWP_NOSIZE, _SWP_NOMOVE, _SWP_NOACTIVATE = 0x0001, 0x0002, 0x0010
_WS_EX_TOPMOST, _GWL_EXSTYLE = 0x00000008, -20
_Window = tuple[int, str, tuple[int, int, int, int]]


def _user32():
    import ctypes
    from ctypes import wintypes

    u = ctypes.WinDLL("user32", use_last_error=True)
    u.SetWindowPos.argtypes = [wintypes.HWND, wintypes.HWND, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
                               wintypes.UINT]
    u.GetWindowLongW.argtypes = [wintypes.HWND, ctypes.c_int]
    return u


def _edge_windows() -> list[_Window]:
    """The visible top-level Edge windows: (handle, title, (left, top, right, bottom)). Windows only."""
    if sys.platform != "win32":
        return []
    import ctypes
    from ctypes import wintypes

    u = _user32()
    found: list[_Window] = []

    def each(hwnd, _):
        if u.IsWindowVisible(hwnd):
            name = ctypes.create_unicode_buffer(64)
            u.GetClassNameW(hwnd, name, 64)
            if name.value == "Chrome_WidgetWin_1":
                title = ctypes.create_unicode_buffer(u.GetWindowTextLengthW(hwnd) + 1)
                u.GetWindowTextW(hwnd, title, len(title))
                if "Edge" in title.value:
                    r = wintypes.RECT()
                    u.GetWindowRect(hwnd, ctypes.byref(r))
                    found.append((int(hwnd), title.value, (r.left, r.top, r.right, r.bottom)))
        return True

    u.EnumWindows(ctypes.WINFUNCTYPE(ctypes.c_bool, wintypes.HWND, wintypes.LPARAM)(each), 0)
    return found


def _is_topmost(hwnd: int) -> bool:
    return bool(_user32().GetWindowLongW(hwnd, _GWL_EXSTYLE) & _WS_EX_TOPMOST)


def _set_topmost(hwnd: int, on: bool) -> None:
    """Above every other window (or back among them) without activating it, moving it or resizing it."""
    _user32().SetWindowPos(hwnd, -1 if on else -2, 0, 0, 0, 0, _SWP_NOMOVE | _SWP_NOSIZE | _SWP_NOACTIVATE)


def _stop_flash(hwnd: int) -> None:
    import ctypes
    from ctypes import wintypes

    class FlashInfo(ctypes.Structure):
        _fields_ = [("cbSize", wintypes.UINT), ("hwnd", wintypes.HWND), ("dwFlags", wintypes.DWORD),
                    ("uCount", wintypes.UINT), ("dwTimeout", wintypes.DWORD)]

    _user32().FlashWindowEx(ctypes.byref(FlashInfo(ctypes.sizeof(FlashInfo), hwnd, 0, 0, 0)))   # 0 = FLASHW_STOP


def raise_window(left: int, top: int, slack: int = 24) -> int:
    """The Edge windows whose top-left corner is at (left, top): above everything, no focus taken, no flash.
    Returns how many (0 when the platform or the window is not found: the window is then only on the screen)."""
    n = 0
    for hwnd, _title, rect in _edge_windows():
        if abs(rect[0] - left) <= slack and abs(rect[1] - top) <= slack:
            _set_topmost(hwnd, True)
            _stop_flash(hwnd)
            n += 1
    return n


def calm_taskbar() -> int:
    """The windows the worker keeps off the screen must never draw attention: clear their orange flash and any
    leftover top-most flag from a window that was shown. Cheap, so the browser host runs it every few seconds."""
    n = 0
    for hwnd, _title, rect in _edge_windows():
        if rect[0] < HIDDEN_LEFT:
            if _is_topmost(hwnd):
                _set_topmost(hwnd, False)
            _stop_flash(hwnd)
            n += 1
    return n
