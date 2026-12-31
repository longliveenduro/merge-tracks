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
from xml.sax.saxutils import escape as xml_escape

APP_ID = "io.github.longliveenduro.mergetracks"
DEFAULT_REPO_URL = "https://github.com/longliveenduro/merge-tracks"
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?$"
)
ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
SECTION_HEADER_RE = re.compile(r"^\s*\[([^\]]+)\]\s*(?:#.*)?$")
VERSION_LINE_RE = re.compile(
    r'^([ \t]*version[ \t]*=[ \t]*)(["\'])([^"\']+)\2([ \t]*(?:#.*)?)$'
)
LOCK_PACKAGE_SPLIT_RE = re.compile(r"(?m)(?=^\[\[package\]\]\s*$)")
RELEASES_ELEMENT_RE = re.compile(
    r"(?P<indent>[ \t]*)<releases(?P<attrs>[^>]*)/>"
    r"|(?P<open_indent>[ \t]*)<releases(?P<open_attrs>[^>]*)>(?P<body>.*?)</releases>",
    re.DOTALL,
)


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
            "z. B. 'v0.2.2', '0.2.2' oder 'v0.3.0-rc.1'."
        )
    return candidate


def validate_iso_date(value: str) -> str:
    if not ISO_DATE_RE.fullmatch(value):
        fail(f"Ungültiges Datum '{value}' (erwartet: YYYY-MM-DD).")
    try:
        datetime.date.fromisoformat(value)
    except ValueError:
        fail(f"Ungültiges Kalenderdatum '{value}'.")
    return value


def parse_semver(value: str) -> tuple[tuple[int, int, int], list[str] | None]:
    match = SEMVER_RE.fullmatch(value)
    if not match:
        fail(f"Ungültige SemVer-Version: '{value}'.")
    core = (int(match.group(1)), int(match.group(2)), int(match.group(3)))
    prerelease = match.group(4).split(".") if match.group(4) is not None else None
    return core, prerelease


def compare_semver(a: str, b: str) -> int:
    core_a, pre_a = parse_semver(a)
    core_b, pre_b = parse_semver(b)
    if core_a != core_b:
        return -1 if core_a < core_b else 1
    if pre_a is None and pre_b is None:
        return 0
    if pre_a is None:
        return 1
    if pre_b is None:
        return -1
    for id_a, id_b in zip(pre_a, pre_b):
        if id_a == id_b:
            continue
        a_num = id_a.isdigit()
        b_num = id_b.isdigit()
        if a_num and b_num:
            return -1 if int(id_a) < int(id_b) else 1
        if a_num != b_num:
            return -1 if a_num else 1
        return -1 if id_a < id_b else 1
    if len(pre_a) == len(pre_b):
        return 0
    return -1 if len(pre_a) < len(pre_b) else 1


def split_line_ending(line: str) -> tuple[str, str]:
    if line.endswith("\r\n"):
        return line[:-2], "\r\n"
    if line.endswith("\n"):
        return line[:-1], "\n"
    return line, ""


def write_github_output(
    output_path: pathlib.Path | None,
    version: str,
    changed: bool,
) -> None:
    if output_path is None:
        return
    is_prerelease = "true" if "-" in version else "false"
    debian_upstream_version = version.replace("-", "~", 1)
    with output_path.open("a", encoding="utf-8") as fh:
        fh.write(f"version={version}\n")
        fh.write(f"debian_upstream_version={debian_upstream_version}\n")
        fh.write(f"is_prerelease={is_prerelease}\n")
        fh.write(f"changed={'true' if changed else 'false'}\n")


