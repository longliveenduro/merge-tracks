#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
APP_ID="io.github.longliveenduro.mergetracks"
VERIFY_VERSION="${SCRIPT_DIR}/verify-release-version.sh"
SYNC_VERSION="${SCRIPT_DIR}/sync-release-version.sh"
MERGE_NOTES="${SCRIPT_DIR}/merge-release-notes.sh"
PUSH_VERSION="${SCRIPT_DIR}/push-release-version.sh"
VERIFY_DEB="${SCRIPT_DIR}/verify-deb.sh"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

PASS_COUNT=0

assert_ok() {
    local name="$1"
    shift
    if "$@"; then
        echo "PASS: ${name}"
        PASS_COUNT=$((PASS_COUNT + 1))
    else
        echo "FAIL: ${name} (erwartet: Exit 0)" >&2
        exit 1
    fi
}

assert_fail() {
    local name="$1"
    shift
    if "$@" >/dev/null 2>&1; then
        echo "FAIL: ${name} (erwartet: Exit != 0)" >&2
        exit 1
    else
        echo "PASS: ${name}"
        PASS_COUNT=$((PASS_COUNT + 1))
    fi
}

make_fixture() {
    local dir="$1"
    local ws_version="$2"
    local member_version_line="$3"
    local releases_xml="$4"

    mkdir -p "${dir}/crates/demo" "${dir}/data"
    cat > "${dir}/Cargo.toml" <<EOF
[workspace]
members = ["crates/demo"]

[workspace.package]
version = "${ws_version}"
EOF
    cat > "${dir}/crates/demo/Cargo.toml" <<EOF
[package]
name = "demo"
${member_version_line}
EOF
    cat > "${dir}/data/${APP_ID}.metainfo.xml" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<component type="desktop-application">
  <id>${APP_ID}</id>
  ${releases_xml}
</component>
EOF
}

assert_github_output() {
    local name="$1"
    local file="$2"
    local expected="$3"
    local actual
    actual="$(cat "${file}")"
    if [[ "${actual}" == "${expected}" ]]; then
        echo "PASS: ${name}"
        PASS_COUNT=$((PASS_COUNT + 1))
    else
        echo "FAIL: ${name}" >&2
        echo "--- Erwartet ---" >&2
        echo "${expected}" >&2
        echo "--- Gefunden ---" >&2
        echo "${actual}" >&2
        exit 1
    fi
}

