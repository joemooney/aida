#!/usr/bin/env bash
# trace:BUG-3160 | ai:codex
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
real_git=$(command -v git)
export real_git calls="$tmp/calls"
cd "$tmp"

cat >git <<'EOF'
#!/usr/bin/env bash
if [[ $1 == fetch ]]; then
  echo "$*" >>"$calls"
  n=$(wc -l <"$calls")
  if [[ $mode == both || ($mode == first && $n == 1) ]]; then
    echo "swallowed fetch $n"
    exit 0
  fi
  if [[ $mode == error && $n == 1 ]]; then exit 1; fi
fi
exec "$real_git" -c maintenance.auto=false -c gc.auto=0 "$@"
EOF
chmod +x git
export PATH="$tmp:$PATH" mode=real

git -c maintenance.auto=false -c gc.auto=0 init -q -b main remote
cd remote
commit() {
  git -c maintenance.auto=false -c gc.auto=0 -c user.name=fixture -c user.email=fixture@example.com \
    commit -q --allow-empty -m "$1"
}
commit fork
git -c maintenance.auto=false -c gc.auto=0 switch -qc topic
commit one
commit two
commit three
git -c maintenance.auto=false -c gc.auto=0 switch -q main
commit advance
commit tip
git -c maintenance.auto=false -c gc.auto=0 switch -q --orphan unrelated
commit separate

checkout() {
  echo "case $1"
  cd "$tmp"
  git -c maintenance.auto=false -c gc.auto=0 clone -q --depth 1 -b "$2" "file://$tmp/remote" "$1"
  cd "$1"
  mode=real
  git -c maintenance.auto=false -c gc.auto=0 fetch -q origin main:refs/remotes/origin/main
  : >"$calls"
  mode=$3
}
run() {
  rc=0
  bash "$root/scripts/ci-merge-base.sh" main >out 2>&1 || rc=$?
  cat out
}
expect() {
  [[ $rc == "$1" && $(wc -l <"$calls") == "$2" ]]
}

checkout a topic real
run
echo "case g"
grep -Fx "fetch --no-tags --depth=200 origin +refs/heads/main:refs/remotes/origin/main +$(git rev-parse HEAD):refs/remotes/pull/ci-merge-base/merge" "$calls"
echo "case a"
expect 0 1
[[ $(git log --format=%s origin/main..HEAD) == $'three\ntwo\none' ]]

checkout b topic first
run
expect 0 2
grep -F -- '--unshallow origin +refs/heads/main:refs/remotes/origin/main' "$calls"

checkout c topic both
run
expect 2 2
grep -F 'swallowed fetch 1' out
grep -F 'swallowed fetch 2' out
grep -F 'shallow: true' out
rc=0
bash "$root/scripts/check-help-golden-cochange.sh" origin/main || rc=$?
[[ $rc == 2 ]]

checkout d topic error
run
expect 0 2

checkout e main real
run
expect 0 0

checkout f unrelated real
run
expect 2 2
grep -F 'shallow: false' out