def inspect_cargo_manifest(
    repo_root: pathlib.Path,
    target_version: str,
) -> tuple[pathlib.Path, str, str, set[str]]:
    root_manifest = repo_root / "Cargo.toml"
    if not root_manifest.is_file():
        fail(f"Workspace-Manifest nicht gefunden: {root_manifest}")

    with root_manifest.open("rb") as fh:
        data = tomllib.load(fh)

    ws_pkg = data.get("workspace", {}).get("package", {})
    ws_version = ws_pkg.get("version")
    if not isinstance(ws_version, str) or not is_valid_semver(ws_version):
        fail(
            f"Ungültige oder fehlende [workspace.package].version in "
            f"{root_manifest}: {ws_version!r}"
        )

    raw_repo_url = ws_pkg.get("repository")
    if isinstance(raw_repo_url, str) and raw_repo_url.strip():
        repo_url = raw_repo_url.strip().rstrip("/")
    else:
        repo_url = DEFAULT_REPO_URL

    members = data.get("workspace", {}).get("members", [])
    if not isinstance(members, list) or not members:
        fail(f"Keine [workspace].members in {root_manifest} gefunden.")

    member_names: set[str] = set()
    for member in members:
        member_manifest = repo_root / member / "Cargo.toml"
        if not member_manifest.is_file():
            fail(f"Member-Manifest nicht gefunden: {member_manifest}")
        with member_manifest.open("rb") as fh:
            member_data = tomllib.load(fh)
        pkg = member_data.get("package", {})
        pkg_name = pkg.get("name")
        if not isinstance(pkg_name, str) or not pkg_name.strip():
            fail(f"Fehlender [package].name in {member_manifest}.")
        member_names.add(pkg_name)
        pkg_version = pkg.get("version")
        if isinstance(pkg_version, dict) and pkg_version.get("workspace") is True:
            continue
        if isinstance(pkg_version, str) and pkg_version == target_version:
            continue
        fail(
            f"Versionsabweichung in {member_manifest}: package.version={pkg_version!r} "
            f"(erwartet: workspace = true oder {target_version!r})."
        )

    return root_manifest, ws_version, repo_url, member_names


def update_cargo_toml_text(
    original_text: str,
    target_version: str,
    manifest_path: pathlib.Path,
) -> str:
    lines = original_text.splitlines(keepends=True)
    current_section: str | None = None
    replaced = 0
    new_lines: list[str] = []

    for line in lines:
        content, eol = split_line_ending(line)
        header_match = SECTION_HEADER_RE.match(content)
        if header_match:
            current_section = header_match.group(1).strip()
            new_lines.append(line)
            continue
        if current_section == "workspace.package":
            ver_match = VERSION_LINE_RE.match(content)
            if ver_match:
                prefix, quote, _old, suffix = ver_match.groups()
                new_lines.append(f"{prefix}{quote}{target_version}{quote}{suffix}{eol}")
                replaced += 1
                continue
        new_lines.append(line)

    if replaced != 1:
        fail(
            f"Erwartet genau eine 'version = ...'-Zeile in [workspace.package] von "
            f"{manifest_path}, gefunden: {replaced}."
        )

    new_text = "".join(new_lines)
    parsed = tomllib.loads(new_text)
    actual_version = parsed.get("workspace", {}).get("package", {}).get("version")
    if actual_version != target_version:
        fail(
            f"Validierung der aktualisierten {manifest_path} fehlgeschlagen: "
            f"erwartet {target_version!r}, gefunden {actual_version!r}."
        )
    return new_text


def replace_block_version_line(block: str, target_version: str, pkg_name: str) -> str:
    lines = block.splitlines(keepends=True)
    replaced = 0
    new_lines: list[str] = []
    for line in lines:
        content, eol = split_line_ending(line)
        ver_match = VERSION_LINE_RE.match(content)
        if ver_match and replaced == 0:
            prefix, quote, _old, suffix = ver_match.groups()
            new_lines.append(f"{prefix}{quote}{target_version}{quote}{suffix}{eol}")
            replaced += 1
        else:
            new_lines.append(line)
    if replaced != 1:
        fail(
            f"Konnte version-Zeile für Workspace-Paket '{pkg_name}' in Cargo.lock "
            "nicht eindeutig aktualisieren."
        )
    return "".join(new_lines)


def update_disambiguated_dependencies(
    block: str,
    replacements: dict[str, str],
) -> str:
    if not replacements:
        return block
    lines = block.splitlines(keepends=True)
    in_deps = False
    new_lines: list[str] = []
    for line in lines:
        content, eol = split_line_ending(line)
        stripped = content.strip()
        if not in_deps:
            if re.match(r"^dependencies\s*=\s*\[", stripped):
                updated_content = content
                for old_token, new_token in replacements.items():
                    updated_content = updated_content.replace(old_token, new_token)
                new_lines.append(updated_content + eol)
                if "]" not in stripped:
                    in_deps = True
                continue
            new_lines.append(line)
            continue

        updated_content = content
        for old_token, new_token in replacements.items():
            updated_content = updated_content.replace(old_token, new_token)
        new_lines.append(updated_content + eol)
        if "]" in stripped:
            in_deps = False
    return "".join(new_lines)


