#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
APP_ID="io.github.longliveenduro.mergetracks"

usage() {
    cat <<EOF
Verwendung: $0 <tag> <version> [--remote <name>] [--branch <name>]

Committet und pusht aktualisierte Release-Dateien (Cargo.toml, optional Cargo.lock,
data/${APP_ID}.metainfo.xml) sicher zurück auf den Zielbranch (Standard: origin/main)
und zieht das annotierte Tag nach, falls Tag und Branch auf demselben Basis-Commit standen.
EOF
}

TAG=""
VERSION=""
REMOTE="origin"
BRANCH="main"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --remote)
            if [[ $# -lt 2 ]]; then
                echo "Fehler: --remote benötigt einen Wert." >&2
                exit 1
            fi
            REMOTE="$2"
            shift 2
            ;;
        --branch)
            if [[ $# -lt 2 ]]; then
                echo "Fehler: --branch benötigt einen Wert." >&2
                exit 1
            fi
            BRANCH="$2"
            shift 2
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
            if [[ -z "${TAG}" ]]; then
                TAG="$1"
            elif [[ -z "${VERSION}" ]]; then
                VERSION="$1"
            else
                echo "Fehler: Unerwartetes Argument '$1'." >&2
                usage >&2
                exit 1
            fi
            shift
            ;;
    esac
done

if [[ -z "${TAG}" || -z "${VERSION}" ]]; then
    echo "Fehler: Sowohl <tag> als auch <version> müssen angegeben werden." >&2
    usage >&2
    exit 1
fi

AUTHOR_NAME="${GIT_AUTHOR_NAME:-github-actions[bot]}"
AUTHOR_EMAIL="${GIT_AUTHOR_EMAIL:-41898282+github-actions[bot]@users.noreply.github.com}"
COMMIT_MSG="chore(release): Version ${VERSION} in Cargo.toml und Metadaten aktualisieren"

git_bot() {
    git -c "user.name=${AUTHOR_NAME}" -c "user.email=${AUTHOR_EMAIL}" "$@"
}

collect_sync_files() {
    local root="$1"
    local -n out_ref="$2"
    out_ref=("Cargo.toml")
    if [[ -f "${root}/Cargo.lock" ]]; then
        out_ref+=("Cargo.lock")
    fi
    out_ref+=("data/${APP_ID}.metainfo.xml")
}

SYNC_FILES=()
collect_sync_files "." SYNC_FILES

if [[ -z "$(git status --porcelain -- "${SYNC_FILES[@]}")" ]]; then
    echo "Release-Dateien für Version '${VERSION}' sind bereits aktuell – kein Commit nötig."
    exit 0
fi

git fetch "${REMOTE}" "+refs/heads/${BRANCH}:refs/remotes/${REMOTE}/${BRANCH}"
TAG_SHA="$(git rev-parse HEAD)"
MAIN_SHA="$(git rev-parse "refs/remotes/${REMOTE}/${BRANCH}")"

if [[ "${TAG_SHA}" == "${MAIN_SHA}" ]]; then
    git add -- "${SYNC_FILES[@]}"
    git_bot commit -m "${COMMIT_MSG}"
    BUMP_SHA="$(git rev-parse HEAD)"

    if git push "${REMOTE}" "HEAD:refs/heads/${BRANCH}"; then
        git_bot tag -f -a "${TAG}" -m "Release ${TAG}" "${BUMP_SHA}"
        git push --force "${REMOTE}" "refs/tags/${TAG}"
        echo "Release-Bump auf ${REMOTE}/${BRANCH} gepusht und Tag '${TAG}' auf ${BUMP_SHA} aktualisiert."
        exit 0
    fi

    echo "Hinweis: Paralleler Push auf ${REMOTE}/${BRANCH} erkannt – wechsle auf Worktree-Fallback."
    git reset --mixed "${TAG_SHA}"
fi

git fetch "${REMOTE}" "+refs/heads/${BRANCH}:refs/remotes/${REMOTE}/${BRANCH}"
if ! git merge-base --is-ancestor "${TAG_SHA}" "refs/remotes/${REMOTE}/${BRANCH}"; then
    echo "Hinweis: Tag '${TAG}' (${TAG_SHA}) ist kein Vorfahre von ${REMOTE}/${BRANCH} – Branch bleibt unverändert."
    exit 0
fi

WT_ROOT=""
WT_DIR=""
cleanup_worktree() {
    if [[ -n "${WT_DIR}" ]]; then
        git worktree remove --force "${WT_DIR}" >/dev/null 2>&1 || true
        WT_DIR=""
    fi
    if [[ -n "${WT_ROOT}" ]]; then
        rm -rf "${WT_ROOT}"
        WT_ROOT=""
    fi
}
trap cleanup_worktree EXIT

for ATTEMPT in 1 2 3; do
    WT_ROOT="$(mktemp -d)"
    WT_DIR="${WT_ROOT}/wt"
    git worktree add --detach "${WT_DIR}" "refs/remotes/${REMOTE}/${BRANCH}" >/dev/null

    "${SCRIPT_DIR}/sync-release-version.sh" "${TAG}" --repo-root "${WT_DIR}" --if-newer

    WT_SYNC_FILES=()
    collect_sync_files "${WT_DIR}" WT_SYNC_FILES

    if [[ -z "$(git -C "${WT_DIR}" status --porcelain -- "${WT_SYNC_FILES[@]}")" ]]; then
        echo "Hinweis: ${REMOTE}/${BRANCH} enthält bereits Version >= ${VERSION} – kein Push nötig."
        cleanup_worktree
        exit 0
    fi

    git -C "${WT_DIR}" add -- "${WT_SYNC_FILES[@]}"
    git -C "${WT_DIR}" -c "user.name=${AUTHOR_NAME}" -c "user.email=${AUTHOR_EMAIL}" commit -m "${COMMIT_MSG}"

    if git -C "${WT_DIR}" push "${REMOTE}" "HEAD:refs/heads/${BRANCH}"; then
        BUMP_SHA="$(git -C "${WT_DIR}" rev-parse HEAD)"
        echo "Release-Bump (${BUMP_SHA}) per Worktree auf ${REMOTE}/${BRANCH} gepusht. Tag '${TAG}' bleibt auf ${TAG_SHA}, da ${BRANCH} neuere Commits enthält."
        cleanup_worktree
        exit 0
    fi

    cleanup_worktree
    if [[ "${ATTEMPT}" -lt 3 ]]; then
        echo "Hinweis: Push-Versuch ${ATTEMPT}/3 auf ${REMOTE}/${BRANCH} fehlgeschlagen – hole aktuellen Stand und versuche erneut."
        git fetch "${REMOTE}" "+refs/heads/${BRANCH}:refs/remotes/${REMOTE}/${BRANCH}"
    fi
done

echo "Fehler: Release-Bump konnte nach 3 Versuchen nicht auf ${REMOTE}/${BRANCH} gepusht werden." >&2
exit 1
