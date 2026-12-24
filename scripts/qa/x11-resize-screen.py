"""Set the X screen size, as plugging in or changing a display does.

    x11-resize-screen.py WIDTH HEIGHT

The outputs are turned off first, because a screen cannot be made smaller
than its mode. The server must not reset when this client leaves (-noreset).
The size cannot exceed the one the X server started with.
"""
import ctypes as c
import ctypes.util
import sys

x = c.CDLL(ctypes.util.find_library("X11"))
r = c.CDLL(ctypes.util.find_library("Xrandr"))


class Resources(c.Structure):
    _fields_ = [("timestamp", c.c_ulong), ("config_timestamp", c.c_ulong),
                ("ncrtc", c.c_int), ("crtcs", c.POINTER(c.c_ulong))]


x.XOpenDisplay.restype = c.c_void_p
x.XDefaultRootWindow.argtypes = [c.c_void_p]
x.XDefaultRootWindow.restype = c.c_ulong
x.XSync.argtypes = [c.c_void_p, c.c_int]
r.XRRGetScreenResources.argtypes = [c.c_void_p, c.c_ulong]
r.XRRGetScreenResources.restype = c.POINTER(Resources)
r.XRRSetCrtcConfig.argtypes = [c.c_void_p, c.POINTER(Resources), c.c_ulong, c.c_ulong,
                               c.c_int, c.c_int, c.c_ulong, c.c_ushort, c.c_void_p, c.c_int]
r.XRRSetScreenSize.argtypes = [c.c_void_p, c.c_ulong] + [c.c_int] * 4

display = x.XOpenDisplay(None)
root = x.XDefaultRootWindow(display)
width, height = int(sys.argv[1]), int(sys.argv[2])
resources = r.XRRGetScreenResources(display, root)
for index in range(resources.contents.ncrtc):
    r.XRRSetCrtcConfig(display, resources, resources.contents.crtcs[index], 0, 0, 0, 0, 1, None, 0)
r.XRRSetScreenSize(display, root, width, height, width * 254 // 960, height * 254 // 960)
x.XSync(display, 0)
