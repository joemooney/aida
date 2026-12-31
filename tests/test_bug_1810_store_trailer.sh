#!/bin/bash
set -euo pipefail
# Fixture git runs with automatic maintenance off: a detached repack can
# race the next object write (BUG-2191). `env -i` sites pass the -c pair.
# trace:TASK-1955 | ai:claude (TASK-2010)
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=maintenance.auto GIT_CONFIG_VALUE_0=false GIT_CONFIG_KEY_1=gc.auto GIT_CONFIG_VALUE_1=0

# // trace:BUG-1810 | ai:antigravity

# trace:TASK-4435 | ai:codex
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
source "$SCRIPT_DIR/lib/isolated_home.sh"
aida_isolate_home
TEST_DIR=$(mktemp -d)
trap 'rm -rf "$TEST_DIR"' EXIT

cd "$TEST_DIR"

git init main-repo
cd main-repo
git config user.name "Test User"
git config user.email "test@example.com"
# Remove the custom core.hooksPath, git handles worktree hooks natively via common dir.

echo "Initial" > README.md
git add README.md
git commit -m "Initial commit"
CODE_HEAD=$(git rev-parse HEAD)

git worktree add .aida-store -b aida-store
cd .aida-store
echo "Store" > store.txt
git add store.txt
git commit -m "Store initial"
STORE_HEAD=$(git rev-parse HEAD)
cd ..

cp "$PROJECT_ROOT/aida-core/templates/hooks/aida-store-pair.sh" .git/hooks/prepare-commit-msg
chmod +x .git/hooks/prepare-commit-msg

git worktree add ../linked-worktree -b linked-branch
cd ../linked-worktree
echo "Linked edit" > README.md
git commit -am "Linked commit"

LINKED_COMMIT=$(git rev-parse HEAD)
LINKED_TRAILER=$(git log -1 --format=%B | grep "Aida-Store: " | sed 's/Aida-Store: //' || true)

echo "CODE_HEAD: $CODE_HEAD"
echo "STORE_HEAD: $STORE_HEAD"
echo "LINKED_TRAILER: $LINKED_TRAILER"

if [ -z "$LINKED_TRAILER" ]; then
    echo "FAIL: Trailer is missing"
    exit 1
fi

if [ "$LINKED_TRAILER" = "$CODE_HEAD" ] || [ "$LINKED_TRAILER" = "$LINKED_COMMIT" ]; then
    echo "FAIL: Trailer is code HEAD, not store HEAD"
    exit 1
fi

if [ "$LINKED_TRAILER" != "$STORE_HEAD" ]; then
    echo "FAIL: Trailer $LINKED_TRAILER != $STORE_HEAD"
    exit 1
fi

echo "PASS: Trailer correctly matches store HEAD!"
