#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
DEFAULT_REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
export DEFAULT_REPO_ROOT

exec python3 - "$@" <<'PY'
import argparse
import datetime
import os
import pathlib
import re
import sys
import tomllib
import xml.etree.ElementTree as ET

APP_ID = "io.github.longliveenduro.mergetracks"
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?$"
)
ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")


def fail(message: str) -> None:
    print(f"Fehler: {message}", file=sys.stderr)
    sys.exit(1)


def is_valid_semver(value: str) -> bool:
    return bool(SEMVER_RE.fullmatch(value))


def normalize_tag(tag: str) -> str:
    candidate = tag[1:] if tag.startswith("v") else tag
    if not is_valid_semver(candidate):
        fail(
            f"Ungültiges Release-Tag '{tag}'. Erwartet wird SemVer 2.0.0 "
            "(optional mit genau einem führenden 'v', ohne Build-Metadaten), "
            "z. B. 'v0.2.0', '0.2.0' oder 'v0.2.0-rc.1'."
        )
    return candidate


def read_cargo_version(repo_root: pathlib.Path) -> str:
    root_manifest = repo_root / "Cargo.toml"
    if not root_manifest.is_file():
        fail(f"Workspace-Manifest nicht gefunden: {root_manifest}")

    with root_manifest.open("rb") as fh:
        data = tomllib.load(fh)

    ws_version = data.get("workspace", {}).get("package", {}).get("version")
    if not isinstance(ws_version, str) or not is_valid_semver(ws_version):
        fail(
            f"Ungültige oder fehlende [workspace.package].version in "
            f"{root_manifest}: {ws_version!r}"
        )

    members = data.get("workspace", {}).get("members", [])
    if not isinstance(members, list) or not members:
        fail(f"Keine [workspace].members in {root_manifest} gefunden.")

    for member in members:
        member_manifest = repo_root / member / "Cargo.toml"
        if not member_manifest.is_file():
            fail(f"Member-Manifest nicht gefunden: {member_manifest}")
        with member_manifest.open("rb") as fh:
            member_data = tomllib.load(fh)
        pkg_version = member_data.get("package", {}).get("version")
        if isinstance(pkg_version, dict) and pkg_version.get("workspace") is True:
            continue
        if isinstance(pkg_version, str) and pkg_version == ws_version:
            continue
        fail(
            f"Versionsabweichung in {member_manifest}: package.version={pkg_version!r} "
            f"(erwartet: workspace = true oder {ws_version!r})."
        )

    return ws_version


def read_metainfo_release(repo_root: pathlib.Path) -> tuple[str, str]:
    metainfo_path = repo_root / "data" / f"{APP_ID}.metainfo.xml"
    if not metainfo_path.is_file():
        fail(f"AppStream-Metainfo nicht gefunden: {metainfo_path}")

    try:
        tree = ET.parse(metainfo_path)
    except ET.ParseError as exc:
        fail(f"Ungültiges XML in {metainfo_path}: {exc}")

    root = tree.getroot()
    releases_elem = root.find("releases")
    if releases_elem is None:
        fail(f"Kein <releases>-Abschnitt in {metainfo_path} gefunden.")

    release_elems = releases_elem.findall("release")
    if not release_elems:
        fail(f"Keine <release>-Einträge in {metainfo_path} gefunden.")

    seen_versions: set[str] = set()
    for elem in release_elems:
        ver = elem.attrib.get("version")
        if not ver:
            fail(f"Ein <release>-Eintrag in {metainfo_path} hat kein 'version'-Attribut.")
        if ver in seen_versions:
            fail(f"Doppelte <release>-Version '{ver}' in {metainfo_path}.")
        seen_versions.add(ver)

    newest = release_elems[0]
    newest_version = newest.attrib.get("version", "")
    newest_date = newest.attrib.get("date", "")

    if not is_valid_semver(newest_version):
        fail(
            f"Ungültige SemVer-Version '{newest_version}' im neuesten <release>-Eintrag "
            f"von {metainfo_path}."
        )

    if not ISO_DATE_RE.fullmatch(newest_date):
        fail(
            f"Ungültiges oder fehlendes 'date'-Attribut '{newest_date}' im neuesten "
            f"<release>-Eintrag von {metainfo_path} (erwartet: YYYY-MM-DD)."
        )
    try:
        datetime.date.fromisoformat(newest_date)
    except ValueError:
        fail(
            f"Ungültiges Kalenderdatum '{newest_date}' im neuesten <release>-Eintrag "
            f"von {metainfo_path}."
        )

    return newest_version, newest_date


