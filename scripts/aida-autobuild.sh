#!/usr/bin/env bash
# Operator-installed host cron, every 30 minutes. trace:TASK-3812 | ai:codex
# Promotes the newest commit on origin/main's first-parent line whose CI is
# green and that is newer than the live binary (bounded to 20 commits), not
# only a green tip: merges land faster than CI finishes. trace:BUG-2687 | ai:claude
set -euo pipefail
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
export GIT_TERMINAL_PROMPT=0
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE
# No automatic gc or maintenance from any git this script runs, including
# under `timeout`, which a shell function cannot wrap: a fetch's detached
# auto-gc runs `reflog expire`, which holds HEAD.lock and made a
# fast-forward fail half-applied. Appends to inherited config pairs.
# trace:BUG-2791 | ai:claude
git_config_n=${GIT_CONFIG_COUNT:-0}
[[ "$git_config_n" =~ ^[0-9]+$ ]] || git_config_n=0
export "GIT_CONFIG_KEY_$git_config_n=gc.auto" "GIT_CONFIG_VALUE_$git_config_n=0"
export "GIT_CONFIG_KEY_$((git_config_n + 1))=maintenance.auto" "GIT_CONFIG_VALUE_$((git_config_n + 1))=false"
export GIT_CONFIG_COUNT=$((git_config_n + 2))
unset git_config_n

repo=${AIDA_REPO_DIR:-"$HOME/ai/aida"}
gh_repo=${AIDA_GH_REPO:-joemooney/aida}
log_file=${AIDA_AUTOBUILD_LOG:-"$HOME/.aida/autobuild.log"}
config=.aida/config.toml
dry=0
case "${1:-}:$#" in
    :0) ;;
    --dry-run:1) dry=1 ;;
    *) echo "usage: aida-autobuild.sh [--dry-run]" >&2; exit 2 ;;
esac

log() {
    printf '%s %s\n' "$(date '+%F %T')" "$*" >> "$log_file"
    if (( dry )); then printf '%s\n' "$*"; fi
}
# Refusals and failures also go to stderr, so cron mails them.
skip() { log "skip: $*"; stale_alarm "skip: $*"; exit 0; }
fail() { log "FAILED: $*"; printf 'aida-autobuild FAILED: %s\n' "$*" >&2; stale_alarm "FAILED: $*"; exit 1; }
refuse() { log "REFUSED: $*"; printf 'aida-autobuild REFUSED: %s\n' "$*" >&2; stale_alarm "REFUSED: $*"; exit 1; }

live_sha() {
    local banner stamped resolved
    banner=$(timeout -k 5 15 aida --version) || return 1
    [[ "$banner" =~ ,\ sha\ ([[:xdigit:]]{7,64})(\+dirty)?\)$ ]] || return 1
    stamped=${BASH_REMATCH[1]}
    resolved=$(git rev-parse --verify "$stamped^{commit}" 2>/dev/null) || return 1
    [[ "$resolved" == "${stamped,,}"* ]] || return 1
    printf '%s\n' "$resolved"
}

short() { printf '%s' "${1:0:12}"; }

