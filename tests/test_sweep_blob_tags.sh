#!/bin/bash
set -euxo pipefail

# trace:TASK-1566 | ai:claude
# Test for sweep-blob-tags.py

# trace:TASK-4435 | ai:codex
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=maintenance.auto GIT_CONFIG_VALUE_0=false GIT_CONFIG_KEY_1=gc.auto GIT_CONFIG_VALUE_1=0
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
source "$SCRIPT_DIR/lib/isolated_home.sh"
aida_isolate_home
AIDA="${AIDA_BIN:-${CARGO_TARGET_DIR:-$PROJECT_ROOT/target}/debug/aida}"
SWEEP_SCRIPT="$PROJECT_ROOT/scripts/sweep-blob-tags.py"
TMP_DIR=$(mktemp -d)
trap 'rm -rf "$TMP_DIR"' EXIT

cd "$TMP_DIR"
git init --initial-branch=main
"$AIDA" init --footprint minimal --name test_proj

# Create a test object
TASK_ID=$("$AIDA" add --type task --title "Test task" --prefix TASK | awk '/^Added:/ {print $2}')
FILE_PATH=$(find .aida-store/objects -name "$TASK_ID.yaml")

# Remove any existing tags keys and items using awk or python. 
# It's easier to just use awk or python to ensure portability without relying on sed -i
python3 -c '
import sys, yaml
with open(sys.argv[1], "r") as f: data = yaml.safe_load(f)
data["tags"] = ["clean-tag", "blob1 blob2"]
with open(sys.argv[1], "w") as f: yaml.safe_dump(data, f, sort_keys=False)
' "$FILE_PATH"

# AC5: A control: an object with a colon-namespaced tag (severity:major) and no blob
CONTROL_ID=$("$AIDA" add --type task --title "Control task" --prefix TASK | awk '/^Added:/ {print $2}')
CONTROL_FILE=$(find .aida-store/objects -name "$CONTROL_ID.yaml")

python3 -c '
import sys, yaml
with open(sys.argv[1], "r") as f: data = yaml.safe_load(f)
data["tags"] = ["severity:major", "clean-tag2"]
with open(sys.argv[1], "w") as f: yaml.safe_dump(data, f, sort_keys=False)
' "$CONTROL_FILE"

git -C .aida-store commit -qam "Seed fixture tags"

# Capture control file hash
CONTROL_HASH=$(sha256sum "$CONTROL_FILE" | awk '{print $1}')

# Run the sweep script with --apply
mkdir bin
ln -s "$AIDA" bin/aida
export PATH="$PWD/bin:$PATH"
python3 "$SWEEP_SCRIPT" --apply

# Check the current tag list. History also records the original blob verbatim.
python3 - "$FILE_PATH" >current-tags.yaml <<'PYTHON'
import sys
import yaml

with open(sys.argv[1]) as source:
    yaml.safe_dump(yaml.safe_load(source)["tags"], sys.stdout)
PYTHON
FILE_PATH=current-tags.yaml

# Verify the test task
if grep -q "blob1 blob2" "$FILE_PATH"; then
    echo "Error: blob still exists in yaml"
    exit 1
fi

if ! grep -q "\- blob1" "$FILE_PATH"; then
    echo "Error: blob1 not found in yaml list"
    exit 1
fi
if ! grep -q "\- blob2" "$FILE_PATH"; then
    echo "Error: blob2 not found in yaml list"
    exit 1
fi
if ! grep -q "\- clean-tag" "$FILE_PATH"; then
    echo "Error: clean-tag not found in yaml list"
    exit 1
fi

# Verify control task is byte-identical
NEW_CONTROL_HASH=$(sha256sum "$CONTROL_FILE" | awk '{print $1}')
if [ "$CONTROL_HASH" != "$NEW_CONTROL_HASH" ]; then
    echo "Error: control file was modified"
    exit 1
fi

echo "Test passed."
