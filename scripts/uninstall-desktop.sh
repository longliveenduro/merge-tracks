#!/usr/bin/env bash
set -euo pipefail

APP_ID="io.github.longliveenduro.mergetracks"
LEGACY_APP_ID="io.github.longliveenduro.MergeTracks"
PREFIX="${PREFIX:-${HOME}/.local}"

rm -f \
    "${PREFIX}/bin/merge-tracks" \
    "${PREFIX}/bin/merge-tracks-gui" \
    "${PREFIX}/share/applications/${APP_ID}.desktop" \
    "${PREFIX}/share/icons/hicolor/scalable/apps/${APP_ID}.svg" \
    "${PREFIX}/share/icons/hicolor/symbolic/apps/${APP_ID}-symbolic.svg" \
    "${PREFIX}/share/metainfo/${APP_ID}.metainfo.xml" \
    "${PREFIX}/share/applications/${LEGACY_APP_ID}.desktop" \
    "${PREFIX}/share/icons/hicolor/scalable/apps/${LEGACY_APP_ID}.svg" \
    "${PREFIX}/share/icons/hicolor/symbolic/apps/${LEGACY_APP_ID}-symbolic.svg" \
    "${PREFIX}/share/metainfo/${LEGACY_APP_ID}.metainfo.xml"

if command -v update-desktop-database >/dev/null 2>&1 && [[ -d "${PREFIX}/share/applications" ]]; then
    update-desktop-database "${PREFIX}/share/applications" >/dev/null 2>&1 || true
fi
if command -v gtk4-update-icon-cache >/dev/null 2>&1 && [[ -d "${PREFIX}/share/icons/hicolor" ]]; then
    gtk4-update-icon-cache -f -t "${PREFIX}/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "merge-tracks wurde aus '${PREFIX}' entfernt."
