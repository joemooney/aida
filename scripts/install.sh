#!/usr/bin/env bash
# scripts/install.sh — install a released aida binary.
#
# This is the end-user install path (no Rust toolchain needed). For the
# AIDA-developer install path that uses your in-repo build instead, run
# `make install` from the AIDA repo.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/joemooney/aida/main/scripts/install.sh -o install.sh && bash install.sh
#   ./scripts/install.sh                          # latest release, install to ~/.local/bin
#   ./scripts/install.sh --version v0.4.0         # pin a specific release
#   ./scripts/install.sh --archive aida-linux-x86_64.tar.gz  # offline: a tarball you copied here
#   ./scripts/install.sh --host gitlab            # fetch from gitlab.joemooney.com
#   ./scripts/install.sh --prefix /usr/local/bin  # install to a different directory (may need sudo)
#
# Auto-detects platform via `uname -sm`. Supported targets (Linux only):
#   linux  x86_64
#
# trace:EPIC-1-001 | ai:claude

set -euo pipefail

# The body is one function called on the last line, so a script cut off
# mid-download is a syntax error and runs nothing. trace:TASK-3954 | ai:claude
main() {

# ---- Defaults --------------------------------------------------------------

VERSION="latest"
PREFIX="$HOME/.local/bin"
REPO="joemooney/aida"
HOST="${AIDA_RELEASE_HOST:-github}"
GITLAB_PROJECT_ID="${AIDA_GITLAB_PROJECT_ID:-ai%2Faida}" # trace:STORY-3856 | ai:codex
GITLAB_BASE_URL="${AIDA_GITLAB_BASE_URL:-https://gitlab.joemooney.com}"
ARCHIVE=""

# ---- Arg parsing -----------------------------------------------------------

usage() {
    sed -n '2,18p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            shift
            [ $# -gt 0 ] || { echo "error: --version requires an argument (e.g. v0.4.0)" >&2; exit 1; }
            VERSION=$1
            shift
            ;;
        --prefix)
            shift
            [ $# -gt 0 ] || { echo "error: --prefix requires a directory" >&2; exit 1; }
            PREFIX=$1
            shift
            ;;
        --host)
            shift
            [ $# -gt 0 ] || { echo "error: --host requires github or gitlab" >&2; exit 1; }
            HOST=$1
            shift
            ;;
        --archive)
            shift
            [ $# -gt 0 ] || { echo "error: --archive requires a downloaded release tarball" >&2; exit 1; }
            ARCHIVE=$1
            shift
            ;;
        -h|--help) usage 0 ;;
        *)
            echo "error: unrecognized argument: $1" >&2
            usage 1
            ;;
    esac
done

# ---- Platform detection ----------------------------------------------------

uname_s=$(uname -s)
uname_m=$(uname -m)
# ADR-72: AIDA is Linux-only. Refuse any other OS up front with a clear
# message instead of failing later on a release asset that no longer exists.
# trace:TASK-1723 | ai:claude
case "$uname_s" in
    Linux)  os=linux  ;;
    *)
        echo "aida: only Linux is supported (Windows and macOS are not supported); detected $uname_s." >&2
        exit 1
        ;;
esac
case "$uname_m" in
    x86_64|amd64) arch=x86_64 ;;
    # trace:TASK-DBA5AEFA4A8F4B11AE8F4609AC7DD19A-011 | ai:codex
    arm64|aarch64)
        echo "aida: No arm64 Linux binary is published. Build AIDA from source: https://github.com/joemooney/aida#build-from-source" >&2
        exit 1
        ;;
    *) echo "error: unsupported architecture: $uname_m" >&2; exit 1 ;;
esac
target="${os}-${arch}"
archive_ext="tar.gz"
download_name="aida.tar.gz"


# ---- URL resolution --------------------------------------------------------

case "$HOST" in
    github|GitHub)
        host=github
        ;;
    gitlab|GitLab|gitlab.joemooney.com)
        host=gitlab
        ;;
    *)
        echo "error: unsupported release host: $HOST (expected github or gitlab)" >&2
        exit 1
        ;;
esac

if [ -n "$ARCHIVE" ]; then
    # Offline install: no network lookup at all. trace:TASK-3954 | ai:claude
    asset_url=$ARCHIVE
