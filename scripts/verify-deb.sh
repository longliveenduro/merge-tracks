#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
APP_ID="io.github.longliveenduro.mergetracks"

usage() {
    cat <<EOF
Verwendung: $0 <deb-datei> [--expected-version <semver>] [--skip-source-metadata]

Prüft ein erzeugtes merge-tracks-.deb-Paket sowie Desktop- und AppStream-Metadaten:
  - Package, Version (optional gegen SemVer -> Debian-Upstream mit '~'), Depends, Recommends
  - Vollständiger Dateiinhalt (Binaries, .desktop, Metainfo, Icons, Doku) und Ausführbarkeit
  - desktop-file-validate und appstreamcli validate-tree --pedantic --strict --no-net
EOF
}

DEB_FILE=""
EXPECTED_VERSION=""
SKIP_SOURCE_METADATA=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --expected-version)
            if [[ $# -lt 2 ]]; then
                echo "Fehler: --expected-version benötigt einen Wert." >&2
                exit 1
            fi
            EXPECTED_VERSION="$2"
            shift 2
            ;;
        --skip-source-metadata)
            SKIP_SOURCE_METADATA=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        -*)
            echo "Fehler: Unbekannte Option '$1'." >&2
            usage >&2
            exit 1
            ;;
        *)
            if [[ -n "${DEB_FILE}" ]]; then
                echo "Fehler: Es darf nur genau eine .deb-Datei angegeben werden." >&2
                exit 1
            fi
            DEB_FILE="$1"
            shift
            ;;
    esac
done

if [[ -z "${DEB_FILE}" ]]; then
    echo "Fehler: Keine .deb-Datei angegeben." >&2
    usage >&2
    exit 1
fi

for tool in dpkg-deb desktop-file-validate appstreamcli; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "Fehler: Benötigtes Werkzeug '${tool}' ist nicht installiert." >&2
        exit 1
    fi
done

if [[ ! -f "${DEB_FILE}" ]]; then
    echo "Fehler: .deb-Datei nicht gefunden: ${DEB_FILE}" >&2
    exit 1
fi

if [[ "${SKIP_SOURCE_METADATA}" -eq 0 ]]; then
    desktop-file-validate "${REPO_ROOT}/data/${APP_ID}.desktop"
    appstreamcli validate --pedantic --strict --no-net "${REPO_ROOT}/data/${APP_ID}.metainfo.xml"
fi

echo "=== dpkg-deb --info ==="
dpkg-deb --info "${DEB_FILE}"
echo ""
echo "=== dpkg-deb --contents ==="
CONTENTS="$(dpkg-deb --contents "${DEB_FILE}")"
echo "${CONTENTS}"
echo ""

PKG_NAME="$(dpkg-deb --field "${DEB_FILE}" Package)"
if [[ "${PKG_NAME}" != "merge-tracks" ]]; then
    echo "Fehler: Erwartetes Package 'merge-tracks', gefunden: '${PKG_NAME}'." >&2
    exit 1
fi

if [[ -n "${EXPECTED_VERSION}" ]]; then
    DEB_VERSION="$(dpkg-deb --field "${DEB_FILE}" Version)"
    DEB_UPSTREAM="${DEB_VERSION%-*}"
    EXPECTED_DEBIAN_UPSTREAM="${EXPECTED_VERSION/-/\~}"
    if [[ "${DEB_UPSTREAM}" != "${EXPECTED_DEBIAN_UPSTREAM}" ]]; then
        echo "Fehler: Paketversion stimmt nicht überein (Debian-Version='${DEB_VERSION}', Upstream='${DEB_UPSTREAM}', erwartet='${EXPECTED_DEBIAN_UPSTREAM}')." >&2
        exit 1
    fi
fi

DEPENDS="$(dpkg-deb --field "${DEB_FILE}" Depends)"
for expected in ffmpeg libgtk-4-1 libadwaita-1-0; do
    if ! printf '%s\n' "${DEPENDS}" | grep -qE "(^|[ ,])${expected}([ ,(:]|$)"; then
        echo "Fehler: Fehlende Abhängigkeit in Depends: ${expected} (Depends: ${DEPENDS})" >&2
        exit 1
    fi
done

RECOMMENDS="$(dpkg-deb --field "${DEB_FILE}" Recommends)"
if ! printf '%s\n' "${RECOMMENDS}" | grep -qE "(^|[ ,])gnome-keyring([ ,(:]|$)"; then
    echo "Fehler: Fehlende Empfehlung in Recommends: gnome-keyring (Recommends: ${RECOMMENDS})" >&2
    exit 1
fi

for expected in \
    "./usr/bin/merge-tracks" \
    "./usr/bin/merge-tracks-gui" \
    "./usr/share/applications/${APP_ID}.desktop" \
    "./usr/share/metainfo/${APP_ID}.metainfo.xml" \
    "./usr/share/icons/hicolor/scalable/apps/${APP_ID}.svg" \
    "./usr/share/icons/hicolor/symbolic/apps/${APP_ID}-symbolic.svg" \
    "./usr/share/doc/merge-tracks/Readme.md" \
    "./usr/share/doc/merge-tracks/PACKAGING.md"; do
    escaped="${expected//./\\.}"
    if ! printf '%s\n' "${CONTENTS}" | grep -qE "[[:space:]]${escaped}$"; then
        echo "Fehler: Fehlende Datei im .deb-Inhalt: ${expected}" >&2
        exit 1
    fi
done

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT
dpkg-deb -x "${DEB_FILE}" "${TMP_DIR}"

for bin in usr/bin/merge-tracks usr/bin/merge-tracks-gui; do
    if [[ ! -x "${TMP_DIR}/${bin}" ]]; then
        echo "Fehler: Binary im Paket ist nicht ausführbar oder fehlt: /${bin}" >&2
        exit 1
    fi
done

desktop-file-validate "${TMP_DIR}/usr/share/applications/${APP_ID}.desktop"
appstreamcli validate-tree --pedantic --strict --no-net "${TMP_DIR}"

echo "Paketprüfung OK: ${DEB_FILE}"
