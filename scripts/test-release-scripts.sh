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
echo "Alle ${PASS_COUNT} Tests erfolgreich bestanden."
