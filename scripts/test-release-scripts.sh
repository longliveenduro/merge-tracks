#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
APP_ID="io.github.longliveenduro.mergetracks"
VERIFY_VERSION="${SCRIPT_DIR}/verify-release-version.sh"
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
echo "=== 4. Negativtest für verify-deb.sh ==="
assert_fail "verify-deb.sh mit fehlender .deb-Datei" "${VERIFY_DEB}" "${TMP_DIR}/nicht-vorhanden.deb"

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

# 3. Steps im release-Job parsen
steps: list[dict[str, object]] = []
in_steps = False
raw_steps: list[list[str]] = []
for line in jobs["release"]:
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

package_idx = next((i for i, s in enumerate(steps) if s.get("id") == "package"), None)
attest_uses_re = re.compile(r"^actions/attest@[0-9a-f]{40}\s+#\s+\S+")
attest_idx = next(
    (i for i, s in enumerate(steps) if attest_uses_re.match(str(s.get("uses", "")))),
    None,
)
release_idx = next(
    (i for i, s in enumerate(steps) if "gh release create" in str(s.get("run", ""))),
    None,
)

if package_idx is None:
    fail("Step mit id: package im release-Job nicht gefunden")
if attest_idx is None:
    fail("Step mit SHA-gepinntem actions/attest@<40-hex-sha> # <version> im release-Job nicht gefunden")
if release_idx is None:
    fail("Step mit 'gh release create' im release-Job nicht gefunden")
if not (package_idx < attest_idx < release_idx):
    fail(
        f"Falsche Step-Reihenfolge: package={package_idx}, attest={attest_idx}, "
        f"release={release_idx} (erwartet: package < attest < release)"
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

# 4. Keine direkte ${{ ... }}-Interpolation in run:-Blöcken der gesamten Datei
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

print("release.yml Prüfungen OK (Permissions, actions/attest@<sha>, Reihenfolge, Release Notes, env-Isolation).")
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
echo "Alle ${PASS_COUNT} Tests erfolgreich bestanden."
