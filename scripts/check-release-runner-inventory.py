from __future__ import annotations

import argparse
import hashlib
import json
import re
import stat
import sys
from pathlib import Path
from typing import Any


MANIFEST_RELATIVE_PATH = Path("qa/release-runner-inventory.json")
RUNNER_RELATIVE_PATH = Path("scripts/run-release-qa.sh")
GATE_ID = re.compile(r"[a-z][a-z0-9]*(?:-[a-z0-9]+)*")
GATE_LABEL = re.compile(r"[A-Za-z0-9][A-Za-z0-9 -]*")
RUNNER_PATH = re.compile(r"scripts/[A-Za-z0-9][A-Za-z0-9._-]*\.sh")
SHA256 = re.compile(r"[a-f0-9]{64}")
GATE_CALLS_MARKER = "__REQUIRED_GATE_CALLS__"
REQUIRED_RUNNER_SCRIPTS = (
    (
        "clean-install",
        "scripts/run-clean-install-qa.sh",
        "dd1d2d37dc1431f03d5f3d01f23ad58554020e471106ce028b49c5f82eaec43b",
    ),
    (
        "catalogue",
        "scripts/run-catalogue-qa.sh",
        "4e4a0da681968e8f3891f26a939d0c88f38f6f771151443cd42a6bf8be3a7137",
    ),
    (
        "virtual-services",
        "scripts/run-virtual-services-qa.sh",
        "b2b7a20211db1decabe20c68504bcf30c7a0a9e85fc4a91a44f44aea263d2b9c",
    ),
    (
        "settings-services",
        "scripts/run-settings-service-qa.sh",
        "0649eb34278d83560f6b8dfa2faead832b44290ca4c49c8f9249003e349591c7",
    ),
    (
        "multimonitor",
        "scripts/run-multimonitor-qa.sh",
        "8d66fcf345aeae2a589d57c4132100787d52f662fb9def9d72556f56eaf4892c",
    ),
    (
        "resolution",
        "scripts/run-resolution-qa.sh",
        "f93d98c9ba539aaf10b610f63a9dd9380a804b856073e0d3b4a0496223e1f245",
    ),
    (
        "recovery",
        "scripts/run-recovery-qa.sh",
        "082bb1771de548bf25cf6b13ba8eac272567ea4edfb8fe46c5872d53ff5c1aac",
    ),
    (
        "security-failure",
        "scripts/run-security-failure-qa.sh",
        "281572f07c96a31b4e3d90bae508419c7fb83c2c3b97aff75c93dd6073552e50",
    ),
    (
        "session-performance",
        "scripts/benchmark-x11-session.sh",
        "6c6d41734e008291a59e022c25273c312ca460de79c48a93cdd173001affed33",
    ),
    (
        "accessibility-tree",
        "scripts/run-atspi-qa.sh",
        "7b78065feddd8a77277bb90c2f3546c29abcabaf06c7ad233cf9bc7020ae8fdc",
    ),
    (
        "debian-package",
        "scripts/run-debian-package-qa.sh",
        "d7ec672e99e9d58f9a09ce31294123a6ab79ec77515ab4d8ef755fb2b929f7f2",
    ),
    (
        "package-repositories",
        "scripts/generate-package-repos.sh",
        "a3287841c29389aa7937d1b454e185d61831f4b09d2493efc579f6d686167f60",
    ),
    (
        "canonical-visual",
        "scripts/run-canonical-visual-qa.sh",
        "1fb9502df88f3b33fd198b89c0c765f9376a6bb12fe30e861ab69b72c6b26ca2",
    ),
)
CORE_GATE_CALLS = (
    'run_gate "Required release runner inventory" python3 '
    'scripts/check-release-runner-inventory.py --root "$REPO_ROOT"',
    'run_gate "Rust formatting" cargo fmt --all -- --check',
    'run_gate "Workspace Clippy" bash -c '
    "'cargo clippy --workspace --all-targets --locked -- -D warnings'",
    'run_gate "Workspace tests" cargo test --workspace --locked',
)
EXPECTED_RUNNER_TEMPLATE = r'''#!/usr/bin/env bash
# SLOPOS-I release evidence runner.
# This script executes objective gates and records their results. It does not
# assign product-readiness or visual scores to itself; docs/CONTRACT.md Part II owns that audit.
set -Eeuo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

SOURCE_SHA="${SOURCE_SHA:-$(git rev-parse HEAD 2>/dev/null || printf '%s' unknown)}"
STARTED_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
OUT_DIR="$REPO_ROOT/artifacts/qa/release"
REPORT_FILE="$OUT_DIR/report.md"
mkdir -p "$OUT_DIR"
# Never let an interrupted run leave a previous report looking current.
rm -f "$REPORT_FILE"

PASS_COUNT=0
TOTAL_COUNT=0
CURRENT_GATE=""

run_gate() {
  local name="$1"
  shift
  TOTAL_COUNT=$((TOTAL_COUNT + 1))
  CURRENT_GATE="$name"
  printf '\n>>> %s\n' "$name"
  "$@"
  PASS_COUNT=$((PASS_COUNT + 1))
  printf 'PASS: %s\n' "$name"
}

on_error() {
  local status=$?
  {
    printf '# SLOPOS-I Release QA Evidence\n\n'
    printf -- '- Source commit: `%s`\n' "$SOURCE_SHA"
    printf -- '- Started: %s\n' "$STARTED_UTC"
    printf -- '- Finished: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf -- '- Result: **FAIL**\n'
    printf -- '- Failed gate: `%s`\n' "$CURRENT_GATE"
    printf -- '- Completed gates: %d / %d attempted\n' "$PASS_COUNT" "$TOTAL_COUNT"
    printf '\nThis report is execution evidence only. It is not a product-readiness score.\n'
  } > "$REPORT_FILE"
  cat "$REPORT_FILE"
  exit "$status"
}
trap on_error ERR

printf 'SLOPOS-I release QA\nSource: %s\n' "$SOURCE_SHA"

__REQUIRED_GATE_CALLS__

FINISHED_UTC="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
cat > "$REPORT_FILE" <<EOF
# SLOPOS-I Release QA Evidence

- Source commit: \`$SOURCE_SHA\`
- Started: $STARTED_UTC
- Finished: $FINISHED_UTC
- Result: **PASS**
- Objective gates completed: **$PASS_COUNT / $TOTAL_COUNT**

All commands selected by this runner completed successfully. This report is execution evidence only; it does **not** prove consumer release readiness, cross-architecture support, package-repository availability, hardware compatibility or a visual-quality score.

Visual screenshots, when captured, are stored under \`artifacts/qa/canonical-visual/\` for independent review.
EOF

cat "$REPORT_FILE"
printf '\nRELEASE_QA_EVIDENCE_OK\n'
'''


