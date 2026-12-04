#!/usr/bin/env python3
"""Map a small override-redirect window (what a toast or popup is) and keep it
open for a few seconds. Used by lock-runtime.sh to cover the lock screen.
Needs libX11 only, through ctypes."""
import ctypes
import ctypes.util
import sys
import time

lib = ctypes.util.find_library("X11")
if not lib:
    sys.exit("libX11 not found")
x11 = ctypes.CDLL(lib)
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XCreateSimpleWindow.restype = ctypes.c_ulong
x11.XCreateSimpleWindow.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
    ctypes.c_uint, ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong,
]


class SetWindowAttributes(ctypes.Structure):
    # The layout of XSetWindowAttributes in Xlib.h.
    _fields_ = [
        ("background_pixmap", ctypes.c_ulong),
        ("background_pixel", ctypes.c_ulong),
        ("border_pixmap", ctypes.c_ulong),
        ("border_pixel", ctypes.c_ulong),
        ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int),
        ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong),
        ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int),
        ("event_mask", ctypes.c_long),
        ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int),
        ("colormap", ctypes.c_ulong),
        ("cursor", ctypes.c_ulong),
    ]


display = x11.XOpenDisplay(None)
if not display:
    sys.exit("cannot open the display")
root = x11.XDefaultRootWindow(display)
window = x11.XCreateSimpleWindow(display, root, 200, 200, 300, 120, 0, 0, 0xFF0000)
attributes = SetWindowAttributes()
attributes.override_redirect = 1
x11.XChangeWindowAttributes.argtypes = [
    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.POINTER(SetWindowAttributes)]
x11.XChangeWindowAttributes(display, window, 1 << 9, ctypes.byref(attributes))  # CWOverrideRedirect
x11.XMapRaised.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XMapRaised(display, window)
x11.XFlush.argtypes = [ctypes.c_void_p]
x11.XFlush(display)
print(hex(window), flush=True)
time.sleep(float(sys.argv[1]) if len(sys.argv) > 1 else 5)
