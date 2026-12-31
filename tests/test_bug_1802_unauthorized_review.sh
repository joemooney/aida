#!/bin/bash
set -euo pipefail

# // trace:BUG-1802 | ai:antigravity

# trace:TASK-4435 | ai:codex
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=maintenance.auto GIT_CONFIG_VALUE_0=false GIT_CONFIG_KEY_1=gc.auto GIT_CONFIG_VALUE_1=0
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
source "$SCRIPT_DIR/lib/isolated_home.sh"
aida_isolate_home
AIDA="${AIDA_BIN:-${CARGO_TARGET_DIR:-$PROJECT_ROOT/target}/debug/aida}"
source "$SCRIPT_DIR/lib/approved_fixture.sh"
TEST_DIR=$(mktemp -d)
trap 'rm -rf "$TEST_DIR"' EXIT

cd "$TEST_DIR"
git init main-repo
cd main-repo
git config user.name "Test User"
git config user.email "test@example.com"

git commit -q --allow-empty -m init
"$AIDA" init --footprint minimal --force
SPEC=$(approved_fixture task "Test task")

source "$SCRIPT_DIR/lib/seat_grant.sh"
export AIDA_USER=fixture
export AIDA_OUTPUT_FORMAT=human
grant=$(aida_seat_grant "$PWD" "$HOME" "$AIDA_USER" implementer)

# Check that implementer seat cannot review
AIDA_SESSION_GRANT="$grant" AIDA_AGENT_NAME=test AIDA_SESSION_ROLE=implementer \
    "$AIDA" review record "$SPEC" --verdict approved --sha HEAD </dev/null 2> error.log || true

if ! grep -q "refused: implementer seat cannot record a review verdict" error.log; then
    echo "FAIL: implementer was allowed to review!"
    cat error.log
    exit 1
fi

# Check that operator cannot review without TTY (which is simulated by running from script)
"$AIDA" review record "$SPEC" --verdict approved --sha HEAD </dev/null 2> error2.log || true

if ! grep -q "role grants require a human at an interactive TTY" error2.log; then
    echo "FAIL: operator was allowed to review without TTY!"
    cat error2.log
    exit 1
fi

echo "PASS: BUG-1802 requirements met"