# Mail the product seat once per live SHA when live is more than 10 main
# commits or 2 hours behind origin/main. Reports only; never exits.
# Before this run's fetch (a refused primary, a failed fetch) the local
# remote-tracking ref is frozen, so read the real tip with a read-only
# ls-remote. A tip this checkout has not fetched cannot be counted or dated;
# on a refusal or failure live is behind it by an unknown amount the
# autobuild cannot close, which alarms. trace:BUG-2791 | ai:claude
fetched=0
stale_alarm() {
    local now behind age msg marker="$log_file.stale-alarm" tip times=() lag
    now=$(live_sha) || return 0
    if (( fetched )); then
        tip=$(git rev-parse -q --verify refs/remotes/origin/main) || return 0
    else
        tip=$(timeout -k 5 30 git ls-remote origin refs/heads/main 2>/dev/null) || return 0
        tip=${tip%%[[:space:]]*}
        [[ "$tip" =~ ^[[:xdigit:]]{40,64}$ ]] || return 0
    fi
    [[ "$tip" != "$now" ]] || return 0
    if git cat-file -e "$tip^{commit}" 2>/dev/null; then
        mapfile -t times < <(git log --first-parent --format=%ct "$now..$tip" 2>/dev/null) || return 0
        (( behind = ${#times[@]} )) || return 0
        age=$(( $(date +%s) - ${times[behind-1]} ))
        (( behind > 10 || age > 7200 )) || return 0
        lag="$behind main commit(s) / $(( age / 3600 ))h"
    else
        # A pre-fetch skip (a build already running) is routine; only a
        # refusal or failure leaves live stuck behind an unfetched tip.
        [[ "$1" != skip:* ]] || return 0
        lag="an unknown number of commits (tip not fetched here)"
    fi
    [[ "$(cat -- "$marker" 2>/dev/null)" != "$now" ]] || return 0
    msg="lane host ${HOSTNAME:-unknown}: live binary ${now:0:12} is $lag behind origin/main ${tip:0:12}. Last autobuild result: $1. Log: $log_file; doctor --lane-host shows the same."
    log "stale alarm: $msg"
    (( !dry )) || return 0
    if timeout -k 5 30 aida mailbox send --to product --queue-for-role \
        --subject "lane-host autobuild stale" "$msg" >>"$log_file" 2>&1; then
        printf '%s\n' "$now" > "$marker" || :
    else
        log "stale alarm: mail to product failed"
    fi
}

cd "$repo" || fail "cannot enter $repo"
primary=$(git rev-parse --show-toplevel) || fail "cannot resolve checkout"
[[ "$PWD" == "$primary" && -d .git ]] || fail "run from the primary checkout root"
# Bound the digits before arithmetic, and interpret leading zeros as decimal.
# trace:TASK-4365 | ai:codex
need=${AIDA_AUTOBUILD_MIN_FREE_GB:-0}
[[ "$need" =~ ^0*([0123456789]{1,4})$ ]] ||
    fail "AIDA_AUTOBUILD_MIN_FREE_GB=$(printf '%q' "$need") must be a whole number of GiB from 0 to 9999"
need=$((10#${BASH_REMATCH[1]}))
# Shared with aida dev build and dev-autopromote. Pass the held descriptor
# to the build so there is no unlocked interval after fast-forwarding.
exec 9<.git || fail "cannot open checkout build lock"
if flock -n -E 75 9; then
    :
elif [[ $? == 75 ]]; then
    skip "build in progress, skipped"
else
    fail "cannot acquire checkout build lock"
fi

clean_main() {
    local status branch hidden
    branch=$(git symbolic-ref -q HEAD) || return 1
    status=$(git status --porcelain --untracked-files=no) || return 1
    hidden=$(git ls-files -v) || return 1
    [[ "$branch" == refs/heads/main && -z "$status" ]] || return 1
    [[ ! -e .git/MERGE_HEAD && ! -e .git/CHERRY_PICK_HEAD &&
       ! -e .git/REVERT_HEAD && ! -d .git/rebase-merge && ! -d .git/rebase-apply &&
       ! -d .git/sequencer ]] || return 1
    # Refuse additional skip-worktree or assume-unchanged entries.
    printf '%s\n' "$hidden" | awk '
        /^[a-zS] / && $0 != "S .aida/config.toml" { found = 1 }
        END { exit found }
    '
}
fetch() {
    timeout -k 5 60 git fetch -q origin refs/heads/main:refs/remotes/origin/main >>"$log_file" 2>&1
}
# A dirty or off-main primary is refused loudly with the changed files and
# the one command that clears it, not skipped quietly every tick.
# trace:BUG-2791 | ai:claude
refuse_unclean() {
    local branch changed fix
    branch=$(git symbolic-ref -q --short HEAD) || branch="detached HEAD"
    changed=$(git status --porcelain --untracked-files=no 2>&1 | head -n 20 | tr '\n' ' ') || :
    if [[ "$branch" != main ]]; then
        fix="git -C $primary switch main"
    elif [[ -n "$changed" ]]; then
        fix="git -C $primary stash push -m autobuild-salvage"
    else
        fix="git -C $primary status (finish or abort the merge/rebase, or clear extra skip-worktree/assume-unchanged entries)"
    fi
    refuse "primary checkout must be on main with no visible tracked changes or other hidden entries (branch: $branch; changed: ${changed:-none}); recover with: $fix, then rerun the autobuild"
}

clean_main || refuse_unclean
fetch || fail "fetch failed"
fetched=1
tip=$(git rev-parse --verify refs/remotes/origin/main)
head=$(git rev-parse --verify HEAD)
git merge-base --is-ancestor "$head" "$tip" || skip "main cannot fast-forward to $tip"
live=$(live_sha) || live=
# Newest first: stop at the live commit (nothing older is newer than live)
# and after HEAD (nothing older can be fast-forwarded to). A red, pending or
# missing CI run is passed over, never promoted.
target=
passed=()
revs=$(git rev-list --first-parent --max-count=20 "$tip" --) || fail "cannot list origin/main history"
mapfile -t line <<<"$revs"
for commit in "${line[@]}"; do
    [[ "$commit" =~ ^[[:xdigit:]]{40}$ ]] || fail "unexpected rev-list output: $commit"
    if [[ -n "$live" && "$commit" == "$live" && "$head" == "$live" ]]; then
        # Nothing newer than live is green. When live is origin/main itself,
        # still verify the launcher below.
        if (( ${#passed[@]} == 0 )); then target=$live; fi
        break
    fi
    # An unreadable CI result (query error or timeout) is unknown: passed
    # over like a red one, and the walk goes on to the next older commit.
    # Only a successful query reporting success selects a commit.
    # trace:BUG-2687 | ai:claude
    if ci=$(timeout -k 5 30 gh run list -R "$gh_repo" --branch main --workflow CI --commit "$commit" \
        --limit 1 --json status,conclusion --jq '.[0] // empty | [.status,.conclusion] | join(" ")' \
        2>>"$log_file"); then
        :
    else
        rc=$?
        ci="CI unknown (query failed, exit $rc)"
    fi
    if [[ "$ci" == 'completed success' ]]; then
        target=$commit
        break
    fi
    passed+=("$(short "$commit") ${ci:-no CI run}")
    [[ "$commit" != "$head" && "$commit" != "$live" ]] || break
done
if (( ${#passed[@]} )); then
    log "newer commits passed over: $(IFS=';'; printf '%s' "${passed[*]}")"
fi
[[ -n "$target" ]] || skip "no green commit newer than live ${live:-unknown} on origin/main $(short "$tip")"
if [[ -n "$live" && "$target" != "$live" ]]; then
    git merge-base --is-ancestor "$live" "$target" ||
        skip "newest green $target does not contain live $live"
fi
git merge-base --is-ancestor "$head" "$target" || skip "main cannot fast-forward to newest green $target"
log "promotion target: newest green $target (origin/main $(short "$tip"))"

# origin/main may move on meanwhile; the chosen commit stays valid while it
# remains an ancestor of origin/main.
on_main() {
    git merge-base --is-ancestor "$target" refs/remotes/origin/main
}
# Optional memory floor (GiB, 0 = off): check up to 30 times, 20 seconds apart,
# for that much available memory, then skip. Nothing has been changed yet, so
# the next run starts again from the same state. trace:TASK-HOME-2163 | ai:claude
memory_checked=0
if (( need && !dry )) && [[ "$target" != "$live" ]]; then
    for (( tries = 30; ; tries-- )); do
        free=$(awk '/^MemAvailable:/ { print int($2 / 1048576) }' /proc/meminfo) || free=
        [[ "$free" =~ ^[0-9]+$ ]] || fail "cannot read available memory"
        (( free < need )) || break
        (( tries )) || skip "only $free GiB memory available, $need needed to build $target"
        sleep 20
    done
    memory_checked=1
fi
clean_main || skip "checkout changed while checking CI"
[[ "$(git rev-parse HEAD)" == "$head" ]] && on_main || skip "HEAD moved or origin/main no longer contains $target"

backup=
restore_override() {
    local current candidate
    trap - EXIT
    if [[ -n "$backup" ]]; then
        current=$(git rev-parse HEAD) || current=
        case "$current" in
            "$target") candidate="$backup/rebased" ;;
            "$head") candidate="$backup/original" ;;
            *) fail "checkout moved during fast-forward; recover override from $backup" ;;
        esac
        # A failed merge should leave the old checkout at the base. If an
        # unexpected writer edited config in the meantime, keep both copies.
        [[ -d .aida && ! -L .aida && -f "$config" && ! -L "$config" ]] ||
            fail "config path changed during fast-forward; recover override from $backup"
        if ! cmp -s "$config" "$backup/base" &&
           ! cmp -s "$config" "$backup/target" &&
           ! cmp -s "$config" "$candidate"; then
            fail "config changed during fast-forward; recover override from $backup"
        fi
        cp -p -- "$candidate" "$config" && git update-index --skip-worktree -- "$config" ||
            fail "could not restore config override from $backup"
        rm -rf -- "$backup"
    fi
}

entry=$(git ls-files -v -- "$config")
if [[ "$entry" == "S $config" ]]; then
    [[ -d .aida && ! -L .aida && -f "$config" && ! -L "$config" ]] || fail "hidden config must be a regular file"
    old_entry=$(git ls-tree "$head" -- "$config")
    new_entry=$(git ls-tree "$target" -- "$config")
    [[ "${old_entry%% *}" == 100644 && "${new_entry%% *}" == 100644 ]] ||
        skip "hidden config changed type or mode"
    if [[ "$(git rev-parse "$head:$config")" != "$(git rev-parse "$target:$config")" ]]; then
        scratch=$(mktemp -d "${TMPDIR:-/tmp}/aida-autobuild.XXXXXXXX")
        trap 'rm -rf -- "$scratch"' EXIT
        cp -p -- "$config" "$scratch/original"
        git show "$head:$config" > "$scratch/base"
        git show "$target:$config" > "$scratch/target"
        cp -p -- "$scratch/original" "$scratch/rebased"
        git merge-file "$scratch/rebased" "$scratch/base" "$scratch/target" >>"$log_file" 2>&1 ||
            skip "incoming config conflicts with the host override"
        python3 -c 'import sys, tomllib; tomllib.load(open(sys.argv[1], "rb"))' \
            "$scratch/rebased" >>"$log_file" 2>&1 || fail "rebased host config is not valid TOML"
        (( !dry )) || skip "dry run would fast-forward to $target with host override"
        cmp -s "$config" "$scratch/original" || skip "host override changed during preparation"
        backup=$scratch
        log "config override recovery copy: $backup/original"
        trap 'rc=$?; restore_override; exit "$rc"' EXIT
        trap 'exit 130' INT
        trap 'exit 143' TERM
        git update-index --no-skip-worktree -- "$config"
        git checkout-index -f -- "$config"
    fi
fi
(( !dry )) || skip "dry run would check live binary at $target"

# Fast-forward in two steps, so a failure can be undone: update index and
# worktree (read-tree refuses to overwrite untracked or ignored files), then
# move main (update-ref also locks HEAD for its reflog). On any failure put
# the tree back at $head and prove it, or say exactly what is left.
# trace:BUG-2791 | ai:claude
at_head() {
    [[ "$(git rev-parse HEAD)" == "$head" ]] && git diff-index --cached --quiet "$head" -- &&
        [[ -z "$(git status --porcelain --untracked-files=no)" ]]
}
undo_fast_forward() {
    git update-index -q --refresh >/dev/null 2>&1 || :
    if [[ "$(git rev-parse HEAD)" == "$head" ]] && git diff-index --cached --quiet "$target" --; then
        git -c core.hooksPath=/dev/null read-tree -m -u "$target" "$head" >>"$log_file" 2>&1 || return 1
    fi
    at_head
}
if [[ "$head" != "$target" ]]; then
    git update-index -q --refresh >/dev/null 2>&1 || :
    if ! { git -c core.hooksPath=/dev/null read-tree -m -u "$head" "$target" >>"$log_file" 2>&1 &&
           git -c core.hooksPath=/dev/null update-ref -m "autobuild: fast-forward to $target" refs/heads/main "$target" "$head" >>"$log_file" 2>&1; }; then
        undo_fast_forward || fail "main could not fast-forward to $target and the checkout was NOT restored (changed: $(git status --porcelain --untracked-files=no 2>&1 | head -n 20 | tr '\n' ' ')); recover with: git -C $primary stash push -m autobuild-salvage"
        fail "main could not fast-forward to $target; checkout restored unchanged at $head"
    fi
fi
if [[ -n "$backup" ]]; then
    # Restore immediately, including on a failed merge via the EXIT trap.
    restore_override
    backup=
    trap - EXIT INT TERM
fi

clean_main || fail "checkout is no longer clean main"
[[ "$(git rev-parse HEAD)" == "$target" ]] && on_main ||
    fail "main is no longer the verified green commit $target on origin/main"
live=$(live_sha) || live=
built=0
if [[ -z "$live" || "$target" != "$live" ]]; then
    if (( need && !memory_checked )); then
        skip "live version changed during the run; the next run checks memory before building"
    fi
    log "building $target (live ${live:-unknown})"
    AIDA_AUTOBUILD_LOCK_FD=9 AIDA_AUTOBUILD_TARGET=$target aida dev build >>"$log_file" 2>&1 ||
        fail "aida dev build failed for $target"
    live=$(live_sha) || fail "cannot read promoted binary SHA"
    [[ "$target" == "$live" ]] || fail "live binary $live does not match $target"
    built=1
fi
timeout -k 5 30 "$HOME/lane-start.sh" --check >>"$log_file" 2>&1 || fail "lane-start --check failed for $live"
if (( built )); then log "promoted and verified: $target"; fi
