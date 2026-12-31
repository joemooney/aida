#!/usr/bin/env bash
# trace:BUG-3160 | ai:codex
set -euo pipefail

base="${1:?usage: ci-merge-base.sh base-branch}"
ref="refs/remotes/origin/$base"
base_spec="+refs/heads/$base:$ref"

has_base() {
  git merge-base "$ref" HEAD 2>/dev/null >/dev/null
}

if has_base; then exit 0; fi

# The forge may have replaced the tested merge commit. Ask for it by SHA
# alongside the base so Git can supply the PR's commit messages too.
head=$(git rev-parse HEAD)
first_rc=0
first=$(git fetch --no-tags --depth=200 origin "$base_spec" \
  "+$head:refs/remotes/pull/ci-merge-base/merge" |& cat) || first_rc=$?
if has_base; then exit 0; fi

options=()
if [[ $(git rev-parse --is-shallow-repository) == true ]]; then
  options+=(--unshallow)
fi
second_rc=0
second=$(git fetch --no-tags "${options[@]}" origin "$base_spec" |& cat) || second_rc=$?
if has_base; then exit 0; fi

printf 'No merge base with origin/%s\nFirst fetch (exit %s)\n%s\nSecond fetch (exit %s)\n%s\nshallow: %s\n' \
  "$base" "$first_rc" "$first" "$second_rc" "$second" "$(git rev-parse --is-shallow-repository)"
exit 2