echo "=== 1. Bash-Syntaxprüfung ==="
assert_ok "bash -n scripts/*.sh" bash -n "${REPO_ROOT}"/scripts/*.sh

echo ""
echo "=== 2. Echtes Repository ==="
assert_ok "workspace-only (echtes Repo)" "${VERIFY_VERSION}" --workspace-only
REAL_VERSION="$(python3 -c 'import pathlib, sys, tomllib; print(tomllib.loads(pathlib.Path(sys.argv[1]).read_text())["workspace"]["package"]["version"])' "${REPO_ROOT}/Cargo.toml")"
assert_ok "Tag v${REAL_VERSION} (echtes Repo)" "${VERIFY_VERSION}" "v${REAL_VERSION}"
assert_ok "Tag ${REAL_VERSION} ohne v (echtes Repo)" "${VERIFY_VERSION}" "${REAL_VERSION}"
assert_fail "Abweichendes Tag v99.99.99 (echtes Repo)" "${VERIFY_VERSION}" "v99.99.99"

echo ""
echo "=== 3. Fixture-Tests für verify-release-version.sh ==="
VALID_RELEASES='<releases>
    <release version="0.2.0" date="2026-12-28"/>
    <release version="0.1.0" date="2026-12-26"/>
  </releases>'
FIX_OK="${TMP_DIR}/fix-ok"
make_fixture "${FIX_OK}" "0.2.0" "version.workspace = true" "${VALID_RELEASES}"

OUT_V="${TMP_DIR}/out-v.txt"
assert_ok "Fixture v0.2.0 mit älterem 0.1.0" "${VERIFY_VERSION}" "v0.2.0" --repo-root "${FIX_OK}" --github-output "${OUT_V}"
assert_github_output "github-output für v0.2.0" "${OUT_V}" $'version=0.2.0\ndebian_upstream_version=0.2.0\nis_prerelease=false'

OUT_NOV="${TMP_DIR}/out-nov.txt"
assert_ok "Fixture 0.2.0 ohne v" "${VERIFY_VERSION}" "0.2.0" --repo-root "${FIX_OK}" --github-output "${OUT_NOV}"
assert_github_output "github-output für 0.2.0" "${OUT_NOV}" $'version=0.2.0\ndebian_upstream_version=0.2.0\nis_prerelease=false'

FIX_PRE_V="${TMP_DIR}/fix-pre-v"
make_fixture "${FIX_PRE_V}" "0.2.0-rc.1" "version.workspace = true" '<releases><release version="0.2.0-rc.1" date="2026-12-28"/></releases>'
OUT_PRE_V="${TMP_DIR}/out-pre-v.txt"
assert_ok "Fixture v0.2.0-rc.1" "${VERIFY_VERSION}" "v0.2.0-rc.1" --repo-root "${FIX_PRE_V}" --github-output "${OUT_PRE_V}"
assert_github_output "github-output für v0.2.0-rc.1" "${OUT_PRE_V}" $'version=0.2.0-rc.1\ndebian_upstream_version=0.2.0~rc.1\nis_prerelease=true'

FIX_PRE_NOV="${TMP_DIR}/fix-pre-nov"
make_fixture "${FIX_PRE_NOV}" "0.2.0-beta.2" "version.workspace = true" '<releases><release version="0.2.0-beta.2" date="2026-12-28"/></releases>'
OUT_PRE_NOV="${TMP_DIR}/out-pre-nov.txt"
assert_ok "Fixture 0.2.0-beta.2 ohne v" "${VERIFY_VERSION}" "0.2.0-beta.2" --repo-root "${FIX_PRE_NOV}" --github-output "${OUT_PRE_NOV}"
assert_github_output "github-output für 0.2.0-beta.2" "${OUT_PRE_NOV}" $'version=0.2.0-beta.2\ndebian_upstream_version=0.2.0~beta.2\nis_prerelease=true'

assert_fail "Tag-Abweichung v0.2.1 bei 0.2.0" "${VERIFY_VERSION}" "v0.2.1" --repo-root "${FIX_OK}"

FIX_META_MISMATCH="${TMP_DIR}/fix-meta-mismatch"
make_fixture "${FIX_META_MISMATCH}" "0.2.0" "version.workspace = true" '<releases><release version="0.1.0" date="2026-12-26"/></releases>'
assert_fail "Abweichung Cargo.toml (0.2.0) vs Metainfo (0.1.0)" "${VERIFY_VERSION}" "v0.2.0" --repo-root "${FIX_META_MISMATCH}"

FIX_ORDER="${TMP_DIR}/fix-order"
make_fixture "${FIX_ORDER}" "0.2.0" "version.workspace = true" '<releases><release version="0.1.0" date="2026-12-26"/><release version="0.2.0" date="2026-12-28"/></releases>'
assert_fail "Reihenfolgefehler in Metainfo (0.1.0 vor 0.2.0)" "${VERIFY_VERSION}" "v0.2.0" --repo-root "${FIX_ORDER}"

FIX_MEMBER="${TMP_DIR}/fix-member"
make_fixture "${FIX_MEMBER}" "0.2.0" 'version = "0.1.9"' "${VALID_RELEASES}"
assert_fail "Abweichende Member-Crate-Version" "${VERIFY_VERSION}" "v0.2.0" --repo-root "${FIX_MEMBER}"

FIX_EMPTY="${TMP_DIR}/fix-empty"
make_fixture "${FIX_EMPTY}" "0.2.0" "version.workspace = true" '<releases/>'
assert_fail "Leeres <releases/>" "${VERIFY_VERSION}" "v0.2.0" --repo-root "${FIX_EMPTY}"

FIX_BAD_DATE="${TMP_DIR}/fix-bad-date"
make_fixture "${FIX_BAD_DATE}" "0.2.0" "version.workspace = true" '<releases><release version="0.2.0" date="2026-99-99"/></releases>'
assert_fail "Ungültiges Datum 2026-99-99" "${VERIFY_VERSION}" "v0.2.0" --repo-root "${FIX_BAD_DATE}"

FIX_NO_DATE="${TMP_DIR}/fix-no-date"
make_fixture "${FIX_NO_DATE}" "0.2.0" "version.workspace = true" '<releases><release version="0.2.0"/></releases>'
assert_fail "Fehlendes date-Attribut" "${VERIFY_VERSION}" "v0.2.0" --repo-root "${FIX_NO_DATE}"

for bad_tag in v0.2 vv0.2.0 v01.2.0 release-0.2.0; do
    assert_fail "Ungültiges Tag-Format '${bad_tag}'" "${VERIFY_VERSION}" "${bad_tag}" --repo-root "${FIX_OK}"
done

echo ""
echo "=== 4. Tests für verify-deb.sh (inkl. Build-Pfad-Prüfung) ==="
assert_fail "verify-deb.sh mit fehlender .deb-Datei" "${VERIFY_DEB}" "${TMP_DIR}/nicht-vorhanden.deb"

if command -v dpkg-deb >/dev/null 2>&1 \
    && command -v desktop-file-validate >/dev/null 2>&1 \
    && command -v appstreamcli >/dev/null 2>&1 \
    && command -v strings >/dev/null 2>&1; then
    make_deb_fixture() {
        local out_deb="$1"
        local cli_body="$2"
        local gui_body="$3"
        local include_trim_json="${4:-0}"
        local stage="${out_deb}.stage"
        local arch
        arch="$(dpkg --print-architecture 2>/dev/null || echo amd64)"

        rm -rf "${stage}" "${out_deb}"
        mkdir -p \
            "${stage}/DEBIAN" \
            "${stage}/usr/bin" \
            "${stage}/usr/share/applications" \
            "${stage}/usr/share/metainfo" \
            "${stage}/usr/share/icons/hicolor/scalable/apps" \
            "${stage}/usr/share/icons/hicolor/symbolic/apps" \
            "${stage}/usr/share/doc/merge-tracks"

        cat > "${stage}/DEBIAN/control" <<EOF
Package: merge-tracks
Version: ${REAL_VERSION/-/\~}-1
Section: sound
Priority: optional
Architecture: ${arch}
Maintainer: Test <test@example.com>
Depends: ffmpeg, libgtk-4-1, libadwaita-1-0
Recommends: gnome-keyring
Description: Test fixture for verify-deb.sh
EOF

        printf '%s\n' "${cli_body}" > "${stage}/usr/bin/merge-tracks"
        chmod 755 "${stage}/usr/bin/merge-tracks"
        printf '%s\n' "${gui_body}" > "${stage}/usr/bin/merge-tracks-gui"
        chmod 755 "${stage}/usr/bin/merge-tracks-gui"

        if [[ "${include_trim_json}" == "1" ]]; then
            printf '{"v":1}\n' > "${stage}/usr/bin/merge-tracks.trim-paths.json"
            chmod 644 "${stage}/usr/bin/merge-tracks.trim-paths.json"
        fi

        cp "${REPO_ROOT}/data/${APP_ID}.desktop" "${stage}/usr/share/applications/${APP_ID}.desktop"
        cp "${REPO_ROOT}/data/${APP_ID}.metainfo.xml" "${stage}/usr/share/metainfo/${APP_ID}.metainfo.xml"
        cp "${REPO_ROOT}/data/icons/hicolor/scalable/apps/${APP_ID}.svg" "${stage}/usr/share/icons/hicolor/scalable/apps/${APP_ID}.svg"
        cp "${REPO_ROOT}/data/icons/hicolor/symbolic/apps/${APP_ID}-symbolic.svg" "${stage}/usr/share/icons/hicolor/symbolic/apps/${APP_ID}-symbolic.svg"
        cp "${REPO_ROOT}/Readme.md" "${stage}/usr/share/doc/merge-tracks/Readme.md"
        cp "${REPO_ROOT}/docs/PACKAGING.md" "${stage}/usr/share/doc/merge-tracks/PACKAGING.md"
        chmod 644 \
            "${stage}/usr/share/applications/${APP_ID}.desktop" \
            "${stage}/usr/share/metainfo/${APP_ID}.metainfo.xml" \
            "${stage}/usr/share/icons/hicolor/scalable/apps/${APP_ID}.svg" \
            "${stage}/usr/share/icons/hicolor/symbolic/apps/${APP_ID}-symbolic.svg" \
            "${stage}/usr/share/doc/merge-tracks/Readme.md" \
            "${stage}/usr/share/doc/merge-tracks/PACKAGING.md"

        dpkg-deb --root-owner-group --build "${stage}" "${out_deb}" >/dev/null
    }

    DEB_CLEAN="${TMP_DIR}/clean.deb"
    CLEAN_BODY=$'#!/bin/sh\necho /cargo/registry/25cdd57fae9f0462/tokio-1.55.1/src/lib.rs\necho /rustc/4fe83d837/library/std/src/path.rs\necho crates/merge-tracks-core/src/pipeline.rs'
    make_deb_fixture "${DEB_CLEAN}" "${CLEAN_BODY}" "${CLEAN_BODY}"
    assert_ok "verify-deb.sh akzeptiert sauberes Fixture mit getrimmten Pfaden" \
        "${VERIFY_DEB}" "${DEB_CLEAN}" --expected-version "${REAL_VERSION}" --skip-source-metadata

    DEB_LEAK_CI="${TMP_DIR}/leak-ci.deb"
    LEAK_CI_BODY=$'#!/bin/sh\necho /home/runner/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.55.1/src/lib.rs'
    make_deb_fixture "${DEB_LEAK_CI}" "${LEAK_CI_BODY}" "${CLEAN_BODY}"
    assert_fail "verify-deb.sh lehnt geleakten CI-Pfad in merge-tracks ab" \
        "${VERIFY_DEB}" "${DEB_LEAK_CI}" --expected-version "${REAL_VERSION}" --skip-source-metadata

    DEB_LEAK_REPO="${TMP_DIR}/leak-repo.deb"
    LEAK_REPO_BODY=$'#!/bin/sh\necho '"${REPO_ROOT}/crates/merge-tracks-gui/src/main.rs"
    make_deb_fixture "${DEB_LEAK_REPO}" "${CLEAN_BODY}" "${LEAK_REPO_BODY}"
    assert_fail "verify-deb.sh lehnt geleakten Repo-Pfad in merge-tracks-gui ab" \
        "${VERIFY_DEB}" "${DEB_LEAK_REPO}" --expected-version "${REAL_VERSION}" --skip-source-metadata

    DEB_TRIM_JSON="${TMP_DIR}/trim-json.deb"
    make_deb_fixture "${DEB_TRIM_JSON}" "${CLEAN_BODY}" "${CLEAN_BODY}" 1
    assert_fail "verify-deb.sh lehnt .trim-paths.json im Paket ab" \
        "${VERIFY_DEB}" "${DEB_TRIM_JSON}" --expected-version "${REAL_VERSION}" --skip-source-metadata
fi

echo ""
echo "=== 5. Release-Workflow-Prüfungen (release.yml) ==="
check_release_workflow() {
    python3 - "${REPO_ROOT}/.github/workflows/release.yml" <<'PY'
import pathlib
import re
import sys

workflow_path = pathlib.Path(sys.argv[1])
lines = workflow_path.read_text(encoding="utf-8").splitlines()


def indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def parse_kv(text: str) -> tuple[str, str] | None:
    stripped = text.strip()
    if not stripped or stripped.startswith("#") or ":" not in stripped:
        return None
    key, value = stripped.split(":", 1)
    return key.strip(), value.strip()


def fail(msg: str) -> None:
    print(f"FAIL: {msg}", file=sys.stderr)
    sys.exit(1)


# 1. Top-level permissions
top_permissions: dict[str, str] = {}
in_top_perms = False
for line in lines:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        continue
    ind = indent_of(line)
    if ind == 0:
        in_top_perms = stripped == "permissions:"
        continue
    if in_top_perms and ind == 2:
        kv = parse_kv(line)
        if kv:
            top_permissions[kv[0]] = kv[1]

if top_permissions != {"contents": "read"}:
    fail(f"Top-Level-Permissions müssen exakt {{'contents': 'read'}} sein, gefunden: {top_permissions!r}")

# 2. Jobs parsen
jobs: dict[str, list[str]] = {}
in_jobs = False
current_job: str | None = None
for line in lines:
    stripped = line.strip()
    if not stripped:
        if current_job is not None:
            jobs[current_job].append(line)
        continue
    ind = indent_of(line)
    if ind == 0:
        in_jobs = stripped == "jobs:"
        current_job = None
        continue
    if in_jobs and ind == 2 and re.match(r"^[A-Za-z0-9_-]+:$", stripped):
        current_job = stripped[:-1]
        jobs[current_job] = []
        continue
    if in_jobs and current_job is not None:
        jobs[current_job].append(line)

for expected_job in ("verify-version", "ci", "release"):
    if expected_job not in jobs:
        fail(f"Erwarteter Job '{expected_job}' fehlt in release.yml")


def parse_job_permissions(job_lines: list[str]) -> dict[str, str]:
    perms: dict[str, str] = {}
    in_perms = False
    for line in job_lines:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        ind = indent_of(line)
        if ind == 4:
            in_perms = stripped == "permissions:"
            continue
        if in_perms and ind == 6:
            kv = parse_kv(line)
            if kv:
                perms[kv[0]] = kv[1]
        elif in_perms and ind < 6:
            in_perms = False
    return perms


for ro_job in ("verify-version", "ci"):
    perms = parse_job_permissions(jobs[ro_job])
    write_scopes = [k for k, v in perms.items() if v == "write"]
    if write_scopes:
        fail(f"Job '{ro_job}' darf keine Write-Berechtigungen haben: {write_scopes!r}")

release_perms = parse_job_permissions(jobs["release"])
expected_release_perms = {
    "contents": "write",
    "id-token": "write",
    "attestations": "write",
}
if release_perms != expected_release_perms:
    fail(
        f"Job 'release' Permissions müssen exakt {expected_release_perms!r} sein, "
        f"gefunden: {release_perms!r}"
    )

def parse_job_steps(job_lines: list[str]) -> list[dict[str, object]]:
    steps: list[dict[str, object]] = []
    in_steps = False
    raw_steps: list[list[str]] = []
    for line in job_lines:
        stripped = line.strip()
        ind = indent_of(line) if stripped else 999
        if stripped and ind == 4:
            in_steps = stripped == "steps:"
            continue
        if in_steps:
            if stripped.startswith("- ") and ind == 6:
                raw_steps.append(["        " + line[8:]])
            elif raw_steps:
                raw_steps[-1].append(line)

    for raw in raw_steps:
        step: dict[str, object] = {"env": {}, "with": {}, "run": ""}
        section: str | None = None
        run_lines: list[str] = []
        for line in raw:
            stripped = line.strip()
            if not stripped:
                if section == "run":
                    run_lines.append("")
                continue
            ind = indent_of(line)
            if section == "run":
                if ind > 8:
                    run_lines.append(line)
                    continue
                step["run"] = "\n".join(run_lines)
                section = None
            if ind == 8:
                kv = parse_kv(line)
                if not kv:
                    continue
                k, v = kv
                if k in ("env", "with"):
                    section = k
                elif k == "run":
                    if v in ("|", "|-", ">", ">-"):
                        section = "run"
                        run_lines = []
                    else:
                        step["run"] = v
                        section = None
                else:
                    step[k] = v
                    section = None
            elif ind == 10 and section in ("env", "with"):
                kv = parse_kv(line)
                if kv:
                    mapping = step[section]
                    assert isinstance(mapping, dict)
                    mapping[kv[0]] = kv[1]
        if section == "run":
            step["run"] = "\n".join(run_lines)
        steps.append(step)
    return steps

# 3. Steps im verify-version-Job prüfen
verify_steps = parse_job_steps(jobs["verify-version"])
v_sync_idx = next(
    (i for i, s in enumerate(verify_steps) if "./scripts/sync-release-version.sh" in str(s.get("run", ""))),
    None,
)
v_verify_idx = next(
    (i for i, s in enumerate(verify_steps) if "./scripts/verify-release-version.sh" in str(s.get("run", ""))),
    None,
)
if v_sync_idx is None:
    fail("Job 'verify-version' muss ./scripts/sync-release-version.sh aufrufen")
if v_verify_idx is None:
    fail("Job 'verify-version' muss ./scripts/verify-release-version.sh aufrufen")
if not (v_sync_idx < v_verify_idx):
    fail(
        f"Job 'verify-version': sync-release-version.sh ({v_sync_idx}) muss vor "
        f"verify-release-version.sh ({v_verify_idx}) laufen"
    )

# 4. Steps im release-Job prüfen
steps = parse_job_steps(jobs["release"])

checkout_step = next(
    (s for s in steps if str(s.get("uses", "")).startswith("actions/checkout@")),
    None,
)
if checkout_step is None:
    fail("Job 'release' enthält keinen actions/checkout-Step")
checkout_with = checkout_step["with"]
assert isinstance(checkout_with, dict)
if checkout_with.get("fetch-depth") != "0":
    fail(
        "Job 'release': actions/checkout benötigt 'with: fetch-depth: 0', "
        f"gefunden: {checkout_with.get('fetch-depth')!r}"
    )

r_sync_idx = next(
    (i for i, s in enumerate(steps) if "./scripts/sync-release-version.sh" in str(s.get("run", ""))),
    None,
)
package_idx = next((i for i, s in enumerate(steps) if s.get("id") == "package"), None)
attest_uses_re = re.compile(r"^actions/attest@[0-9a-f]{40}\s+#\s+\S+")
attest_idx = next(
    (i for i, s in enumerate(steps) if attest_uses_re.match(str(s.get("uses", "")))),
    None,
)
push_idx = next(
    (i for i, s in enumerate(steps) if "./scripts/push-release-version.sh" in str(s.get("run", ""))),
    None,
)
release_idx = next(
    (i for i, s in enumerate(steps) if "gh release create" in str(s.get("run", ""))),
    None,
)

if r_sync_idx is None:
    fail("Job 'release' muss ./scripts/sync-release-version.sh aufrufen")
if package_idx is None:
    fail("Step mit id: package im release-Job nicht gefunden")
if attest_idx is None:
    fail("Step mit SHA-gepinntem actions/attest@<40-hex-sha> # <version> im release-Job nicht gefunden")
if push_idx is None:
    fail("Job 'release' muss ./scripts/push-release-version.sh aufrufen")
if release_idx is None:
    fail("Step mit 'gh release create' im release-Job nicht gefunden")
if not (r_sync_idx < package_idx < attest_idx < push_idx < release_idx):
    fail(
        f"Falsche Step-Reihenfolge: sync={r_sync_idx}, package={package_idx}, attest={attest_idx}, "
        f"push={push_idx}, release={release_idx} (erwartet: sync < package < attest < push < release)"
    )

attest_step = steps[attest_idx]
attest_with = attest_step["with"]
assert isinstance(attest_with, dict)
if attest_with.get("subject-path") != "${{ steps.package.outputs.deb_file }}":
    fail(f"Unerwartetes subject-path in attest-Step: {attest_with.get('subject-path')!r}")
if attest_with.get("push-to-registry") != "false":
    fail(f"push-to-registry muss 'false' sein, gefunden: {attest_with.get('push-to-registry')!r}")

release_step = steps[release_idx]
release_env = release_step["env"]
assert isinstance(release_env, dict)
if release_env.get("ATTESTATION_URL") != "${{ steps.attest.outputs.attestation-url }}":
    fail(
        "Release-Step muss ATTESTATION_URL aus steps.attest.outputs.attestation-url über env: beziehen, "
        f"gefunden: {release_env.get('ATTESTATION_URL')!r}"
    )

release_run = str(release_step["run"])
expected_verify = "gh attestation verify ${DEB_NAME} -R ${GITHUB_REPOSITORY}"
if expected_verify not in release_run:
    fail(f"Release Notes enthalten nicht '{expected_verify}'")
if "./scripts/merge-release-notes.sh" not in release_run:
    fail("Release-Step muss ./scripts/merge-release-notes.sh für bestehende Releases aufrufen")

# 5. Keine direkte ${{ ... }}-Interpolation in run:-Blöcken der gesamten Datei
in_run_block = False
run_indent = 0
for lineno, line in enumerate(lines, start=1):
    stripped = line.strip()
    if not stripped:
        continue
    ind = indent_of(line)
    if in_run_block:
        if ind > run_indent:
            if "${{" in line:
                fail(f"Direkte '${{{{ ... }}}}'-Interpolation in run:-Block Zeile {lineno}: {line}")
            continue
        in_run_block = False
    if re.match(r"^\s*run:\s*", line):
        after = re.sub(r"^\s*run:\s*", "", line).strip()
        if after in ("|", "|-", ">", ">-"):
            in_run_block = True
            run_indent = ind
        elif "${{" in after:
            fail(f"Direkte '${{{{ ... }}}}'-Interpolation in run:-Zeile {lineno}: {line}")

print("release.yml Prüfungen OK (Permissions, Sync/Push/Merge, actions/attest@<sha>, Reihenfolge, Release Notes, env-Isolation).")
PY
}
assert_ok "release.yml Sicherheits- und Attestation-Checks" check_release_workflow

echo ""
echo "=== 6. Workflow-SHA-Pinning- & Supply-Chain-Prüfungen ==="
check_workflow_sha_pinning() {
    local workflow_file="$1"
    python3 - "${workflow_file}" <<'PY'
import pathlib
import re
import sys

workflow_path = pathlib.Path(sys.argv[1])
text = workflow_path.read_text(encoding="utf-8")
lines = text.splitlines()

try:
    import yaml  # type: ignore[import-untyped]
except ImportError:
    yaml = None

if yaml is not None:
    yaml.safe_load(text)


def indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def fail(msg: str) -> None:
    print(f"FAIL ({workflow_path.name}): {msg}", file=sys.stderr)
    sys.exit(1)


def parse_kv(text: str) -> tuple[str, str] | None:
    stripped = text.strip()
    if not stripped or stripped.startswith("#") or ":" not in stripped:
        return None
    key, value = stripped.split(":", 1)
    return key.strip(), value.strip()


LOCAL_USES_RE = re.compile(r"^\./[^\s@]+$")
SHA_PINNED_USES_RE = re.compile(
    r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_./-]+)?@[0-9a-f]{40}\s+#\s+\S+.*$"
)
DOCKER_PINNED_USES_RE = re.compile(r"^docker://\S+@sha256:[0-9a-f]{64}\s+#\s+\S+.*$")

external_uses_count = 0
in_run_block = False
run_indent = 0

for lineno, line in enumerate(lines, start=1):
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        continue
    ind = indent_of(line)
    if in_run_block:
        if ind > run_indent:
            if "${{" in line:
                fail(f"Direkte '${{{{ ... }}}}'-Interpolation in run:-Block Zeile {lineno}: {line}")
            continue
        in_run_block = False
    if re.match(r"^\s*(?:-\s+)?run:\s*", line):
        after = re.sub(r"^\s*(?:-\s+)?run:\s*", "", line).strip()
        if after in ("|", "|-", ">", ">-"):
            in_run_block = True
            run_indent = ind
        elif "${{" in after:
            fail(f"Direkte '${{{{ ... }}}}'-Interpolation in run:-Zeile {lineno}: {line}")
        continue
    m_uses = re.match(r"^(?:-\s+)?uses:\s*(.+?)\s*$", stripped)
    if not m_uses:
        continue
    uses_val = m_uses.group(1)
    if LOCAL_USES_RE.match(uses_val):
        continue
    if uses_val.startswith("docker://"):
        if not DOCKER_PINNED_USES_RE.match(uses_val):
            fail(f"Zeile {lineno}: docker://-Referenz muss per @sha256:<64-hex> # <tag> gepinnt sein: {uses_val!r}")
        external_uses_count += 1
        continue
    if not SHA_PINNED_USES_RE.match(uses_val):
        fail(
            f"Zeile {lineno}: externe Action muss auf 40-stelligen Commit-SHA mit Versionskommentar "
            f"gepinnt sein (owner/repo@<40-hex> # <version>): {uses_val!r}"
        )
    external_uses_count += 1

if external_uses_count == 0:
    fail("Keine externen uses:-Referenzen gefunden (Prüfung darf nicht vakuum bestanden werden)")

# Step-Level-Prüfungen für dtolnay/rust-toolchain und taiki-e/install-action
in_jobs = False
current_job: str | None = None
in_steps = False
raw_steps: list[list[str]] = []

def flush_job_steps(job_name: str, job_steps: list[list[str]]) -> None:
    for raw in job_steps:
        uses_val = ""
        with_map: dict[str, str] = {}
        in_with = False
        with_key_indent: int | None = None
        step_key_indent: int | None = None
        in_step_run = False
        step_run_indent = 0
        for sline in raw:
            sstripped = sline.strip()
            if not sstripped or sstripped.startswith("#"):
                continue
            sind = indent_of(sline)
            if in_step_run:
                if sind > step_run_indent:
                    continue
                in_step_run = False
            if step_key_indent is None:
                step_key_indent = sind
            if in_with:
                if sind > step_key_indent:
                    if with_key_indent is None:
                        with_key_indent = sind
                    if sind == with_key_indent:
                        kv = parse_kv(sline)
                        if kv:
                            with_map[kv[0]] = kv[1]
                    continue
                in_with = False
                with_key_indent = None
            if sind == step_key_indent:
                kv = parse_kv(sline)
                if not kv:
                    continue
                k, v = kv
                if k == "uses":
                    uses_val = v
                elif k == "with":
                    in_with = True
                elif k == "run" and v in ("|", "|-", ">", ">-"):
                    in_step_run = True
                    step_run_indent = sind
        if uses_val.startswith("dtolnay/rust-toolchain@"):
            toolchain = with_map.get("toolchain", "").strip().strip("'\"")
            if not toolchain:
                fail(f"Job '{job_name}': dtolnay/rust-toolchain benötigt explizites 'with: toolchain:'")
        if uses_val.startswith("taiki-e/install-action@"):
            tool = with_map.get("tool", "").strip().strip("'\"")
            fallback = with_map.get("fallback", "").strip().strip("'\"")
            if not tool:
                fail(f"Job '{job_name}': taiki-e/install-action benötigt 'with: tool:'")
            if fallback != "none":
                fail(
                    f"Job '{job_name}': taiki-e/install-action benötigt 'with: fallback: none', "
                    f"gefunden: {fallback!r}"
                )

for line in lines:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        continue
    ind = indent_of(line)
    if ind == 0:
        if current_job is not None:
            flush_job_steps(current_job, raw_steps)
        in_jobs = stripped == "jobs:"
        current_job = None
        in_steps = False
        raw_steps = []
        continue
    if in_jobs and ind == 2 and re.match(r"^[A-Za-z0-9_-]+:$", stripped):
        if current_job is not None:
            flush_job_steps(current_job, raw_steps)
        current_job = stripped[:-1]
        in_steps = False
        raw_steps = []
        continue
    if in_jobs and current_job is not None:
        if ind == 4:
            in_steps = stripped == "steps:"
            continue
        if in_steps:
            if stripped.startswith("- ") and ind == 6:
                raw_steps.append(["        " + line[8:]])
            elif raw_steps:
                raw_steps[-1].append(line)

if current_job is not None:
    flush_job_steps(current_job, raw_steps)

print(f"{workflow_path.name}: {external_uses_count} externe uses:-Referenzen SHA-gepinnt und geprüft.")
PY
}

assert_ok "SHA-Pinning & Supply-Chain-Check ci.yml" check_workflow_sha_pinning "${REPO_ROOT}/.github/workflows/ci.yml"
assert_ok "SHA-Pinning & Supply-Chain-Check release.yml" check_workflow_sha_pinning "${REPO_ROOT}/.github/workflows/release.yml"

FIX_WF_UNPINNED="${TMP_DIR}/wf-unpinned.yml"
cat > "${FIX_WF_UNPINNED}" <<'EOF'
name: Bad
on: push
jobs:
  j:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/attest@v4
EOF
assert_fail "Negativtest: unpinned Tag actions/attest@v4" check_workflow_sha_pinning "${FIX_WF_UNPINNED}"

FIX_WF_SHORT_SHA="${TMP_DIR}/wf-short-sha.yml"
cat > "${FIX_WF_SHORT_SHA}" <<'EOF'
name: Bad
on: push
jobs:
  j:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@3d3c42e # v7.0.1
EOF
assert_fail "Negativtest: Kurz-SHA bei actions/checkout" check_workflow_sha_pinning "${FIX_WF_SHORT_SHA}"

FIX_WF_NO_COMMENT="${TMP_DIR}/wf-no-comment.yml"
cat > "${FIX_WF_NO_COMMENT}" <<'EOF'
name: Bad
on: push
jobs:
  j:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
EOF
assert_fail "Negativtest: 40-stelliger SHA ohne Versionskommentar" check_workflow_sha_pinning "${FIX_WF_NO_COMMENT}"

FIX_WF_NO_TOOLCHAIN="${TMP_DIR}/wf-no-toolchain.yml"
cat > "${FIX_WF_NO_TOOLCHAIN}" <<'EOF'
name: Bad
on: push
jobs:
  j:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31 # v1
EOF
assert_fail "Negativtest: dtolnay/rust-toolchain ohne with: toolchain:" check_workflow_sha_pinning "${FIX_WF_NO_TOOLCHAIN}"

FIX_WF_NO_FALLBACK="${TMP_DIR}/wf-no-fallback.yml"
cat > "${FIX_WF_NO_FALLBACK}" <<'EOF'
name: Bad
on: push
jobs:
  j:
    runs-on: ubuntu-latest
    steps:
      - uses: taiki-e/install-action@72c3ce8c13229c05980c8b8d810f42bc12148908 # v2.91.12
        with:
          tool: cargo-deb
EOF
assert_fail "Negativtest: taiki-e/install-action ohne fallback: none" check_workflow_sha_pinning "${FIX_WF_NO_FALLBACK}"

check_msrv_consistency() {
    local cargo_toml="$1"
    local workflow_file="$2"
    python3 - "${cargo_toml}" "${workflow_file}" <<'PY'
import pathlib
import re
import sys
import tomllib

cargo_path = pathlib.Path(sys.argv[1])
workflow_path = pathlib.Path(sys.argv[2])


def indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def parse_kv(text: str) -> tuple[str, str] | None:
    stripped = text.strip()
    if not stripped or stripped.startswith("#") or ":" not in stripped:
        return None
    key, value = stripped.split(":", 1)
    return key.strip(), value.strip()


def fail(msg: str) -> None:
    print(f"FAIL (MSRV-Konsistenz): {msg}", file=sys.stderr)
    sys.exit(1)


workspace = tomllib.loads(cargo_path.read_text(encoding="utf-8"))
rust_version = workspace.get("workspace", {}).get("package", {}).get("rust-version")
if not isinstance(rust_version, str) or not re.match(r"^\d+\.\d+(?:\.\d+)?$", rust_version):
    fail(f"Ungültige oder fehlende workspace.package.rust-version in {cargo_path}: {rust_version!r}")

member_paths = sorted((cargo_path.parent / "crates").glob("*/Cargo.toml"))
if not member_paths:
    fail(f"Keine Workspace-Member unter {cargo_path.parent / 'crates'} gefunden")