def update_cargo_lock_text(
    original_text: str,
    member_names: set[str],
    old_ws_version: str,
    target_version: str,
    lock_path: pathlib.Path,
) -> str:
    parts = LOCK_PACKAGE_SPLIT_RE.split(original_text)
    updated_parts: list[str] = []
    old_versions_by_name: dict[str, set[str]] = {}
    if old_ws_version != target_version:
        for name in member_names:
            old_versions_by_name.setdefault(name, set()).add(old_ws_version)

    for part in parts:
        if not part.startswith("[[package]]"):
            updated_parts.append(part)
            continue
        parsed = tomllib.loads(part)
        pkgs = parsed.get("package", [])
        if len(pkgs) == 1:
            pkg = pkgs[0]
            name = pkg.get("name")
            has_source = "source" in pkg
            old_ver = pkg.get("version")
            if (
                isinstance(name, str)
                and name in member_names
                and not has_source
                and isinstance(old_ver, str)
                and old_ver != target_version
            ):
                part = replace_block_version_line(part, target_version, name)
                old_versions_by_name.setdefault(name, set()).add(old_ver)
        updated_parts.append(part)

    dep_replacements: dict[str, str] = {}
    for name, old_versions in old_versions_by_name.items():
        for old_ver in old_versions:
            dep_replacements[f'"{name} {old_ver}"'] = f'"{name} {target_version}"'
            dep_replacements[f"'{name} {old_ver}'"] = f"'{name} {target_version}'"

    final_parts = [
        update_disambiguated_dependencies(part, dep_replacements)
        if part.startswith("[[package]]")
        else part
        for part in updated_parts
    ]
    new_text = "".join(final_parts)

    parsed_lock = tomllib.loads(new_text)
    for pkg in parsed_lock.get("package", []):
        name = pkg.get("name")
        if name in member_names and "source" not in pkg:
            if pkg.get("version") != target_version:
                fail(
                    f"Validierung von {lock_path} fehlgeschlagen: Paket '{name}' hat "
                    f"Version {pkg.get('version')!r} statt {target_version!r}."
                )
    return new_text


def build_release_xml_block(
    tag: str,
    version: str,
    release_date: str,
    repo_url: str,
    eol: str,
) -> str:
    is_prerelease = "-" in version
    esc_version = xml_escape(version, {'"': "&quot;"})
    esc_date = xml_escape(release_date, {'"': "&quot;"})
    esc_url = xml_escape(f"{repo_url}/releases/tag/{tag}")
    type_attr = ' type="development"' if is_prerelease else ""

    if is_prerelease:
        en_text = f"Pre-release {esc_version} for testing. See the GitHub Release notes for details."
        de_text = f"Vorabversion {esc_version} zum Testen. Details stehen in den GitHub-Release-Notes."
    else:
        en_text = f"Release {esc_version} with improvements and bug fixes. See the GitHub Release notes for details."
        de_text = f"Release {esc_version} mit Verbesserungen und Fehlerbehebungen. Details stehen in den GitHub-Release-Notes."

    lines = [
        f'    <release version="{esc_version}" date="{esc_date}"{type_attr}>',
        f'      <url type="details">{esc_url}</url>',
        "      <description>",
        f"        <p>{en_text}</p>",
        f'        <p xml:lang="de">{de_text}</p>',
        "      </description>",
        "    </release>",
    ]
    return eol.join(lines) + eol


def remove_superseded_prereleases(body: str, target_version: str) -> str:
    prefix_pat = re.escape(target_version) + r"-[^\"']+"
    self_closing_re = re.compile(
        r'[ \t]*<release\b[^>]*\bversion=(["\'])' + prefix_pat + r'\1[^>]*/'
        r'>[ \t]*(?:\r?\n)?'
    )
    block_re = re.compile(
        r'[ \t]*<release\b[^>]*\bversion=(["\'])' + prefix_pat + r'\1[^>]*'
        r'(?<!/)>.*?</release>[ \t]*(?:\r?\n)?',
        re.DOTALL,
    )
    cleaned = self_closing_re.sub("", body)
    cleaned = block_re.sub("", cleaned)
    return cleaned


def inspect_metainfo(metainfo_path: pathlib.Path) -> tuple[str | None, set[str]]:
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
    seen_versions: set[str] = set()
    for elem in release_elems:
        ver = elem.attrib.get("version")
        if not ver:
            fail(f"Ein <release>-Eintrag in {metainfo_path} hat kein 'version'-Attribut.")
        if ver in seen_versions:
            fail(f"Doppelte <release>-Version '{ver}' in {metainfo_path}.")
        seen_versions.add(ver)

    newest_version = release_elems[0].attrib["version"] if release_elems else None
    return newest_version, seen_versions


