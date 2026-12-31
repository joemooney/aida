#!/bin/bash
# trace:BUG-1786 | ai:antigravity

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
source "$SCRIPT_DIR/lib/approved_fixture.sh"
TEST_DIR=$(mktemp -d)
trap 'rm -rf "$TEST_DIR"' EXIT

mkdir "$TEST_DIR/project"
cd "$TEST_DIR/project"
git init -b main >/dev/null
git config user.email "test@example.com"
git config user.name "Test"

# Setup initial requirement
"$AIDA" init --footprint minimal --force
SPEC=$(approved_fixture bug "test spec")
git add .
git commit -m "init" >/dev/null

# Mock session role
export AIDA_SESSION_ROLE=advisor
export AIDA_SESSION_ID=test1234

# Run session start to claim interactive
"$AIDA" session start --owns "$SPEC" --role advisor --base main

# Assert the PhaseEntered event has slug: implementer
EVENTS=$(cat .aida/events.jsonl)
if ! echo "$EVENTS" | grep -q '"slug":"implementer"'; then
  echo -e "\033[0;31mFAIL\033[0m: expected slug: implementer"
  echo "$EVENTS"
  exit 1
fi

echo -e "\033[0;32mPASS\033[0m"