for member_path in member_paths:
    member = tomllib.loads(member_path.read_text(encoding="utf-8"))
    rv = member.get("package", {}).get("rust-version")
    if rv != {"workspace": True}:
        fail(f"{member_path} muss 'rust-version.workspace = true' verwenden, gefunden: {rv!r}")

lines = workflow_path.read_text(encoding="utf-8").splitlines()
in_jobs = False
in_msrv = False
in_steps = False
raw_steps: list[list[str]] = []

for line in lines:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        continue
    ind = indent_of(line)
    if ind == 0:
        in_jobs = stripped == "jobs:"
        in_msrv = False
        in_steps = False
        continue
    if in_jobs and ind == 2 and re.match(r"^[A-Za-z0-9_-]+:$", stripped):
        in_msrv = stripped == "msrv:"
        in_steps = False
        continue
    if in_msrv:
        if ind == 4:
            in_steps = stripped == "steps:"
            continue
        if in_steps:
            if stripped.startswith("- ") and ind == 6:
                raw_steps.append(["        " + line[8:]])
            elif raw_steps:
                raw_steps[-1].append(line)

if not raw_steps:
    fail(f"Job 'msrv' mit steps fehlt in {workflow_path}")

toolchains: list[str] = []
runs: list[str] = []

for raw in raw_steps:
    uses_val = ""
    with_map: dict[str, str] = {}
    run_lines: list[str] = []
    in_with = False
    with_key_indent: int | None = None
    step_key_indent: int | None = None
    in_step_run = False
    step_run_indent = 0
    for sline in raw:
        sstripped = sline.strip()
        if not sstripped or sstripped.startswith("#"):
            continue
        sind = indent_of(sline)
        if in_step_run:
            if sind > step_run_indent:
                run_lines.append(sstripped)
                continue
            in_step_run = False
        if step_key_indent is None:
            step_key_indent = sind
        if in_with:
            if sind > step_key_indent:
                if with_key_indent is None:
                    with_key_indent = sind
                if sind == with_key_indent:
                    kv = parse_kv(sline)
                    if kv:
                        with_map[kv[0]] = kv[1]
                continue
            in_with = False
            with_key_indent = None
        if sind == step_key_indent:
            kv = parse_kv(sline)
            if not kv:
                continue
            k, v = kv
            if k == "uses":
                uses_val = v
            elif k == "with":
                in_with = True
            elif k == "run":
                if v in ("|", "|-", ">", ">-"):
                    in_step_run = True
                    step_run_indent = sind
                else:
                    run_lines.append(v)
    if uses_val.startswith("dtolnay/rust-toolchain@"):
        toolchains.append(with_map.get("toolchain", "").strip().strip("'\""))
    if run_lines:
        runs.append("\n".join(run_lines))