def update_metainfo_text(
    original_text: str,
    tag: str,
    target_version: str,
    release_date: str,
    repo_url: str,
    metainfo_path: pathlib.Path,
) -> str:
    eol = "\r\n" if "\r\n" in original_text else "\n"
    match = RELEASES_ELEMENT_RE.search(original_text)
    if not match:
        fail(f"Konnte <releases>-Element in {metainfo_path} nicht lokalisieren.")

    block = build_release_xml_block(tag, target_version, release_date, repo_url, eol)
    is_prerelease = "-" in target_version

    if match.group("indent") is not None:
        indent = match.group("indent")
        attrs = match.group("attrs").rstrip()
        attr_str = f" {attrs.strip()}" if attrs.strip() else ""
        replacement = f"{indent}<releases{attr_str}>{eol}{block}{indent}</releases>"
    else:
        indent = match.group("open_indent")
        attrs = match.group("open_attrs")
        body = match.group("body")
        if not is_prerelease:
            body = remove_superseded_prereleases(body, target_version)
        if body.startswith(eol):
            replacement = f"{indent}<releases{attrs}>{eol}{block}{body[len(eol):]}</releases>"
        elif body.strip():
            body_stripped = body.lstrip(" \t")
            body_tail = body_stripped if body_stripped.endswith(eol) else f"{body_stripped}{eol}{indent}"
            replacement = f"{indent}<releases{attrs}>{eol}{block}    {body_tail}</releases>"
        else:
            replacement = f"{indent}<releases{attrs}>{eol}{block}{indent}</releases>"

    new_text = original_text[: match.start()] + replacement + original_text[match.end() :]

    try:
        new_root = ET.fromstring(new_text)
    except ET.ParseError as exc:
        fail(f"Validierung der aktualisierten {metainfo_path} fehlgeschlagen: {exc}")

    releases_elem = new_root.find("releases")
    if releases_elem is None:
        fail(f"Validierung von {metainfo_path}: <releases> fehlt nach Update.")
    release_elems = releases_elem.findall("release")
    if not release_elems:
        fail(f"Validierung von {metainfo_path}: keine <release>-Einträge nach Update.")
    if release_elems[0].attrib.get("version") != target_version:
        fail(
            f"Validierung von {metainfo_path}: oberster Release-Eintrag ist "
            f"{release_elems[0].attrib.get('version')!r}, erwartet {target_version!r}."
        )
    if release_elems[0].attrib.get("date") != release_date:
        fail(
            f"Validierung von {metainfo_path}: Datum ist "
            f"{release_elems[0].attrib.get('date')!r}, erwartet {release_date!r}."
        )

    seen: set[str] = set()
    for elem in release_elems:
        ver = elem.attrib.get("version", "")
        if ver in seen:
            fail(f"Validierung von {metainfo_path}: doppelte Version '{ver}'.")
        seen.add(ver)
        if not is_prerelease and ver.startswith(f"{target_version}-"):
            fail(
                f"Validierung von {metainfo_path}: abgelöste Vorabversion '{ver}' "
                f"wurde nicht entfernt."
            )

    return new_text


def build_parser() -> argparse.ArgumentParser:
    default_root = pathlib.Path(os.environ["DEFAULT_REPO_ROOT"])
    parser = argparse.ArgumentParser(
        prog="sync-release-version.sh",
        description=(
            "Synchronisiert Cargo.toml, Cargo.lock und "
            f"data/{APP_ID}.metainfo.xml auf die angegebene SemVer-Tag-Version."
        ),
    )
    parser.add_argument(
        "tag",
        help="Ziel-Release-Tag (z. B. v0.2.2, 0.2.2 oder v0.3.0-rc.1).",
    )
    parser.add_argument(
        "--repo-root",
        type=pathlib.Path,
        default=default_root,
        help="Pfad zum Repository-Wurzelverzeichnis (Standard: automatisch erkannt).",
    )
    parser.add_argument(
        "--date",
        help="Release-Datum im Format YYYY-MM-DD (Standard: heutiges UTC-Datum).",
    )
    parser.add_argument(
        "--if-newer",
        action="store_true",
        help=(
            "Ohne Fehler und ohne Änderungen beenden (changed=false), falls Cargo.toml "
            "oder Metainfo bereits auf einer gleichen/neueren Version stehen."
        ),
    )
    parser.add_argument(
        "--github-output",
        type=pathlib.Path,
        help="Optionaler Pfad zur GITHUB_OUTPUT-Datei für Workflow-Outputs.",
    )
    return parser