def render_expected_runner(runners: list[tuple[str, str]]) -> str:
    gate_calls = "\n".join(CORE_GATE_CALLS)
    if runners:
        manifest_calls = "\n".join(
            f'run_gate "{label}" bash {script}' for label, script in runners
        )
        gate_calls += "\n\n" + manifest_calls
    return EXPECTED_RUNNER_TEMPLATE.replace(
        GATE_CALLS_MARKER, gate_calls
    )


def reject_duplicate_json_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON object key {key!r}")
        result[key] = value
    return result


def validate_release_runner_inventory(root: Path) -> list[str]:
    root = root.resolve(strict=True)
    manifest_path = root / MANIFEST_RELATIVE_PATH
    runner_path = root / RUNNER_RELATIVE_PATH
    manifest: Any = json.loads(
        manifest_path.read_text(encoding="utf-8"),
        object_pairs_hook=reject_duplicate_json_keys,
    )
    runner_source = runner_path.read_text(encoding="utf-8")
    errors: set[str] = set()

    if not isinstance(manifest, dict):
        return ["release runner inventory must be a JSON object"]
    if set(manifest) != {"schema_version", "runners"}:
        errors.add(
            "release runner inventory must contain only schema_version and runners"
        )
    if type(manifest.get("schema_version")) is not int or manifest.get(
        "schema_version"
    ) != 1:
        errors.add("release runner inventory schema_version must be 1")

    runner_entries = manifest.get("runners")
    if not isinstance(runner_entries, list) or not runner_entries:
        return sorted(
            errors | {"release runner inventory runners must be a non-empty list"}
        )

    actual_required_runners = [
        (entry.get("id"), entry.get("script"), entry.get("sha256"))
        for entry in runner_entries
        if isinstance(entry, dict)
    ]
    if actual_required_runners != list(REQUIRED_RUNNER_SCRIPTS):
        errors.add(
            "release runner inventory must match the required runner set, order, "
            "and sha256 values"
        )

    seen_ids: set[str] = set()
    seen_scripts: set[str] = set()
    expected_calls: list[tuple[str, str]] = []
    for index, entry in enumerate(runner_entries):
        if not isinstance(entry, dict) or set(entry) != {
            "id",
            "label",
            "script",
            "sha256",
        }:
            errors.add(
                f"runner entry {index} must contain id, label, script, and sha256"
            )
            continue

        gate_id = entry["id"]
        label = entry["label"]
        script = entry["script"]
        script_sha256 = entry["sha256"]
        if not isinstance(gate_id, str) or GATE_ID.fullmatch(gate_id) is None:
            errors.add(f"runner entry {index} has an invalid id")
        elif gate_id in seen_ids:
            errors.add(f"release runner inventory repeats id {gate_id!r}")
        else:
            seen_ids.add(gate_id)

        valid_label = (
            isinstance(label, str)
            and label == label.strip()
            and GATE_LABEL.fullmatch(label) is not None
        )
        if not valid_label:
            errors.add(f"runner entry {index} has an invalid label")

        valid_sha256 = (
            isinstance(script_sha256, str)
            and SHA256.fullmatch(script_sha256) is not None
        )
        if not valid_sha256:
            errors.add(f"runner entry {index} has an invalid sha256")

        if not isinstance(script, str) or RUNNER_PATH.fullmatch(script) is None:
            errors.add(f"runner entry {index} has an unsafe script path")
            continue

        if Path(script) == RUNNER_RELATIVE_PATH:
            errors.add("release runner inventory must not register the aggregate runner")

        if script in seen_scripts:
            errors.add(f"release runner inventory repeats script {script!r}")
        else:
            seen_scripts.add(script)

        candidate = root / script
        current_path = root
        has_symlink_component = False
        for component in Path(script).parts:
            current_path /= component
            has_symlink_component |= current_path.is_symlink()
        if has_symlink_component:
            errors.add(f"{script}: symlinked release runner paths are not supported")
        elif not candidate.is_file():
            errors.add(f"{script}: required release runner is missing or not a file")
        elif (
            candidate.stat().st_mode
            & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        ) == 0:
            errors.add(f"{script}: required release runner is not executable")
        elif (
            valid_sha256
            and hashlib.sha256(candidate.read_bytes()).hexdigest() != script_sha256
        ):
            errors.add(f"{script}: required release runner sha256 mismatch")

        if valid_label:
            expected_calls.append((label, script))

    expected_source = render_expected_runner(expected_calls)
    if runner_source != expected_source:
        errors.add(
            "release runner does not match the verified static template and inventory"
        )

    return sorted(errors)


def main() -> int:
    parser = argparse.ArgumentParser(description="Validate required release QA runners")
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parents[1],
        help="repository root containing qa/ and scripts/",
    )
    arguments = parser.parse_args()

    try:
        errors = validate_release_runner_inventory(arguments.root)
    except (OSError, ValueError, UnicodeError) as error:
        print(f"Cannot validate release runner inventory: {error}", file=sys.stderr)
        return 2

    if errors:
        for error in errors:
            print(f"ERROR: {error}", file=sys.stderr)
        return 1

    print(
        "Release runner inventory passed: all registered scripts are required "
        "and executable."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