if toolchains != [rust_version]:
    fail(
        f"Job 'msrv' in {workflow_path} muss toolchain {rust_version!r} nutzen, "
        f"gefunden: {toolchains!r}"
    )

expected_cmd = "cargo check --locked --workspace --all-targets"
if not any(expected_cmd in run_cmd for run_cmd in runs):
    fail(f"Job 'msrv' in {workflow_path} muss '{expected_cmd}' ausführen")

print(f"MSRV-Konsistenz OK: rust-version={rust_version}, {len(member_paths)} Member, CI-Job 'msrv' abgeglichen.")
PY
}

assert_ok "MSRV-Konsistenz Cargo.toml <-> ci.yml" check_msrv_consistency "${REPO_ROOT}/Cargo.toml" "${REPO_ROOT}/.github/workflows/ci.yml"

FIX_WF_MSRV_MISMATCH="${TMP_DIR}/wf-msrv-mismatch.yml"
cat > "${FIX_WF_MSRV_MISMATCH}" <<'EOF'
name: Bad MSRV
on: push
jobs:
  msrv:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31 # v1
        with:
          toolchain: "1.85"
      - run: cargo check --locked --workspace --all-targets
EOF
assert_fail "Negativtest: abweichende MSRV-Toolchain (1.85 vs Cargo.toml)" check_msrv_consistency "${REPO_ROOT}/Cargo.toml" "${FIX_WF_MSRV_MISMATCH}"