def main() -> None:
    args = build_parser().parse_args()
    target_version = normalize_tag(args.tag)
    release_date = (
        validate_iso_date(args.date)
        if args.date is not None
        else datetime.datetime.now(datetime.timezone.utc).date().isoformat()
    )
    repo_root = args.repo_root.resolve()

    root_manifest, ws_version, repo_url, member_names = inspect_cargo_manifest(
        repo_root, target_version
    )
    metainfo_path = repo_root / "data" / f"{APP_ID}.metainfo.xml"
    newest_meta_version, seen_meta_versions = inspect_metainfo(metainfo_path)

    if compare_semver(target_version, ws_version) < 0:
        if args.if_newer:
            write_github_output(args.github_output, target_version, changed=False)
            print(
                f"Übersprungen (--if-newer): Cargo.toml ({ws_version}) ist bereits neuer "
                f"als Tag '{args.tag}' ({target_version})."
            )
            return
        fail(
            f"Downgrade verweigert: Cargo.toml ist bereits auf '{ws_version}', "
            f"Tag '{args.tag}' ist '{target_version}'."
        )

    if newest_meta_version is not None and newest_meta_version != target_version:
        if target_version in seen_meta_versions:
            if args.if_newer:
                write_github_output(args.github_output, target_version, changed=False)
                print(
                    f"Übersprungen (--if-newer): Version '{target_version}' existiert "
                    f"bereits als älterer <release>-Eintrag in {metainfo_path}."
                )
                return
            fail(
                f"Version '{target_version}' existiert bereits als älterer "
                f"<release>-Eintrag in {metainfo_path} (neueste: '{newest_meta_version}')."
            )
        if compare_semver(target_version, newest_meta_version) < 0:
            if args.if_newer:
                write_github_output(args.github_output, target_version, changed=False)
                print(
                    f"Übersprungen (--if-newer): Metainfo ({newest_meta_version}) ist "
                    f"bereits neuer als Tag '{args.tag}' ({target_version})."
                )
                return
            fail(
                f"Downgrade verweigert: Metainfo ist bereits auf '{newest_meta_version}', "
                f"Tag '{args.tag}' ist '{target_version}'."
            )

    pending_writes: list[tuple[pathlib.Path, str, str]] = []

    if ws_version != target_version:
        with root_manifest.open("r", encoding="utf-8", newline="") as fh:
            orig_cargo = fh.read()
        new_cargo = update_cargo_toml_text(orig_cargo, target_version, root_manifest)
        if new_cargo != orig_cargo:
            pending_writes.append((root_manifest, new_cargo, "Cargo.toml"))

    lock_path = repo_root / "Cargo.lock"
    if lock_path.is_file():
        with lock_path.open("r", encoding="utf-8", newline="") as fh:
            orig_lock = fh.read()
        new_lock = update_cargo_lock_text(
            orig_lock, member_names, ws_version, target_version, lock_path
        )
        if new_lock != orig_lock:
            pending_writes.append((lock_path, new_lock, "Cargo.lock"))

    if newest_meta_version != target_version:
        with metainfo_path.open("r", encoding="utf-8", newline="") as fh:
            orig_meta = fh.read()
        new_meta = update_metainfo_text(
            orig_meta, args.tag, target_version, release_date, repo_url, metainfo_path
        )
        if new_meta != orig_meta:
            pending_writes.append((metainfo_path, new_meta, f"data/{APP_ID}.metainfo.xml"))

    for path, content, _label in pending_writes:
        with path.open("w", encoding="utf-8", newline="") as fh:
            fh.write(content)

    changed = bool(pending_writes)
    write_github_output(args.github_output, target_version, changed=changed)

    if changed:
        labels = ", ".join(label for _path, _content, label in pending_writes)
        print(
            f"Release-Version synchronisiert: Tag='{args.tag}' -> {target_version} "
            f"(Datum: {release_date}), aktualisiert: {labels}"
        )
    else:
        print(
            f"Release-Version bereits aktuell: Tag='{args.tag}' -> {target_version} "
            "(keine Dateiänderungen nötig)."
        )


if __name__ == "__main__":
    main()
PY
