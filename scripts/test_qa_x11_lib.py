"""Tests for scripts/qa/x11-lib.sh, with stand-ins for compare and xmodmap,
and rules every QA script keeps."""

import os
import re
import subprocess
from pathlib import Path

import pytest

SCRIPTS = Path(__file__).resolve().parent
LIB = SCRIPTS / "qa" / "x11-lib.sh"


def run(tmp_path: Path, tool: str, body: str, call: str) -> subprocess.CompletedProcess:
    stand_in = tmp_path / tool
    stand_in.write_text(f"#!/bin/sh\n{body}\n")
    stand_in.chmod(0o755)
    return subprocess.run(
        ["bash", "-c", f'set -euo pipefail; . "{LIB}"; {call}'],
        env={**os.environ, "PATH": f"{tmp_path}:{os.environ['PATH']}"},
        capture_output=True,
        text=True,
    )


@pytest.mark.parametrize(
    "printed, status, pixels",
    [
        ("0", 0, "0"),  # ImageMagick 6, same
        ("316721", 1, "316721"),  # ImageMagick 6, different
        ("0 (0)", 0, "0"),  # ImageMagick 7.1, same
        ("316721 (0.845943)", 1, "316721"),  # ImageMagick 7.1, different
        ("1.024e+06 (1)", 1, "1024000"),
    ],
)
def test_the_pixel_count_is_read_from_every_output_form(tmp_path, printed, status, pixels):
    result = run(tmp_path, "compare", f"printf '%s' '{printed}' >&2; exit {status}", "ae_pixels a b")
    assert (result.returncode, result.stdout.strip()) == (0, pixels)


@pytest.mark.parametrize("printed, status", [("unable to open image", 2), ("nonsense", 1)])
def test_a_failed_comparison_is_not_a_pixel_count(tmp_path, printed, status):
    result = run(tmp_path, "compare", f"echo '{printed}' >&2; exit {status}", "ae_pixels a b")
    assert (result.returncode, result.stdout) == (2, "")


def test_the_keycode_of_a_function_key(tmp_path):
    keymap = (
        "echo 'keycode  68 = F2 F2 XF86Switch_VT_2'\n"
        "echo 'keycode  69 = F3 F3 XF86Switch_VT_3'"
    )
    assert run(tmp_path, "xmodmap", keymap, "keycode_of F3").stdout == "69\n"
    assert run(tmp_path, "xmodmap", keymap, "keycode_of F9").returncode == 1


def test_no_script_reads_compare_output_by_itself():
    offenders = [
        str(path.relative_to(SCRIPTS))
        for path in SCRIPTS.rglob("*.sh")
        if path != LIB and "compare -metric" in path.read_text()
    ]
    assert offenders == []


# `check "... $(cmd)" $?` gives check the status of cmd, not of the line before,
# so it passes whatever happened. `$((...))` is arithmetic and leaves $? alone.
LOST_STATUS = re.compile(r'\bcheck\s+".*\$\((?!\().*"[ \t]+"?\$\?"?[ \t]*(#.*)?$', re.MULTILINE)


def lost_statuses(script: str) -> list[str]:
    joined = script.replace("\\\n", " ")
    return [match.group(0) for match in LOST_STATUS.finditer(joined)]


@pytest.mark.parametrize(
    "script, lost",
    [
        ('check "it says why: $(head -n 1 "$log")" $?', 1),
        ('[ -n "$x" ]; check "it says $(cat f)" "$?"  # why', 1),
        ('check "it says $(cat f)" \\\n  $?', 1),
        ('check "it says $(cat f)" "$rc"', 0),
        ('check "it exits 3 (status $status)" $?', 0),
        ('check "waited $((B - A)) s" $?', 0),
        ('check "it says $(cat f)" \\\n  "$(grep -q x f; echo $?)"', 0),
    ],
)
def test_a_lost_status_is_recognised(script, lost):
    assert len(lost_statuses(script)) == lost


def test_no_check_takes_a_status_its_own_message_replaces():
    offenders = [
        f"{path.relative_to(SCRIPTS)}: {line}"
        for path in sorted(SCRIPTS.rglob("*.sh"))
        for line in lost_statuses(path.read_text())
    ]
    assert offenders == []