check_rust_toolchain_consistency() {
    local cargo_toml="$1"
    local toolchain_toml="$2"
    shift 2
    python3 - "${cargo_toml}" "${toolchain_toml}" "$@" <<'PY'
import pathlib
import re
import sys
import tomllib

cargo_path = pathlib.Path(sys.argv[1])
toolchain_path = pathlib.Path(sys.argv[2])
workflow_paths = [pathlib.Path(p) for p in sys.argv[3:]]


def indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def parse_kv(text: str) -> tuple[str, str] | None:
    stripped = text.strip()
    if not stripped or stripped.startswith("#") or ":" not in stripped:
        return None
    key, value = stripped.split(":", 1)
    return key.strip(), value.strip()


def fail(msg: str) -> None:
    print(f"FAIL (Toolchain-Konsistenz): {msg}", file=sys.stderr)
    sys.exit(1)


workspace = tomllib.loads(cargo_path.read_text(encoding="utf-8"))
rust_version = workspace.get("workspace", {}).get("package", {}).get("rust-version")
if not isinstance(rust_version, str) or not re.match(r"^\d+\.\d+(?:\.\d+)?$", rust_version):
    fail(f"Ungültige oder fehlende workspace.package.rust-version in {cargo_path}: {rust_version!r}")

if not toolchain_path.is_file():
    fail(f"{toolchain_path} existiert nicht")

toolchain_cfg = tomllib.loads(toolchain_path.read_text(encoding="utf-8"))
tc_table = toolchain_cfg.get("toolchain", {})
channel = tc_table.get("channel")
if not isinstance(channel, str) or not re.match(r"^\d+\.\d+(?:\.\d+)?$", channel):
    fail(f"Ungültiger oder fehlender [toolchain].channel in {toolchain_path}: {channel!r}")

if channel != rust_version:
    fail(
        f"[toolchain].channel ({channel!r}) in {toolchain_path} weicht von "
        f"workspace.package.rust-version ({rust_version!r}) in {cargo_path} ab"
    )

components = tc_table.get("components", [])
if not isinstance(components, list) or not {"rustfmt", "clippy"}.issubset(set(components)):
    fail(f"[toolchain].components in {toolchain_path} muss 'rustfmt' und 'clippy' enthalten, gefunden: {components!r}")

if not workflow_paths:
    fail("Keine Workflow-Dateien zur Prüfung übergeben")

total_steps = 0
for wf_path in workflow_paths:
    lines = wf_path.read_text(encoding="utf-8").splitlines()
    in_jobs = False
    current_job: str | None = None
    in_steps = False
    raw_steps: list[list[str]] = []

    def check_job(job_name: str, job_steps: list[list[str]]) -> int:
        found = 0
        for raw in job_steps:
            uses_val = ""
            with_map: dict[str, str] = {}
            in_with = False
            with_key_indent: int | None = None
            step_key_indent: int | None = None
            in_step_run = False
            step_run_indent = 0
            for sline in raw:
                sstripped = sline.strip()
                if not sstripped or sstripped.startswith("#"):
                    continue
                sind = indent_of(sline)
                if in_step_run:
                    if sind > step_run_indent:
                        continue
                    in_step_run = False
                if step_key_indent is None:
                    step_key_indent = sind
                if in_with:
                    if sind > step_key_indent:
                        if with_key_indent is None:
                            with_key_indent = sind
                        if sind == with_key_indent:
                            kv = parse_kv(sline)
                            if kv:
                                with_map[kv[0]] = kv[1]
                        continue
                    in_with = False
                    with_key_indent = None
                if sind == step_key_indent:
                    kv = parse_kv(sline)
                    if not kv:
                        continue
                    k, v = kv
                    if k == "uses":
                        uses_val = v
                    elif k == "with":
                        in_with = True
                    elif k == "run" and v in ("|", "|-", ">", ">-"):
                        in_step_run = True
                        step_run_indent = sind
            if uses_val.startswith("dtolnay/rust-toolchain@"):
                found += 1
                wf_tc = with_map.get("toolchain", "").strip().strip("'\"")
                if wf_tc != channel:
                    fail(
                        f"{wf_path.name} Job '{job_name}': toolchain {wf_tc!r} weicht von "
                        f"rust-toolchain.toml ({channel!r}) ab"
                    )
        return found

    wf_count = 0
    for line in lines:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        ind = indent_of(line)
        if ind == 0:
            if current_job is not None:
                wf_count += check_job(current_job, raw_steps)
            in_jobs = stripped == "jobs:"
            current_job = None
            in_steps = False
            raw_steps = []
            continue
        if in_jobs and ind == 2 and re.match(r"^[A-Za-z0-9_-]+:$", stripped):
            if current_job is not None:
                wf_count += check_job(current_job, raw_steps)
            current_job = stripped[:-1]
            in_steps = False
            raw_steps = []
            continue
        if in_jobs and current_job is not None:
            if ind == 4:
                in_steps = stripped == "steps:"
                continue
            if in_steps:
                if stripped.startswith("- ") and ind == 6:
                    raw_steps.append(["        " + line[8:]])
                elif raw_steps:
                    raw_steps[-1].append(line)
    if current_job is not None:
        wf_count += check_job(current_job, raw_steps)
    if wf_count == 0:
        fail(f"Kein dtolnay/rust-toolchain-Step in {wf_path} gefunden")
    total_steps += wf_count

print(
    f"Toolchain-Konsistenz OK: channel={channel}, {len(workflow_paths)} Workflows, "
    f"{total_steps} dtolnay/rust-toolchain-Steps abgeglichen."
)
PY
}

assert_ok "Toolchain-Konsistenz Cargo.toml <-> rust-toolchain.toml <-> ci.yml & release.yml" \
    check_rust_toolchain_consistency \
    "${REPO_ROOT}/Cargo.toml" \
    "${REPO_ROOT}/rust-toolchain.toml" \
    "${REPO_ROOT}/.github/workflows/ci.yml" \
    "${REPO_ROOT}/.github/workflows/release.yml"

FIX_TC_MISMATCH="${TMP_DIR}/rust-toolchain-mismatch.toml"
cat > "${FIX_TC_MISMATCH}" <<'EOF'
[toolchain]
channel = "1.88"
components = ["rustfmt", "clippy"]
profile = "minimal"
EOF
assert_fail "Negativtest: abweichende rust-toolchain.toml (1.88 vs Cargo.toml)" \
    check_rust_toolchain_consistency \
    "${REPO_ROOT}/Cargo.toml" \
    "${FIX_TC_MISMATCH}" \
    "${REPO_ROOT}/.github/workflows/ci.yml"

FIX_WF_STABLE="${TMP_DIR}/wf-stable-toolchain.yml"
cat > "${FIX_WF_STABLE}" <<'EOF'
name: Unpinned stable
on: push
jobs:
  clippy:
    runs-on: ubuntu-latest
    steps:
      - uses: dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31 # v1
        with:
          toolchain: stable
EOF
assert_fail "Negativtest: unpinned toolchain: stable gegen rust-toolchain.toml" \
    check_rust_toolchain_consistency \
    "${REPO_ROOT}/Cargo.toml" \
    "${REPO_ROOT}/rust-toolchain.toml" \
    "${FIX_WF_STABLE}"

check_release_trim_paths() {
    local cargo_toml="$1"
    python3 - "${cargo_toml}" <<'PY'
import pathlib
import sys
import tomllib

cargo_path = pathlib.Path(sys.argv[1])
data = tomllib.loads(cargo_path.read_text(encoding="utf-8"))
trim_paths = data.get("profile", {}).get("release", {}).get("trim-paths")
if trim_paths != "object":
    print(
        f"FAIL (trim-paths): {cargo_path} muss [profile.release] trim-paths = 'object' "
        f"setzen, gefunden: {trim_paths!r}",
        file=sys.stderr,
    )
    sys.exit(1)
print(f"trim-paths OK: {cargo_path} setzt [profile.release] trim-paths = \"object\".")
PY
}

assert_ok "Release-Profil setzt trim-paths = \"object\" (Cargo.toml)" \
    check_release_trim_paths "${REPO_ROOT}/Cargo.toml"

FIX_NO_PROFILE="${TMP_DIR}/cargo-no-release-profile.toml"
cat > "${FIX_NO_PROFILE}" <<'EOF'
[workspace]
members = []
EOF
assert_fail "Negativtest: Cargo.toml ohne [profile.release]" \
    check_release_trim_paths "${FIX_NO_PROFILE}"

FIX_TRIM_NONE="${TMP_DIR}/cargo-trim-none.toml"
cat > "${FIX_TRIM_NONE}" <<'EOF'
[workspace]
members = []

[profile.release]
trim-paths = "none"
EOF
assert_fail "Negativtest: Cargo.toml mit trim-paths = \"none\"" \
    check_release_trim_paths "${FIX_TRIM_NONE}"