elif [ "$VERSION" = "latest" ]; then
    if [ "$host" = "github" ]; then
        asset_url="https://github.com/${REPO}/releases/latest/download/aida-${target}.${archive_ext}"
    else
        latest_url="${GITLAB_BASE_URL}/api/v4/projects/${GITLAB_PROJECT_ID}/releases/permalink/latest"
        latest_json=$(curl -fsSL "$latest_url") || download_failed "$latest_url" "the release lookup failed"
        tag=$(printf '%s\n' "$latest_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
        [ -n "$tag" ] || { echo "error: could not resolve latest GitLab release tag" >&2; exit 1; }
        asset_url="${GITLAB_BASE_URL}/api/v4/projects/${GITLAB_PROJECT_ID}/packages/generic/aida/${tag}/aida-${target}.${archive_ext}"
    fi
else
    # Strip any leading "v" the user might have already included to avoid v vv.
    tag="v${VERSION#v}"
    if [ "$host" = "github" ]; then
        asset_url="https://github.com/${REPO}/releases/download/${tag}/aida-${target}.${archive_ext}"
    else
        asset_url="${GITLAB_BASE_URL}/api/v4/projects/${GITLAB_PROJECT_ID}/packages/generic/aida/${tag}/aida-${target}.${archive_ext}"
    fi
fi

# ---- Download + extract ---------------------------------------------------

tmpdir=$(mktemp -d -t aida-install-XXXXXX)
trap 'rm -rf "$tmpdir"' EXIT

if [ -n "$ARCHIVE" ]; then
    [ -s "$ARCHIVE" ] || { echo "error: $ARCHIVE is missing or empty. Nothing was installed." >&2; exit 1; }
    cp "$ARCHIVE" "$tmpdir/$download_name"
else
    echo "Downloading $asset_url"
    # -f makes an HTTP error (403, 404) a failure instead of saving the error
    # page; a cut-off transfer also exits non-zero. trace:TASK-3954 | ai:claude
    curl -fSL -o "$tmpdir/$download_name" "$asset_url" || download_failed "$asset_url" "the download failed"
    [ -s "$tmpdir/$download_name" ] || download_failed "$asset_url" "the download was empty"
fi
# Read the whole archive before installing anything, so a truncated or
# corrupt file stops here. trace:TASK-3954 | ai:claude
tar tzf "$tmpdir/$download_name" >/dev/null 2>&1 \
    || download_failed "$asset_url" "the file is incomplete or is not a release archive"

echo "Extracting..."
if [ "$archive_ext" = "zip" ]; then
    if command -v unzip >/dev/null 2>&1; then
        unzip -q "$tmpdir/$download_name" -d "$tmpdir"
    elif command -v powershell.exe >/dev/null 2>&1 && command -v cygpath >/dev/null 2>&1; then
        win_tmpdir=$(cygpath -w "$tmpdir")
        powershell.exe -NoLogo -NoProfile -Command "Expand-Archive -LiteralPath '$win_tmpdir\\$download_name' -DestinationPath '$win_tmpdir' -Force"
    else
        echo "error: unzip is required to extract the Windows release asset" >&2
        echo "Download and extract manually:" >&2
        echo "  $asset_url" >&2
        exit 1
    fi
else
    tar xzf "$tmpdir/$download_name" -C "$tmpdir"
fi

# ---- Install ---------------------------------------------------------------

# Modern bundles must be complete before installing the first binary.
# Historical single-binary and two-binary releases retain built-in flow.
# trace:STORY-2704 | ai:codex
if [ -f "$tmpdir/aida-porcelain" ] || [ -f "$tmpdir/aida-tui" ]; then
    [ -f "$tmpdir/aida" ] || { echo "error: release bundle missing aida" >&2; exit 1; }
fi

# Only the relative alias shipped by AIDA is owned. Check before any bundle
# member is replaced, including dangling foreign links. trace:STORY-2704 | ai:codex
if [ -f "$tmpdir/aida-porcelain" ] && { [ -e "$PREFIX/aida-flow" ] || [ -L "$PREFIX/aida-flow" ]; }; then
    if [ ! -L "$PREFIX/aida-flow" ] || [ "$(readlink "$PREFIX/aida-flow")" != aida-porcelain ]; then
        echo "error: refusing to replace unrelated $PREFIX/aida-flow" >&2
        exit 1
    fi
fi

# Check the existing TUI by content without running it. trace:STORY-3962
if [ -f "$tmpdir/aida-tui" ] && { [ -e "$PREFIX/aida-tui" ] || [ -L "$PREFIX/aida-tui" ]; }; then
    if [ ! -f "$PREFIX/aida-tui" ] ||
        [ "$(od -An -tx1 -N4 "$PREFIX/aida-tui" | tr -d ' \n')" != 7f454c46 ] ||
        ! grep -aFq 'aida-tui' "$PREFIX/aida-tui"; then
        echo "refusing to replace unrelated $PREFIX/aida-tui" >&2
        exit 1
    fi
fi

mkdir -p "$PREFIX"

# If the destination is not writable, escalate via sudo.
if [ -w "$PREFIX" ]; then
    install_cmd=(install -m 755)
else
    if ! command -v sudo >/dev/null 2>&1; then
        echo "error: $PREFIX is not writable and sudo is not available" >&2
        exit 1
    fi
    echo "Note: $PREFIX is not user-writable; using sudo for install."
    install_cmd=(sudo install -m 755)
fi

# The release tarball has shipped two layouts at different times:
#   v0.4.0 era: a single file named `aida-${target}` (renamed binary).
#   current:    `aida` and its companions at top level.
# Handle both, fail loudly if neither matches (was: silent no-op).
installed_any=0

if [ -f "$tmpdir/aida-${target}" ]; then
    "${install_cmd[@]}" "$tmpdir/aida-${target}" "$PREFIX/aida"
    echo "  installed $PREFIX/aida"
    installed_any=1
fi
if [ -f "$tmpdir/aida" ]; then
    "${install_cmd[@]}" "$tmpdir/aida" "$PREFIX/aida"
    echo "  installed $PREFIX/aida"
    installed_any=1
fi
# trace:STORY-2704 | ai:codex
if [ -f "$tmpdir/aida-porcelain" ]; then
    "${install_cmd[@]}" "$tmpdir/aida-porcelain" "$PREFIX/aida-porcelain"
    if [ -w "$PREFIX" ]; then
        ln -sfnT aida-porcelain "$PREFIX/aida-flow"
    else
        sudo ln -sfnT aida-porcelain "$PREFIX/aida-flow"
    fi
    echo "  installed $PREFIX/aida-porcelain and aida-flow"
fi
if [ -f "$tmpdir/aida-tui" ]; then
    "${install_cmd[@]}" "$tmpdir/aida-tui" "$PREFIX/aida-tui"
    echo "  installed $PREFIX/aida-tui"
fi
if [ -f "$tmpdir/aida.exe" ]; then
    "${install_cmd[@]}" "$tmpdir/aida.exe" "$PREFIX/aida.exe"
    echo "  installed $PREFIX/aida.exe"
    installed_any=1
fi

if [ "$installed_any" = "0" ]; then
    echo "error: extracted tarball at $tmpdir contains no aida binary I recognize." >&2
    echo "       expected one of: aida-${target}, aida, aida.exe" >&2
    echo "       tarball contents:" >&2
    ls -la "$tmpdir" >&2
    exit 1
fi

# trace:STORY-3962 | ai:codex
if [ -f "$PREFIX/aida-server" ] || [ -L "$PREFIX/aida-server" ]; then
    printf '%s\n' "aida-server is no longer part of AIDA; the web pages and server are the separate project aida-web. The old file at $PREFIX/aida-server was left in place."
fi

# ---- Post-install --------------------------------------------------------

case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *)
        echo
        echo "Note: $PREFIX is not on your PATH."
        echo "      Add it to your shell rc, e.g.:"
        echo "        export PATH=\"$PREFIX:\$PATH\""
        ;;
esac

echo
if [ -x "$PREFIX/aida" ]; then
    "$PREFIX/aida" --version 2>/dev/null || echo "(installed; run 'aida --version' to verify)"
elif [ -x "$PREFIX/aida.exe" ]; then
    "$PREFIX/aida.exe" --version 2>/dev/null || echo "(installed; run 'aida.exe --version' to verify)"
else
    echo "(installed; run 'aida --version' or 'aida.exe --version' to verify)"
fi
}

# Say what failed in plain words, name the URL and the offline route, and stop
# before anything is installed. trace:TASK-3954 | ai:claude
download_failed() {
    {
        echo "error: $2: $1"
        echo "       Nothing was installed. Check your network or proxy, and that the release exists."
        echo "       Without direct access, download the release tarball from"
        echo "       https://github.com/${REPO}/releases on another machine, copy it here, and run:"
        echo "         bash install.sh --archive aida-${target:-linux-x86_64}.tar.gz"
    } >&2
    exit 1
}

main "$@"