def build_parser() -> argparse.ArgumentParser:
    default_root = pathlib.Path(os.environ["DEFAULT_REPO_ROOT"])
    parser = argparse.ArgumentParser(
        prog="verify-release-version.sh",
        description=(
            "Prüft die Versionskonsistenz zwischen Git-Tag, Cargo.toml "
            "(Workspace & Member-Crates) und dem neuesten <release>-Eintrag in "
            f"data/{APP_ID}.metainfo.xml."
        ),
    )
    parser.add_argument(
        "tag",
        nargs="?",
        help="Zu prüfendes Git-Tag (z. B. v0.2.0, 0.2.0 oder v0.2.0-rc.1).",
    )
    parser.add_argument(
        "--workspace-only",
        action="store_true",
        help="Nur Cargo.toml und Metainfo ohne Git-Tag prüfen.",
    )
    parser.add_argument(
        "--repo-root",
        type=pathlib.Path,
        default=default_root,
        help="Pfad zum Repository-Wurzelverzeichnis (Standard: automatisch erkannt).",
    )
    parser.add_argument(
        "--github-output",
        type=pathlib.Path,
        help="Optionaler Pfad zur GITHUB_OUTPUT-Datei für Workflow-Outputs.",
    )
    return parser


def main() -> None:
    parser = build_parser()
    args = parser.parse_args()

    if args.workspace_only and args.tag is not None:
        fail("Die Optionen --workspace-only und ein Tag schließen sich gegenseitig aus.")
    if not args.workspace_only and args.tag is None:
        fail("Bitte ein Tag angeben oder --workspace-only verwenden (Hilfe mit --help).")

    repo_root = args.repo_root.resolve()
    tag_version = normalize_tag(args.tag) if args.tag is not None else None
    cargo_version = read_cargo_version(repo_root)
    metainfo_version, metainfo_date = read_metainfo_release(repo_root)

    if tag_version is not None:
        if not (tag_version == cargo_version == metainfo_version):
            fail(
                "Versionsabweichung erkannt:\n"
                f"  Tag ('{args.tag}'): {tag_version}\n"
                f"  Cargo.toml:          {cargo_version}\n"
                f"  Metainfo (neueste):  {metainfo_version}"
            )
        version = tag_version
    else:
        if cargo_version != metainfo_version:
            fail(
                "Versionsabweichung erkannt:\n"
                f"  Cargo.toml:          {cargo_version}\n"
                f"  Metainfo (neueste):  {metainfo_version}"
            )
        version = cargo_version

    is_prerelease = "true" if "-" in version else "false"
    debian_upstream_version = version.replace("-", "~", 1)

    if args.github_output is not None:
        with args.github_output.open("a", encoding="utf-8") as fh:
            fh.write(f"version={version}\n")
            fh.write(f"debian_upstream_version={debian_upstream_version}\n")
            fh.write(f"is_prerelease={is_prerelease}\n")

    if tag_version is not None:
        print(
            f"Versionskonsistenz OK: Tag='{args.tag}' -> {version}, "
            f"Cargo.toml={cargo_version}, "
            f"Metainfo={metainfo_version} ({metainfo_date}), "
            f"Debian-Upstream={debian_upstream_version}, "
            f"Prerelease={is_prerelease}"
        )
    else:
        print(
            f"Versionskonsistenz OK (Workspace): Cargo.toml={cargo_version}, "
            f"Metainfo={metainfo_version} ({metainfo_date}), "
            f"Debian-Upstream={debian_upstream_version}, "
            f"Prerelease={is_prerelease}"
        )


if __name__ == "__main__":
    main()
PY
