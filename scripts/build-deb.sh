#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
APP_ID="io.github.longliveenduro.mergetracks"

cd "${REPO_ROOT}"

if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "data/${APP_ID}.desktop"
fi

if command -v appstreamcli >/dev/null 2>&1; then
    appstreamcli validate --pedantic --strict --no-net "data/${APP_ID}.metainfo.xml"
fi

if ! command -v cargo-deb >/dev/null 2>&1; then
    echo "Fehler: 'cargo-deb' ist nicht installiert." >&2
    echo "Bitte installieren mit: cargo install cargo-deb" >&2
    exit 1
fi

rm -rf target/debian
cargo build --release -p merge-tracks-cli -p merge-tracks-gui
cargo deb -p merge-tracks-gui --no-build

DEB_FILE="$(ls -1t target/debian/merge-tracks_*.deb | head -n 1)"
echo ""
echo "Paket erstellt: ${DEB_FILE}"
if command -v dpkg-deb >/dev/null 2>&1 \
    && command -v desktop-file-validate >/dev/null 2>&1 \
    && command -v appstreamcli >/dev/null 2>&1 \
    && command -v strings >/dev/null 2>&1; then
    "${SCRIPT_DIR}/verify-deb.sh" "${DEB_FILE}" --skip-source-metadata
elif command -v dpkg-deb >/dev/null 2>&1; then
    dpkg-deb --info "${DEB_FILE}"
fi
