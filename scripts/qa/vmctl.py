#!/usr/bin/env python3
"""vmctl.py: drive a running QEMU VM through its QMP socket, like a person at the screen.

Used by the VM review (see docs/vm-review.md): the reviewer sees the screen only
through `screenshot` and acts only through key, type and pointer commands, so what it
reports is what a user could do. Nothing here reads guest memory or files.

    vmctl.py [--sock PATH] screenshot OUT.png
    vmctl.py key ctrl-alt-t          one chord, or several separated by spaces
    vmctl.py type "echo hello"       types text on a US layout; "\\n" presses Enter
    vmctl.py move X Y                absolute pointer position in screen pixels
    vmctl.py click X Y [left|right|middle]
    vmctl.py dblclick X Y
    vmctl.py drag X1 Y1 X2 Y2
    vmctl.py scroll X Y up|down [N]
    vmctl.py wait SECONDS

The socket defaults to $VM_QMP, then ./vm/qmp.sock. The screen size comes from the
first screenshot (or --size WxH) so that pixel coordinates match the screenshots.
"""
import argparse
import json
import os
import socket
import struct
import sys
import time

ABS_MAX = 0x7FFF

# characters that need shift on a US layout, mapped to the unshifted key
SHIFTED = {
    "!": "1", "@": "2", "#": "3", "$": "4", "%": "5", "^": "6", "&": "7", "*": "8",
    "(": "9", ")": "0", "_": "minus", "+": "equal", "{": "bracket_left",
    "}": "bracket_right", "|": "backslash", ":": "semicolon", '"': "apostrophe",
    "<": "comma", ">": "dot", "?": "slash", "~": "grave_accent",
}
PLAIN = {
    " ": "spc", "\n": "ret", "\t": "tab", "-": "minus", "=": "equal",
    "[": "bracket_left", "]": "bracket_right", "\\": "backslash", ";": "semicolon",
    "'": "apostrophe", ",": "comma", ".": "dot", "/": "slash", "`": "grave_accent",
}
NAMES = {
    "enter": "ret", "return": "ret", "esc": "esc", "escape": "esc", "space": "spc",
    "backspace": "backspace", "tab": "tab", "delete": "delete", "del": "delete",
    "home": "home", "end": "end", "pageup": "pgup", "pagedown": "pgdn",
    "up": "up", "down": "down", "left": "left", "right": "right",
    "ctrl": "ctrl", "control": "ctrl", "alt": "alt", "shift": "shift",
    "super": "meta_l", "meta": "meta_l", "win": "meta_l", "menu": "menu",
}


class Qmp:
    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(30)
        self.sock.connect(path)
        self.buf = b""
        self._read()  # greeting
        self.call("qmp_capabilities")

    def _read(self):
        while True:
            while b"\n" in self.buf:
                line, self.buf = self.buf.split(b"\n", 1)
                if line.strip():
                    msg = json.loads(line)
                    if "event" in msg:
                        continue
                    return msg
            chunk = self.sock.recv(65536)
            if not chunk:
                raise SystemExit("vmctl: the VM closed the QMP socket")
            self.buf += chunk

    def call(self, command, **arguments):
        message = {"execute": command}
        if arguments:
            message["arguments"] = arguments
        self.sock.sendall((json.dumps(message) + "\n").encode())
        reply = self._read()
        if "error" in reply:
            raise SystemExit(f"vmctl: {command}: {reply['error'].get('desc')}")
        return reply.get("return")


def png_size(path):
    with open(path, "rb") as handle:
        head = handle.read(24)
    return struct.unpack(">II", head[16:24])


def screenshot(qmp, out):
    out = os.path.abspath(out)
    qmp.call("screendump", filename=out, format="png")
    for _ in range(50):
        if os.path.exists(out) and os.path.getsize(out) > 0:
            time.sleep(0.1)
            return png_size(out)
        time.sleep(0.1)
    raise SystemExit("vmctl: no screenshot was written")


def screen_size(qmp, override):
    if override:
        w, h = override.lower().split("x")
        return int(w), int(h)
    tmp = f"/tmp/vmctl-size-{os.getpid()}.png"
    size = screenshot(qmp, tmp)
    os.unlink(tmp)
    return size


def send_key(qmp, chord):
    keys = []
    for part in chord.lower().split("-") if chord != "-" else ["minus"]:
        keys.append(NAMES.get(part, part))
    qmp.call("send-key", keys=[{"type": "qcode", "data": k} for k in keys], **{"hold-time": 40})
    time.sleep(0.06)


def type_text(qmp, text):
    text = text.replace("\\n", "\n")
    for ch in text:
        if ch.isalpha() and ch.isascii():
            key = ch.lower()
            send_key(qmp, ("shift-" if ch.isupper() else "") + key)
        elif ch.isdigit():
            send_key(qmp, ch)
        elif ch in SHIFTED:
            send_key(qmp, "shift-" + SHIFTED[ch])
        elif ch in PLAIN:
            send_key(qmp, PLAIN[ch])
        else:
            raise SystemExit(f"vmctl: cannot type {ch!r}")


def pointer(qmp, size, x, y):
    w, h = size
    ax = max(0, min(ABS_MAX, round(x * ABS_MAX / max(1, w - 1))))
    ay = max(0, min(ABS_MAX, round(y * ABS_MAX / max(1, h - 1))))
    qmp.call("input-send-event", events=[
        {"type": "abs", "data": {"axis": "x", "value": ax}},
        {"type": "abs", "data": {"axis": "y", "value": ay}},
    ])
    time.sleep(0.05)


def button(qmp, name, down):
    qmp.call("input-send-event", events=[{"type": "btn", "data": {"down": down, "button": name}}])
    time.sleep(0.05)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--sock", default=os.environ.get("VM_QMP", "vm/qmp.sock"))
    parser.add_argument("--size", default=os.environ.get("VM_SIZE"))
    parser.add_argument("command")
    parser.add_argument("args", nargs="*")
    args = parser.parse_args()
    if args.command == "wait":
        time.sleep(float(args.args[0]))
        return
    qmp = Qmp(args.sock)
    c, a = args.command, args.args
    if c == "screenshot":
        w, h = screenshot(qmp, a[0])
        print(f"{a[0]} {w}x{h}")
    elif c == "key":
        for chord in a:
            send_key(qmp, chord)
    elif c == "type":
        type_text(qmp, " ".join(a))
    else:
        size = screen_size(qmp, args.size)
        if c == "move":
            pointer(qmp, size, int(a[0]), int(a[1]))
        elif c in ("click", "dblclick"):
            pointer(qmp, size, int(a[0]), int(a[1]))
            name = a[2] if len(a) > 2 else "left"
            for _ in range(2 if c == "dblclick" else 1):
                button(qmp, name, True)
                button(qmp, name, False)
        elif c == "drag":
            pointer(qmp, size, int(a[0]), int(a[1]))
            button(qmp, "left", True)
            steps = 12
            for i in range(1, steps + 1):
                pointer(qmp, size, int(a[0]) + (int(a[2]) - int(a[0])) * i // steps,
                        int(a[1]) + (int(a[3]) - int(a[1])) * i // steps)
            button(qmp, "left", False)
        elif c == "scroll":
            pointer(qmp, size, int(a[0]), int(a[1]))
            name = "wheel-up" if a[2] == "up" else "wheel-down"
            for _ in range(int(a[3]) if len(a) > 3 else 3):
                button(qmp, name, True)
                button(qmp, name, False)
        else:
            raise SystemExit(f"vmctl: unknown command {c}")


if __name__ == "__main__":
    sys.exit(main())