echo ""
echo "=== 7. Dependabot-Konfiguration prüfen (.github/dependabot.yml) ==="
check_dependabot_config() {
    python3 - "${REPO_ROOT}/.github/dependabot.yml" <<'PY'
import pathlib
import re
import sys

config_path = pathlib.Path(sys.argv[1])
if not config_path.is_file():
    print(f"FAIL: {config_path} existiert nicht", file=sys.stderr)
    sys.exit(1)

text = config_path.read_text(encoding="utf-8")
lines = text.splitlines()

try:
    import yaml  # type: ignore[import-untyped]
except ImportError:
    yaml = None

if yaml is not None:
    yaml.safe_load(text)


def indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def strip_quotes(val: str) -> str:
    val = val.strip()
    if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
        return val[1:-1]
    return val


def parse_kv(text: str) -> tuple[str, str] | None:
    stripped = text.strip()
    if not stripped or stripped.startswith("#") or ":" not in stripped:
        return None
    key, value = stripped.split(":", 1)
    return key.strip(), value.strip()


def fail(msg: str) -> None:
    print(f"FAIL (dependabot.yml): {msg}", file=sys.stderr)
    sys.exit(1)


version_val: str | None = None
in_updates = False
raw_entries: list[list[str]] = []

for line in lines:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        continue
    ind = indent_of(line)
    if ind == 0:
        kv = parse_kv(line)
        if kv and kv[0] == "version":
            version_val = strip_quotes(kv[1])
            in_updates = False
        elif stripped == "updates:":
            in_updates = True
        else:
            in_updates = False
        continue
    if in_updates:
        if ind == 2 and stripped.startswith("- "):
            raw_entries.append(["    " + line[4:]])
        elif raw_entries:
            raw_entries[-1].append(line)

if version_val != "2":
    fail(f"version muss '2' sein, gefunden: {version_val!r}")

entries: dict[str, dict[str, object]] = {}
for raw in raw_entries:
    entry: dict[str, object] = {}
    section: str | None = None
    sub_map: dict[str, str] = {}
    for line in raw:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        ind = indent_of(line)
        if ind == 4:
            if section is not None:
                entry[section] = sub_map
                section = None
                sub_map = {}
            kv = parse_kv(line)
            if not kv:
                continue
            k, v = kv
            if v == "":
                section = k
                sub_map = {}
            else:
                entry[k] = strip_quotes(v)
        elif ind == 6 and section is not None:
            kv = parse_kv(line)
            if kv:
                sub_map[kv[0]] = strip_quotes(kv[1])
    if section is not None:
        entry[section] = sub_map
    eco = entry.get("package-ecosystem")
    if isinstance(eco, str):
        entries[eco] = entry

for eco in ("github-actions", "cargo"):
    if eco not in entries:
        fail(f"Erwarteter Ecosystem-Block '{eco}' fehlt")
    e = entries[eco]
    if e.get("directory") != "/":
        fail(f"{eco}: directory muss '/' sein, gefunden: {e.get('directory')!r}")
    sched = e.get("schedule")
    if not isinstance(sched, dict) or sched.get("interval") != "weekly":
        fail(f"{eco}: schedule.interval muss 'weekly' sein, gefunden: {sched!r}")
    cooldown = e.get("cooldown")
    if not isinstance(cooldown, dict) or not re.match(r"^[0-9]+$", str(cooldown.get("default-days", ""))):
        fail(f"{eco}: cooldown.default-days muss eine ganze Zahl sein, gefunden: {cooldown!r}")
    if eco == "github-actions":
        semver_keys = [k for k in cooldown if k.startswith("semver-") and k.endswith("-days")]
        if semver_keys:
            fail(f"github-actions unterstützt kein SemVer-Cooldown-Splitting: {semver_keys!r}")
    groups = e.get("groups")
    if not isinstance(groups, dict) or not groups:
        fail(f"{eco}: groups darf nicht leer sein, gefunden: {groups!r}")
    limit = str(e.get("open-pull-requests-limit", ""))
    if not re.match(r"^[1-9][0-9]*$", limit):
        fail(f"{eco}: open-pull-requests-limit muss eine positive Ganzzahl sein, gefunden: {limit!r}")

print("dependabot.yml Prüfungen OK (version: 2, github-actions & cargo, weekly, cooldown, groups).")
PY
}
assert_ok "Dependabot-Konfiguration (.github/dependabot.yml)" check_dependabot_config

echo ""
echo "=== 8. Fixture-Tests für sync-release-version.sh ==="
make_sync_fixture() {
    local dir="$1"
    local ws_version="$2"
    local member_version_line="$3"
    local lock_ws_version="$4"
    local releases_xml="$5"

    mkdir -p "${dir}/crates/demo" "${dir}/data"
    cat > "${dir}/Cargo.toml" <<EOF
[workspace]
members = ["crates/demo"]

[workspace.package]
version = "${ws_version}"
repository = "https://github.com/longliveenduro/merge-tracks"
EOF
    cat > "${dir}/crates/demo/Cargo.toml" <<EOF
[package]
name = "demo"
${member_version_line}
EOF
    cat > "${dir}/Cargo.lock" <<EOF
# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "demo"
version = "${lock_ws_version}"
dependencies = [
 "windows-link 0.2.1",
]

[[package]]
name = "demo-consumer"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "demo ${lock_ws_version}",
]

[[package]]
name = "windows-link"
version = "0.2.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "deadbeef"
EOF
    cat > "${dir}/data/${APP_ID}.metainfo.xml" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<component type="desktop-application">
  <id>${APP_ID}</id>
  ${releases_xml}
</component>
EOF
}

SYNC_BASE_RELEASES='<releases>
    <release version="0.2.1" date="2026-12-28">
      <description>
        <p>Previous release.</p>
      </description>
    </release>
    <release version="0.1.0" date="2026-12-26"/>
  </releases>'

SFIX_FULL="${TMP_DIR}/sfix-full"
make_sync_fixture "${SFIX_FULL}" "0.2.1" "version.workspace = true" "0.2.1" "${SYNC_BASE_RELEASES}"
SOUT_FULL="${TMP_DIR}/sout-full.txt"
assert_ok "sync v0.2.2 (vollständig)" "${SYNC_VERSION}" "v0.2.2" --repo-root "${SFIX_FULL}" --date "2026-12-31" --github-output "${SOUT_FULL}"
assert_github_output "github-output für sync v0.2.2" "${SOUT_FULL}" $'version=0.2.2\ndebian_upstream_version=0.2.2\nis_prerelease=false\nchanged=true'
assert_ok "verify nach sync v0.2.2" "${VERIFY_VERSION}" "v0.2.2" --repo-root "${SFIX_FULL}"

check_sync_lock_integrity() {
    python3 - "${SFIX_FULL}/Cargo.lock" <<'PY'
import pathlib, sys, tomllib
data = tomllib.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
by_name = {p["name"]: p for p in data["package"]}
assert by_name["demo"]["version"] == "0.2.2", by_name["demo"]
assert by_name["windows-link"]["version"] == "0.2.1", by_name["windows-link"]
assert "demo 0.2.2" in by_name["demo-consumer"]["dependencies"], by_name["demo-consumer"]
assert "windows-link 0.2.1" in by_name["demo"]["dependencies"], by_name["demo"]
PY
}
assert_ok "Cargo.lock aktualisiert nur Workspace-Crates (externe 0.2.1 bleibt)" check_sync_lock_integrity

SNAP_BEFORE="${TMP_DIR}/sfix-before.sha"
(cd "${SFIX_FULL}" && sha256sum Cargo.toml Cargo.lock "data/${APP_ID}.metainfo.xml" > "${SNAP_BEFORE}")
SOUT_IDEM="${TMP_DIR}/sout-idem.txt"
assert_ok "sync v0.2.2 idempotent" "${SYNC_VERSION}" "v0.2.2" --repo-root "${SFIX_FULL}" --date "2027-01-01" --github-output "${SOUT_IDEM}"
assert_github_output "github-output für idempotenten Lauf" "${SOUT_IDEM}" $'version=0.2.2\ndebian_upstream_version=0.2.2\nis_prerelease=false\nchanged=false'
assert_ok "Dateien nach idempotentem Lauf byte-identisch" bash -c "cd '${SFIX_FULL}' && sha256sum -c '${SNAP_BEFORE}' >/dev/null"

SFIX_NOV="${TMP_DIR}/sfix-nov"
make_sync_fixture "${SFIX_NOV}" "0.2.1" "version.workspace = true" "0.2.1" "${SYNC_BASE_RELEASES}"
assert_ok "sync 0.2.2 ohne v" "${SYNC_VERSION}" "0.2.2" --repo-root "${SFIX_NOV}" --date "2026-12-31"
assert_ok "verify nach sync 0.2.2 ohne v" "${VERIFY_VERSION}" "0.2.2" --repo-root "${SFIX_NOV}"
assert_ok "Metainfo-URL nutzt Tag ohne v" grep -q "releases/tag/0.2.2</url>" "${SFIX_NOV}/data/${APP_ID}.metainfo.xml"

SFIX_PARTIAL_META="${TMP_DIR}/sfix-partial-meta"
make_sync_fixture "${SFIX_PARTIAL_META}" "0.2.2" "version.workspace = true" "0.2.2" "${SYNC_BASE_RELEASES}"
SOUT_PM="${TMP_DIR}/sout-pm.txt"
assert_ok "sync partiell (nur Metainfo veraltet)" "${SYNC_VERSION}" "v0.2.2" --repo-root "${SFIX_PARTIAL_META}" --date "2026-12-31" --github-output "${SOUT_PM}"
assert_github_output "github-output partielles Update" "${SOUT_PM}" $'version=0.2.2\ndebian_upstream_version=0.2.2\nis_prerelease=false\nchanged=true'
assert_ok "verify nach partiellem Metainfo-Update" "${VERIFY_VERSION}" "v0.2.2" --repo-root "${SFIX_PARTIAL_META}"

