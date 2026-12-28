#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
APP_ID="io.github.longliveenduro.mergetracks"
LEGACY_APP_ID="io.github.longliveenduro.MergeTracks"
PREFIX="${PREFIX:-${HOME}/.local}"
NO_BUILD=0

for arg in "$@"; do
    case "${arg}" in
        --no-build)
            NO_BUILD=1
            ;;
        -h|--help)
            echo "Verwendung: [PREFIX=/pfad] $0 [--no-build]"
            echo "Standard-PREFIX: \$HOME/.local"
            exit 0
            ;;
        *)
            echo "Unbekannte Option: ${arg}" >&2
            exit 1
            ;;
    esac
done

cd "${REPO_ROOT}"

if [[ "${NO_BUILD}" -eq 0 ]]; then
    cargo build --release -p merge-tracks-cli -p merge-tracks-gui
fi

install -Dm755 "target/release/merge-tracks" "${PREFIX}/bin/merge-tracks"
install -Dm755 "target/release/merge-tracks-gui" "${PREFIX}/bin/merge-tracks-gui"

# Ältere v0.1.0-Dateien mit Großschreibung bereinigen, um doppelte Starter zu vermeiden.
rm -f \
    "${PREFIX}/share/applications/${LEGACY_APP_ID}.desktop" \
    "${PREFIX}/share/icons/hicolor/scalable/apps/${LEGACY_APP_ID}.svg" \
    "${PREFIX}/share/icons/hicolor/symbolic/apps/${LEGACY_APP_ID}-symbolic.svg" \
    "${PREFIX}/share/metainfo/${LEGACY_APP_ID}.metainfo.xml"

DESKTOP_DEST="${PREFIX}/share/applications/${APP_ID}.desktop"
install -Dm644 "data/${APP_ID}.desktop" "${DESKTOP_DEST}"
if [[ "${PREFIX}" != "/usr" ]]; then
    escaped_exec="$(printf '%s\n' "${PREFIX}/bin/merge-tracks-gui" | sed 's/[&|\\]/\\&/g')"
    sed -i "s|^Exec=merge-tracks-gui$|Exec=${escaped_exec}|" "${DESKTOP_DEST}"
fi

install -Dm644 \
    "data/icons/hicolor/scalable/apps/${APP_ID}.svg" \
    "${PREFIX}/share/icons/hicolor/scalable/apps/${APP_ID}.svg"
install -Dm644 \
    "data/icons/hicolor/symbolic/apps/${APP_ID}-symbolic.svg" \
    "${PREFIX}/share/icons/hicolor/symbolic/apps/${APP_ID}-symbolic.svg"
install -Dm644 \
    "data/${APP_ID}.metainfo.xml" \
    "${PREFIX}/share/metainfo/${APP_ID}.metainfo.xml"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${PREFIX}/share/applications" >/dev/null 2>&1 || true
fi
if command -v gtk4-update-icon-cache >/dev/null 2>&1; then
    gtk4-update-icon-cache -f -t "${PREFIX}/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "merge-tracks wurde nach '${PREFIX}' installiert."
echo "Starter: ${DESKTOP_DEST}"
