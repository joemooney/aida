#!/bin/bash
# trace:BUG-1809 | ai:antigravity
set -euo pipefail
# Fixture git runs with automatic maintenance off: a detached repack can
# race the next object write (BUG-2191). `env -i` sites pass the -c pair.
# trace:TASK-1955 | ai:claude (TASK-2010)
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=maintenance.auto GIT_CONFIG_VALUE_0=false GIT_CONFIG_KEY_1=gc.auto GIT_CONFIG_VALUE_1=0

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
# trace:TASK-4435 | ai:codex
source "$SCRIPT_DIR/lib/isolated_home.sh"
aida_isolate_home
AIDA="${AIDA_BIN:-${CARGO_TARGET_DIR:-$PROJECT_ROOT/target}/debug/aida}"
TEST_DIR=$(mktemp -d)
trap 'rm -rf "$TEST_DIR"' EXIT

cd "$TEST_DIR"
git init -q
git config user.email "test@example.com"
git config user.name "Test User"
"$AIDA" init --footprint minimal .
"$AIDA" add --type bug --title "Target"
spec_id=$("$AIDA" list --type bug --format json | jq -er '.[0].display_id')
"$AIDA" cache rebuild

# The cache follows the store HEAD.
git -C .aida-store commit -q --allow-empty -m "advance store"

bin=$(mktemp -d "${XDG_RUNTIME_DIR:-$TEST_DIR}/git-bin.XXXXXX")
trap 'rm -rf "$TEST_DIR" "$bin"' EXIT
real_git=$(command -v git)
cat << GITSCRIPT > "$bin/git"
#!/bin/bash
if [[ "\$*" == *"merge-base --is-ancestor"* ]]; then
    sleep 2
    exit 0
fi
exec "$real_git" "\$@"
GITSCRIPT
chmod +x "$bin/git"
# A noexec temporary mount would silently fall through to the real Git.
"$bin/git" --version >/dev/null

export PATH="$bin:$PATH"
export AIDA_CACHE_READ_WAIT_MS=50

start=$(date +%s)
"$AIDA" show "$spec_id" >/dev/null
end=$(date +%s)

duration=$((end - start))
if [ "$duration" -ge 2 ]; then
    echo "FAIL: aida show hung on git merge-base --is-ancestor ($duration seconds)"
    exit 1
fi

echo "OK"
