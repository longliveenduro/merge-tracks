#!/usr/bin/env bash
set -euo pipefail

exec python3 - "$@" <<'PY'
import argparse
import pathlib
import re
import sys

INSTALL_HEADING_RE = re.compile(
    r"^## Installation \(Ubuntu 26\.04 LTS, amd64 / Wayland\)$",
    re.MULTILINE,
)
NEXT_H2_RE = re.compile(r"^## ", re.MULTILINE)


def normalize_text(text: str) -> str:
    return text.replace("\r\n", "\n").replace("\r", "\n")


def merge_notes(existing_raw: str, install_raw: str) -> str:
    existing = normalize_text(existing_raw).strip()
    install = normalize_text(install_raw).strip()

    if not install:
        return (existing + "\n") if existing else ""
    if not existing:
        return install + "\n"

    match = INSTALL_HEADING_RE.search(existing)
    if match:
        before = existing[: match.start()].rstrip()
        next_heading = NEXT_H2_RE.search(existing, pos=match.end())
        after = existing[next_heading.start() :].strip() if next_heading else ""
        parts = [part for part in (before, install, after) if part]
        return "\n\n".join(parts) + "\n"

    return f"{install}\n\n{existing}\n"


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="merge-release-notes.sh",
        description=(
            "Führt bestehende GitHub-Release-Notes idempotent mit dem "
            "Installations- und Attestation-Abschnitt zusammen."
        ),
    )
    parser.add_argument(
        "--existing-file",
        type=pathlib.Path,
        required=True,
        help="Pfad zur Datei mit dem bisherigen Release-Body.",
    )
    parser.add_argument(
        "--install-notes-file",
        type=pathlib.Path,
        required=True,
        help="Pfad zur Datei mit den neuen Installationshinweisen.",
    )
    parser.add_argument(
        "--output-file",
        type=pathlib.Path,
        required=True,
        help="Pfad zur Ausgabedatei für den zusammengeführten Release-Body.",
    )
    return parser


def main() -> None:
    args = build_parser().parse_args()
    existing = args.existing_file.read_text(encoding="utf-8")
    install = args.install_notes_file.read_text(encoding="utf-8")
    merged = merge_notes(existing, install)
    args.output_file.write_text(merged, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
PY