SFIX_PRE="${TMP_DIR}/sfix-pre"
make_sync_fixture "${SFIX_PRE}" "0.2.1" "version.workspace = true" "0.2.1" "${SYNC_BASE_RELEASES}"
SOUT_PRE="${TMP_DIR}/sout-pre.txt"
assert_ok "sync Prerelease v0.3.0-rc.1" "${SYNC_VERSION}" "v0.3.0-rc.1" --repo-root "${SFIX_PRE}" --date "2026-12-31" --github-output "${SOUT_PRE}"
assert_github_output "github-output für v0.3.0-rc.1" "${SOUT_PRE}" $'version=0.3.0-rc.1\ndebian_upstream_version=0.3.0~rc.1\nis_prerelease=true\nchanged=true'
assert_ok "Prerelease hat type=development in Metainfo" grep -q 'version="0.3.0-rc.1" date="2026-12-31" type="development"' "${SFIX_PRE}/data/${APP_ID}.metainfo.xml"

assert_ok "sync Übergang v0.3.0-rc.1 -> v0.3.0" "${SYNC_VERSION}" "v0.3.0" --repo-root "${SFIX_PRE}" --date "2027-01-02"
assert_ok "verify nach Übergang auf v0.3.0" "${VERIFY_VERSION}" "v0.3.0" --repo-root "${SFIX_PRE}"
assert_fail "abgelöstes 0.3.0-rc.1 wurde aus Metainfo entfernt" grep -q '0.3.0-rc.1' "${SFIX_PRE}/data/${APP_ID}.metainfo.xml"
assert_ok "älteres 0.2.1 bleibt nach Übergang erhalten" grep -q 'version="0.2.1"' "${SFIX_PRE}/data/${APP_ID}.metainfo.xml"

SFIX_PRE_SC="${TMP_DIR}/sfix-pre-sc"
make_sync_fixture "${SFIX_PRE_SC}" "0.3.0-rc.1" "version.workspace = true" "0.3.0-rc.1" '<releases>
    <release version="0.3.0-rc.1" date="2026-12-30" type="development"/>
    <release version="0.2.1" date="2026-12-28">
      <description><p>Keep me.</p></description>
    </release>
  </releases>'
assert_ok "sync Übergang selbstschließendes Prerelease -> v0.3.0" "${SYNC_VERSION}" "v0.3.0" --repo-root "${SFIX_PRE_SC}" --date "2027-01-02"
assert_fail "selbstschließendes 0.3.0-rc.1 entfernt" grep -q '0.3.0-rc.1' "${SFIX_PRE_SC}/data/${APP_ID}.metainfo.xml"
assert_ok "nachfolgendes 0.2.1 bleibt bei selbstschließendem Prerelease erhalten" grep -q 'Keep me\.' "${SFIX_PRE_SC}/data/${APP_ID}.metainfo.xml"

SFIX_NEWER_CARGO="${TMP_DIR}/sfix-newer-cargo"
make_sync_fixture "${SFIX_NEWER_CARGO}" "0.3.0" "version.workspace = true" "0.3.0" '<releases><release version="0.3.0" date="2026-12-31"/></releases>'
SOUT_NC="${TMP_DIR}/sout-nc.txt"
assert_ok "sync --if-newer überspringt neuere Cargo.toml" "${SYNC_VERSION}" "v0.2.2" --repo-root "${SFIX_NEWER_CARGO}" --if-newer --github-output "${SOUT_NC}"
assert_github_output "github-output für --if-newer (Cargo neuer)" "${SOUT_NC}" $'version=0.2.2\ndebian_upstream_version=0.2.2\nis_prerelease=false\nchanged=false'

SFIX_NEWER_META="${TMP_DIR}/sfix-newer-meta"
make_sync_fixture "${SFIX_NEWER_META}" "0.2.1" "version.workspace = true" "0.2.1" '<releases><release version="0.3.0" date="2026-12-31"/></releases>'
SOUT_NM="${TMP_DIR}/sout-nm.txt"
assert_ok "sync --if-newer überspringt neuere Metainfo ohne Cargo zu ändern" "${SYNC_VERSION}" "v0.2.2" --repo-root "${SFIX_NEWER_META}" --if-newer --github-output "${SOUT_NM}"
assert_github_output "github-output für --if-newer (Metainfo neuer)" "${SOUT_NM}" $'version=0.2.2\ndebian_upstream_version=0.2.2\nis_prerelease=false\nchanged=false'
assert_ok "Cargo.toml bleibt bei --if-newer Metainfo-Skip auf 0.2.1" grep -q 'version = "0.2.1"' "${SFIX_NEWER_META}/Cargo.toml"

if command -v appstreamcli >/dev/null 2>&1; then
    NEXT_VERSION="$(python3 - "${REAL_VERSION}" <<'PY'
import re, sys
m = re.match(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", sys.argv[1])
assert m, f"Unexpected REAL_VERSION: {sys.argv[1]}"
major, minor, patch = int(m.group(1)), int(m.group(2)), int(m.group(3))
print(f"{major}.{minor}.{patch + 1}")
PY
)"
    REAL_RELEASE_DATE="$(python3 - "${REPO_ROOT}/data/${APP_ID}.metainfo.xml" <<'PY'
import sys, xml.etree.ElementTree as ET
root = ET.parse(sys.argv[1]).getroot()
rel = root.find("releases/release")
assert rel is not None and rel.attrib.get("date"), "Missing release date in metainfo"
print(rel.attrib["date"])
PY
)"
    for rel_tag in "v${NEXT_VERSION}" "v${NEXT_VERSION}-rc.1"; do
        REAL_COPY="${TMP_DIR}/real-${rel_tag}"
        mkdir -p "${REAL_COPY}/data" "${REAL_COPY}/crates/merge-tracks-core" "${REAL_COPY}/crates/merge-tracks-cli" "${REAL_COPY}/crates/merge-tracks-gui"
        cp "${REPO_ROOT}/Cargo.toml" "${REAL_COPY}/Cargo.toml"
        cp "${REPO_ROOT}/Cargo.lock" "${REAL_COPY}/Cargo.lock"
        cp "${REPO_ROOT}/crates/merge-tracks-core/Cargo.toml" "${REAL_COPY}/crates/merge-tracks-core/Cargo.toml"
        cp "${REPO_ROOT}/crates/merge-tracks-cli/Cargo.toml" "${REAL_COPY}/crates/merge-tracks-cli/Cargo.toml"
        cp "${REPO_ROOT}/crates/merge-tracks-gui/Cargo.toml" "${REAL_COPY}/crates/merge-tracks-gui/Cargo.toml"
        cp "${REPO_ROOT}/data/${APP_ID}.metainfo.xml" "${REAL_COPY}/data/${APP_ID}.metainfo.xml"
        assert_ok "sync auf Kopie des echten Repos (${rel_tag})" "${SYNC_VERSION}" "${rel_tag}" --repo-root "${REAL_COPY}" --date "${REAL_RELEASE_DATE}"
        assert_ok "appstreamcli validate --pedantic --strict (${rel_tag})" appstreamcli validate --pedantic --strict --no-net "${REAL_COPY}/data/${APP_ID}.metainfo.xml"
        if [[ "${rel_tag}" == "v${NEXT_VERSION}-rc.1" ]]; then
            assert_ok "sync Übergang echtes Repo v${NEXT_VERSION}-rc.1 -> v${NEXT_VERSION}" "${SYNC_VERSION}" "v${NEXT_VERSION}" --repo-root "${REAL_COPY}" --date "${REAL_RELEASE_DATE}"
            assert_ok "appstreamcli validate --pedantic --strict nach Übergang v${NEXT_VERSION}" appstreamcli validate --pedantic --strict --no-net "${REAL_COPY}/data/${APP_ID}.metainfo.xml"
        fi
    done
fi

for bad_tag in v0.2 vv0.2.2; do
    assert_fail "sync Negativtest: ungültiges Tag '${bad_tag}'" "${SYNC_VERSION}" "${bad_tag}" --repo-root "${SFIX_NOV}"
done
assert_fail "sync Negativtest: ungültiges Datum" "${SYNC_VERSION}" "v0.2.3" --repo-root "${SFIX_NOV}" --date "2026-99-99"
assert_fail "sync Negativtest: Downgrade v0.1.5 ohne --if-newer" "${SYNC_VERSION}" "v0.1.5" --repo-root "${SFIX_NOV}"
assert_fail "sync Negativtest: älterer Release-Eintrag v0.1.0" "${SYNC_VERSION}" "v0.1.0" --repo-root "${SFIX_FULL}"

SFIX_MEMBER_BAD="${TMP_DIR}/sfix-member-bad"
make_sync_fixture "${SFIX_MEMBER_BAD}" "0.2.1" 'version = "0.1.9"' "0.2.1" "${SYNC_BASE_RELEASES}"
assert_fail "sync Negativtest: abweichende Member-Version" "${SYNC_VERSION}" "v0.2.2" --repo-root "${SFIX_MEMBER_BAD}"

echo ""
echo "=== 9. Tests für merge-release-notes.sh ==="
INSTALL_MD="${TMP_DIR}/install-notes.md"
cat > "${INSTALL_MD}" <<'EOF'
## Installation (Ubuntu 26.04 LTS, amd64 / Wayland)

```bash
sha256sum -c merge-tracks_0.2.2-1_amd64.deb.sha256
```

**SHA256 (`merge-tracks_0.2.2-1_amd64.deb`):** `abc123`
EOF

EMPTY_MD="${TMP_DIR}/empty.md"
: > "${EMPTY_MD}"
MERGED_EMPTY="${TMP_DIR}/merged-empty.md"
assert_ok "merge-release-notes mit leerem Body" "${MERGE_NOTES}" --existing-file "${EMPTY_MD}" --install-notes-file "${INSTALL_MD}" --output-file "${MERGED_EMPTY}"
assert_ok "merged-empty enthält Installations-Header" grep -q '^## Installation (Ubuntu 26\.04 LTS, amd64 / Wayland)$' "${MERGED_EMPTY}"

CRLF_MD="${TMP_DIR}/crlf.md"
python3 -c 'import pathlib, sys; pathlib.Path(sys.argv[1]).write_bytes(b"## What\x27s Changed\r\n* feat: test (#1)\r\n")' "${CRLF_MD}"
MERGED_CRLF="${TMP_DIR}/merged-crlf.md"
assert_ok "merge-release-notes mit CRLF und What's Changed" "${MERGE_NOTES}" --existing-file "${CRLF_MD}" --install-notes-file "${INSTALL_MD}" --output-file "${MERGED_CRLF}"
check_merged_crlf() {
    python3 - "${MERGED_CRLF}" <<'PY'
import pathlib, sys
raw = pathlib.Path(sys.argv[1]).read_bytes()
assert b"\r" not in raw, "CR gefunden"
text = raw.decode("utf-8")
assert text.startswith("## Installation (Ubuntu 26.04 LTS, amd64 / Wayland)\n")
assert "\n\n## What's Changed\n* feat: test (#1)\n" in text
PY
}
assert_ok "merge-release-notes normalisiert CRLF und stellt Install voran" check_merged_crlf

INSTALL_V2_MD="${TMP_DIR}/install-notes-v2.md"
cat > "${INSTALL_V2_MD}" <<'EOF'
## Installation (Ubuntu 26.04 LTS, amd64 / Wayland)

```bash
sha256sum -c merge-tracks_0.2.2-1_amd64.deb.sha256
```

**SHA256 (`merge-tracks_0.2.2-1_amd64.deb`):** `def456`
EOF
MERGED_IDEM="${TMP_DIR}/merged-idem.md"
assert_ok "merge-release-notes idempotentes Ersetzen" "${MERGE_NOTES}" --existing-file "${MERGED_CRLF}" --install-notes-file "${INSTALL_V2_MD}" --output-file "${MERGED_IDEM}"
check_merged_idem() {
    python3 - "${MERGED_IDEM}" <<'PY'
import pathlib, sys
text = pathlib.Path(sys.argv[1]).read_text(encoding="utf-8")
assert text.count("## Installation (Ubuntu 26.04 LTS, amd64 / Wayland)") == 1
assert "def456" in text and "abc123" not in text
assert text.count("## What's Changed") == 1
assert "* feat: test (#1)" in text
PY
}
assert_ok "merge-release-notes ersetzt Installations-Abschnitt ohne Duplikate" check_merged_idem

echo ""
echo "=== 10. Git-Integrationstests für push-release-version.sh ==="
setup_git_env() {
    local base="$1"
    local bare="${base}/origin.git"
    local work="${base}/work"
    mkdir -p "${base}"
    git init --bare -b main "${bare}" >/dev/null 2>&1
    git clone "${bare}" "${work}" >/dev/null 2>&1
    git -C "${work}" config user.name "Test User"
    git -C "${work}" config user.email "test@example.com"
    make_sync_fixture "${work}" "0.2.1" "version.workspace = true" "0.2.1" "${SYNC_BASE_RELEASES}"
    git -C "${work}" add .
    git -C "${work}" commit -m "chore: initial 0.2.1" >/dev/null 2>&1
    git -C "${work}" push -u origin main >/dev/null 2>&1
}

# 10a. TAG == MAIN mit Änderungen -> main + Tag wandern auf Bump-Commit
G1="${TMP_DIR}/git-case-same"
setup_git_env "${G1}"
git -C "${G1}/work" tag v0.2.2 HEAD
git -C "${G1}/work" push origin v0.2.2 >/dev/null 2>&1
G1_CI="${G1}/ci"
git clone "${G1}/origin.git" "${G1_CI}" >/dev/null 2>&1
git -C "${G1_CI}" checkout --detach v0.2.2 >/dev/null 2>&1
"${SYNC_VERSION}" v0.2.2 --repo-root "${G1_CI}" --date "2026-12-31" >/dev/null
assert_ok "push-release-version: TAG == MAIN mit Änderungen" bash -c "cd '${G1_CI}' && '${PUSH_VERSION}' v0.2.2 0.2.2"
check_g1() {
    local main_sha tag_target changed_files
    main_sha="$(git --git-dir="${G1}/origin.git" rev-parse refs/heads/main)"
    tag_target="$(git --git-dir="${G1}/origin.git" rev-parse 'refs/tags/v0.2.2^{}')"
    [[ "${main_sha}" == "${tag_target}" ]]
    changed_files="$(git --git-dir="${G1}/origin.git" diff-tree --no-commit-id --name-only -r "${main_sha}" | sort | tr '\n' ' ')"
    [[ "${changed_files}" == "Cargo.lock Cargo.toml data/${APP_ID}.metainfo.xml " ]]
}
assert_ok "origin/main und Tag v0.2.2 zeigen auf Bump-Commit (nur 3 Dateien)" check_g1

# 10b. Keine Änderungen -> kein neuer Commit
BEFORE_10B="$(git --git-dir="${G1}/origin.git" rev-parse refs/heads/main)"
assert_ok "push-release-version: keine Änderungen -> No-Op" bash -c "cd '${G1_CI}' && '${PUSH_VERSION}' v0.2.2 0.2.2"
AFTER_10B="$(git --git-dir="${G1}/origin.git" rev-parse refs/heads/main)"
assert_ok "origin/main unverändert bei No-Op" test "${BEFORE_10B}" = "${AFTER_10B}"

# 10c. main ist weiter vorgerückt (TAG ist Vorfahre von main) -> Worktree aktualisiert main, Tag bleibt
G2="${TMP_DIR}/git-case-ahead"
setup_git_env "${G2}"
git -C "${G2}/work" tag v0.2.2 HEAD
G2_TAG_SHA="$(git -C "${G2}/work" rev-parse HEAD)"
echo "later" > "${G2}/work/NOTES.txt"
git -C "${G2}/work" add NOTES.txt
git -C "${G2}/work" commit -m "feat: later commit" >/dev/null 2>&1
git -C "${G2}/work" push origin main v0.2.2 >/dev/null 2>&1
G2_CI="${G2}/ci"
git clone "${G2}/origin.git" "${G2_CI}" >/dev/null 2>&1
git -C "${G2_CI}" checkout --detach v0.2.2 >/dev/null 2>&1
"${SYNC_VERSION}" v0.2.2 --repo-root "${G2_CI}" --date "2026-12-31" >/dev/null
assert_ok "push-release-version: main vorgerückt (Worktree)" bash -c "cd '${G2_CI}' && '${PUSH_VERSION}' v0.2.2 0.2.2"
check_g2() {
    local main_cargo tag_sha
    main_cargo="$(git --git-dir="${G2}/origin.git" show refs/heads/main:Cargo.toml)"
    tag_sha="$(git --git-dir="${G2}/origin.git" rev-parse 'refs/tags/v0.2.2^{}')"
    printf '%s\n' "${main_cargo}" | grep -q 'version = "0.2.2"'
    [[ "${tag_sha}" == "${G2_TAG_SHA}" ]]
}
assert_ok "main auf 0.2.2 aktualisiert, Tag bleibt auf ursprünglichem Commit" check_g2

# 10d. main bereits auf 0.3.0 -> kein Downgrade bei Tag v0.2.2
G3="${TMP_DIR}/git-case-newer"
setup_git_env "${G3}"
git -C "${G3}/work" tag v0.2.2 HEAD
"${SYNC_VERSION}" v0.3.0 --repo-root "${G3}/work" --date "2027-01-05" >/dev/null
git -C "${G3}/work" add .
git -C "${G3}/work" commit -m "chore: bump 0.3.0" >/dev/null 2>&1
git -C "${G3}/work" push origin main v0.2.2 >/dev/null 2>&1
G3_MAIN_BEFORE="$(git --git-dir="${G3}/origin.git" rev-parse refs/heads/main)"
G3_CI="${G3}/ci"
git clone "${G3}/origin.git" "${G3_CI}" >/dev/null 2>&1
git -C "${G3_CI}" checkout --detach v0.2.2 >/dev/null 2>&1
"${SYNC_VERSION}" v0.2.2 --repo-root "${G3_CI}" --date "2026-12-31" >/dev/null
assert_ok "push-release-version: main bereits 0.3.0 -> kein Downgrade" bash -c "cd '${G3_CI}' && '${PUSH_VERSION}' v0.2.2 0.2.2"
G3_MAIN_AFTER="$(git --git-dir="${G3}/origin.git" rev-parse refs/heads/main)"
assert_ok "origin/main unverändert bei bereits höherer Version" test "${G3_MAIN_BEFORE}" = "${G3_MAIN_AFTER}"

# 10e. Tag auf separatem Branch (kein Vorfahre von main) -> main bleibt unverändert
G4="${TMP_DIR}/git-case-branch"
setup_git_env "${G4}"
G4_MAIN_BEFORE="$(git --git-dir="${G4}/origin.git" rev-parse refs/heads/main)"
git -C "${G4}/work" checkout -b release-branch >/dev/null 2>&1
echo "branch" > "${G4}/work/BRANCH.txt"
git -C "${G4}/work" add BRANCH.txt
git -C "${G4}/work" commit -m "chore: branch commit" >/dev/null 2>&1
git -C "${G4}/work" tag v0.2.2 HEAD
git -C "${G4}/work" push origin release-branch v0.2.2 >/dev/null 2>&1
G4_CI="${G4}/ci"
git clone "${G4}/origin.git" "${G4_CI}" >/dev/null 2>&1
git -C "${G4_CI}" checkout --detach v0.2.2 >/dev/null 2>&1
"${SYNC_VERSION}" v0.2.2 --repo-root "${G4_CI}" --date "2026-12-31" >/dev/null
assert_ok "push-release-version: Tag auf separatem Branch" bash -c "cd '${G4_CI}' && '${PUSH_VERSION}' v0.2.2 0.2.2"
G4_MAIN_AFTER="$(git --git-dir="${G4}/origin.git" rev-parse refs/heads/main)"
assert_ok "origin/main unverändert bei Tag auf separatem Branch" test "${G4_MAIN_BEFORE}" = "${G4_MAIN_AFTER}"

echo ""
echo "Alle ${PASS_COUNT} Tests erfolgreich bestanden."
