//! Shell helpers and installed wrapper checks.
// trace:STORY-3962 | ai:codex

/// The three states a caller's shell wrapper can be in, from the binary's point
/// of view. Surfaced by `aida dev status` so an upgrade that outran the
/// installed wrapper is visible instead of merely degrading quietly.
// trace:TASK-1171 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WrapperState {
    /// No `aida()` wrapper is sourced in this shell.
    Absent,
    /// A wrapper is sourced, but it predates the dedicated eval channel.
    Stale,
    /// A wrapper is sourced and speaks the current protocol.
    Current,
}

/// Pure classification over the shell's `AIDA_SHELL_WRAPPER` capability marker
/// (`None` when unset) and whether the on-disk helpers file already carries the
/// current protocol. Pure so the reporting is testable without a real shell.
// trace:TASK-1171 | ai:claude
// trace:BUG-2005 | ai:antigravity
pub(crate) fn classify_wrapper(marker: Option<&str>) -> WrapperState {
    match marker {
        None => WrapperState::Absent,
        Some(m)
            if crate::shell_eval::marker_speaks_eval_block(Some(m))
                && crate::shell_eval::marker_speaks_zsh_localopts(Some(m)) =>
        {
            WrapperState::Current
        }
        Some(_) => WrapperState::Stale,
    }
}

/// Does the helpers file installed at `path` already carry the current
/// protocol? `false` for a missing/unreadable file — the caller only uses this
/// to decide whether re-running `--install` would actually change anything.
// trace:TASK-1171 | ai:claude
// trace:BUG-2005 | ai:antigravity
pub(crate) fn installed_helpers_are_current(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path)
        .map(|body| {
            body.contains(crate::shell_eval::EVAL_BLOCK_CAP)
                && body.contains(crate::shell_eval::ZSH_LOCALOPTS_CAP)
                && body.contains("setopt localoptions")
        })
        .unwrap_or(false)
}

/// Shell helpers emitted by `aida dev shell-init`. A single `aida()` wrapper
/// function — pyenv/rbenv style. For most subcommands it just delegates to
/// the binary. For the handful of eval-only subcommands (dev activate, dev
/// deactivate, role enter, role end, role add, worktree enter — those that
/// need to mutate the calling shell, e.g. cd into a new worktree), it wraps
/// them in an eval so they actually take effect in the user's shell instead of
/// getting lost in the subprocess.
///
/// What gets eval'd is the marker-delimited block described in
/// [`crate::shell_eval`] — never bare stdout — so a subcommand that both
/// mutates the shell AND prints prose cannot leak the prose into the eval. The
/// eval additionally fires only on exit 0.
///
/// Use `command aida ...` to bypass the wrapper and invoke the binary
/// directly (e.g., for scripting where you want raw stdout).
// `pub(crate)` so the emitted shell can be driven through a real bash in tests
// (the marker hooks are pure shell — worth exercising, not just eyeballing).
// trace:BUG-780 | ai:claude
// trace:BUG-779 | ai:claude
// trace:TASK-1171 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
pub(crate) const SHELL_HELPERS: &str = r#"# AIDA shell wrapper.
#
# Most `aida` subcommands run as plain commands. The few that need to
# modify the calling shell (set env vars, prepend PATH, change PS1) get
# automatically eval'd so they take effect here, not in the subprocess.
#
# Bypass the wrapper with `command aida ...` if you need raw stdout.

# trace:TASK-667 — signal the wrapper's presence so the binary tailors its
# auto-eval hints. When this is set, the `aida()` function below auto-evals
# the shell-modifying subcommands, so the binary prints the BARE form
# (`aida role enter <role>`); printing `eval "$(...)"` would double-eval and
# lose the effect. The value lists the auto-evaled verb groups for any future
# wrapper-aware decisions.
#
# The trailing `eval-block` capability says this wrapper understands the
# DEDICATED EVAL CHANNEL below: shell code arrives inside a marker-delimited
# block, so ordinary stdout is never an eval candidate. A binary that does not
# see this token keeps emitting the legacy bare payload, so upgrading the binary
# under an older wrapper changes nothing. (trace:TASK-1171)
#
# `init-cd-file` says the `init` arm below reads its `cd` block from a private
# SIDE-CHANNEL FILE (handed to the binary in AIDA_INIT_CD_FILE) rather than by
# capturing stdout. The older `init-cd` token meant "slice the block out of
# captured stdout"; this wrapper deliberately does not advertise it, so a
# binary that knows only that token prints a plain copy-paste `cd` hint here
# instead of markers nobody is reading.
#
# `zsh-localopts` says the wrapper scopes options with `setopt localoptions`
# under zsh rather than bare `local -` (which leaked every parameter/API key).
# (trace:BUG-2005)
export AIDA_SHELL_WRAPPER='role,session,dev,worktree,worktree-exit,worktree-stale,eval-block,init-cd-file,zsh-localopts,deputy'

aida() {
    # trace:BUG-1811 | ai:antigravity
    # Suppress set -x trace for wrapper internals
    # trace:BUG-2000 | ai:claude
    # trace:BUG-1960 | ai:claude
    # zsh has no `local -`: there it is a bare `local`, which prints every
    # shell parameter to stdout on each call. zsh scopes options with
    # `localoptions` instead.
    if [ -n "${ZSH_VERSION:-}" ]; then
        setopt localoptions
    else
        local - 2>/dev/null || true
    fi
    set +x 2>/dev/null
    # Take the first two positional words verbatim — that's enough to
    # disambiguate every eval-required subcommand we have.
    local _aida_cmd="${1:-} ${2:-}"
    case "$_aida_cmd" in
        "dev activate"|"dev deactivate"|"role enter"|"role end"|"role add"|"session start"|"session end"|"worktree enter"|"worktree exit")
            # These subcommands mutate the CALLING shell, so their shell code
            # has to be eval'd here rather than run in the subprocess. Human
            # messages (status, prompts) go to stderr, which passes straight
            # through; stdin still reaches the binary for prompts.
            #
            # DEDICATED CHANNEL (trace:TASK-1171). The binary wraps its shell
            # payload in `#aida:eval:begin` / `#aida:eval:end` markers. We slice
            # that block out and eval ONLY it — anything else on stdout is prose
            # and gets printed. That makes it structurally impossible for a
            # subcommand's human output to be eval'd, which is the class of bug
            # that turned a failed `session end` into three `command not found`
            # lines. Both markers are shell comments, so an older wrapper (or a
            # hand-rolled `eval "$(aida …)"`) that evals the lot is inert.
            #
            # trace:BUG-1806 | ai:codex
            # Failed output is diagnostic data, including any apparent markers.
            # Keep a sentinel through capture to preserve trailing newlines.
            # Old binaries without markers are display-only: never guess that
            # unmarked stdout is shell code. Validate the entire block before
            # eval, requiring exactly one pair of standalone marker lines.
            local _aida_out _aida_rc _aida_pre='' _aida_post='' _aida_eval=''
            local _aida_line _aida_state=0 _aida_valid=1
            local _aida_b='#aida:eval:begin'
            local _aida_e='#aida:eval:end'
            local _aida_nl='
'
            if _aida_out=$(command aida "$@"; _aida_rc=$?; printf '.'; exit "$_aida_rc"); then
                _aida_rc=0
            else
                _aida_rc=$?
            fi
            _aida_out=${_aida_out%.}
            if [ "$_aida_rc" -ne 0 ]; then
                printf '%s' "$_aida_out" >&2
                return "$_aida_rc"
            fi
            while IFS= read -r _aida_line; do
                case "$_aida_line" in
                    "$_aida_b")
                        [ "$_aida_state" -eq 0 ] || _aida_valid=0
                        _aida_state=1 ;;
                    "$_aida_e")
                        [ "$_aida_state" -eq 1 ] || _aida_valid=0
                        _aida_state=2 ;;
                    *)
                        case "$_aida_state" in
                            0) _aida_pre="$_aida_pre$_aida_line$_aida_nl" ;;
                            1) _aida_eval="$_aida_eval$_aida_line$_aida_nl" ;;
                            2) _aida_post="$_aida_post$_aida_line$_aida_nl" ;;
                        esac ;;
                esac
            done <<AIDA_WRAPPER_OUTPUT
${_aida_out%"$_aida_nl"}
AIDA_WRAPPER_OUTPUT
            if [ "$_aida_valid" -eq 1 ] && [ "$_aida_state" -eq 2 ]; then
                printf '%s' "$_aida_pre"
                [ -n "$_aida_eval" ] && eval "$_aida_eval"
                printf '%s' "$_aida_post"
            else
                printf '%s' "$_aida_out"
            fi
            return 0
            ;;
        "deputy "*|"runloop "*)
            # `aida deputy` starts the operator's stand-in, which must run in
            # THIS shell so its jobs inherit this shell's grant. The marker is
            # a per-command prefix, never exported, so a bare-binary run
            # (`command aida deputy`) cannot present it and is refused.
            # trace:STORY-B6B1278890774EF993D2EBC327862470-099 | ai:claude
            AIDA_DEPUTY_VIA_WRAPPER=1 command aida "$@"
            ;;
        "init"|"init "*)
            # STORY-780: `aida init <DIR>` finishes by handing this shell a
            # `cd` into the new project. The block travels on a SIDE CHANNEL,
            # not stdout: we hand the binary a private file in
            # AIDA_INIT_CD_FILE and it writes the same marker-delimited block
            # there. The child's stdout, stderr and stdin stay attached to the
            # terminal, so an interactive init renders human output and shows
            # its prompts live. Capturing stdout here used to make the child
            # see a pipe (auto-selecting the agent format) and buffered every
            # prompt invisibly until exit, so a prompt waiting on stdin looked
            # like a hang.
            #
            # Nothing on stdout is EVER an eval candidate in this arm, and
            # there is no bare-payload fallback: only a file holding exactly
            # one marker pair and nothing else is eval'd. A failing init, an
            # empty file (older binary, in-place init) or a malformed file all
            # leave the shell where it was. The env assignment is a per-command
            # prefix, so it never leaks into this shell.
            local _aida_cd_file='' _aida_rc=0 _aida_eval=''
            local _aida_line _aida_state=0 _aida_valid=1
            local _aida_b='#aida:eval:begin'
            local _aida_e='#aida:eval:end'
            local _aida_nl='
'
            # trace:BUG-1960 | ai:claude
            # An interrupt (Ctrl-C) or TERM while init runs must not strand
            # the private file in TMPDIR, and must still interrupt. The
            # handlers only remove the file and record which signal arrived;
            # they never end the shell themselves. Once the child is done the
            # caller's own INT/TERM traps are back in place and the recorded
            # signal is re-raised at THIS shell process, so the caller's trap
            # (or the default disposition) decides what happens, as if the
            # wrapper were not there. `$$` names the top-level shell even
            # inside a subshell, background job or pipeline, so the re-raise
            # goes through `sh -c`, whose $PPID is this process. The helper
            # then dies of the same signal: bash ignores a SIGINT that arrives
            # while it waits for a foreground child unless that child was
            # also killed by it (the child is presumed to have handled it).
            # zsh: TRAPINT/TRAPTERM live in a helper under localtraps, so
            # zsh restores the caller's traps when the helper returns.
            # bash: traps are global, so save the caller's and restore them.
            # trace:TASK-1343 | ai:claude
            # The handlers are installed BEFORE mktemp creates the file, so
            # there is no window in which an interrupt strands it; a signal
            # that lands during mktemp skips the child, and the re-raise leg
            # below removes whatever file was created. No private file means
            # a plain pass-through: the binary prints the copy-paste `cd` hint.
            local _aida_traps='' _aida_sig=''
            if [ -n "${ZSH_VERSION:-}" ]; then
                _aida_init_zsh() {
                    setopt localoptions localtraps
                    TRAPINT() { rm -f "$_aida_cd_file"; _aida_sig=INT; return 0; }
                    TRAPTERM() { rm -f "$_aida_cd_file"; _aida_sig=TERM; return 0; }
                    _aida_cd_file=$(mktemp -t aida-init-cd.XXXXXX 2>/dev/null) || _aida_cd_file=''
                    [ -z "$_aida_sig" ] || return 130
                    if [ -n "$_aida_cd_file" ]; then
                        AIDA_INIT_CD_FILE="$_aida_cd_file" command aida "$@"
                    else
                        command aida "$@"
                    fi
                }
                _aida_init_zsh "$@"
                _aida_rc=$?
                # trace:TASK-1344 | ai:claude
                # Do not leave the helper defined in the caller's shell.
                unfunction _aida_init_zsh 2>/dev/null
            else
                _aida_traps=$(trap -p INT TERM)
                trap 'rm -f "$_aida_cd_file"; _aida_sig=INT' INT
                trap 'rm -f "$_aida_cd_file"; _aida_sig=TERM' TERM
                _aida_cd_file=$(mktemp -t aida-init-cd.XXXXXX 2>/dev/null) || _aida_cd_file=''
                if [ -n "$_aida_sig" ]; then
                    _aida_rc=130
                elif [ -n "$_aida_cd_file" ]; then
                    AIDA_INIT_CD_FILE="$_aida_cd_file" command aida "$@"
                    _aida_rc=$?
                else
                    command aida "$@"
                    _aida_rc=$?
                fi
                trap - INT TERM
                eval "$_aida_traps"
            fi
            if [ -n "$_aida_sig" ]; then
                rm -f "$_aida_cd_file"
                command sh -c 'kill -s "$1" "$PPID"; kill -s "$1" "$$"' aida "$_aida_sig"
                return "$_aida_rc"
            fi
            if [ -z "$_aida_cd_file" ]; then
                return "$_aida_rc"
            fi
            if [ "$_aida_rc" -ne 0 ] || ! [ -s "$_aida_cd_file" ]; then
                rm -f "$_aida_cd_file"
                return "$_aida_rc"
            fi
            while IFS= read -r _aida_line; do
                case "$_aida_line" in
                    "$_aida_b")
                        [ "$_aida_state" -eq 0 ] || _aida_valid=0
                        _aida_state=1 ;;
                    "$_aida_e")
                        [ "$_aida_state" -eq 1 ] || _aida_valid=0
                        _aida_state=2 ;;
                    *)
                        case "$_aida_state" in
                            1) _aida_eval="$_aida_eval$_aida_line$_aida_nl" ;;
                            *) _aida_valid=0 ;;
                        esac ;;
                esac
            done < "$_aida_cd_file"
            rm -f "$_aida_cd_file"
            if [ "$_aida_valid" -eq 1 ] && [ "$_aida_state" -eq 2 ] && [ -n "$_aida_eval" ]; then
                eval "$_aida_eval"
            fi
            return 0
            ;;
        *)
            command aida "$@"
            ;;
    esac
}

_aida_dev_prompt_marker() {
    [ -n "${PS1+x}" ] || return 0
    [ -n "${AIDA_DEV_ACTIVE+x}" ] || return 0
    [ -n "${AIDA_DEV_PROFILE:-}" ] || return 0

    local _aida_marker
    _aida_marker="$(command aida dev ps1 2>/dev/null || true)"

    while case "$PS1" in *'(aida-'*') '*) true;; *) false;; esac; do
        _aida_old_ps1="$PS1"
        _aida_after="${PS1#*'(aida-'}"
        _aida_tag="${_aida_after%%') '*}"
        PS1="${PS1//'(aida-'$_aida_tag') '/}"
        [ "$PS1" = "$_aida_old_ps1" ] && break
    done
    unset _aida_old_ps1 _aida_after _aida_tag

    export AIDA_DEV_PS1_PREFIX="(aida-${AIDA_DEV_PROFILE}${_aida_marker}) "
    export PS1="$AIDA_DEV_PS1_PREFIX$PS1"
}

# Drop a DANGLING worktree marker. `aida worktree enter` records the session
# lease file backing the `(wt:...)` PS1 segment; once that lease is gone — the
# session was ended from another shell — the marker points at work that no
# longer exists, so clear it (and the session env it carried) instead of
# rendering a live-looking marker forever. Builtin-only: one file test per
# prompt, no subprocess. A shell with no recorded lease file (e.g. an
# epic-scoped worktree, or a marker spliced by an older binary) is left alone.
_aida_wt_prompt_marker() {
    [ -n "${PS1+x}" ] || return 0
    [ -n "${AIDA_WT_LEASE_FILE:-}" ] || return 0
    [ -e "$AIDA_WT_LEASE_FILE" ] && return 0

    while case "$PS1" in *'(wt:'*') '*) true;; *) false;; esac; do
        _aida_old_ps1="$PS1"
        _aida_after="${PS1#*'(wt:'}"
        _aida_tag="${_aida_after%%') '*}"
        PS1="${PS1//'(wt:'$_aida_tag') '/}"
        [ "$PS1" = "$_aida_old_ps1" ] && break
    done
    unset _aida_old_ps1 _aida_after _aida_tag
    unset AIDA_WT_PS1_PREFIX AIDA_WT_LEASE_FILE AIDA_SESSION_ID
    return 0
}

if [ -n "${ZSH_VERSION:-}" ]; then
    if ! command -v add-zsh-hook >/dev/null 2>&1; then
        autoload -Uz add-zsh-hook 2>/dev/null || true
    fi
    if command -v add-zsh-hook >/dev/null 2>&1; then
        add-zsh-hook precmd _aida_dev_prompt_marker 2>/dev/null || true
        add-zsh-hook precmd _aida_wt_prompt_marker 2>/dev/null || true
    else
        case " ${precmd_functions[*]-} " in
            *" _aida_dev_prompt_marker "*) ;;
            *) precmd_functions+=(_aida_dev_prompt_marker) ;;
        esac
        case " ${precmd_functions[*]-} " in
            *" _aida_wt_prompt_marker "*) ;;
            *) precmd_functions+=(_aida_wt_prompt_marker) ;;
        esac
    fi
else
    case ";${PROMPT_COMMAND:-};" in
        *";_aida_dev_prompt_marker;"*) ;;
        *) PROMPT_COMMAND="_aida_dev_prompt_marker${PROMPT_COMMAND:+;$PROMPT_COMMAND}" ;;
    esac
    case ";${PROMPT_COMMAND:-};" in
        *";_aida_wt_prompt_marker;"*) ;;
        *) PROMPT_COMMAND="_aida_wt_prompt_marker${PROMPT_COMMAND:+;$PROMPT_COMMAND}" ;;
    esac
fi
"#;

/// TASK-294: the `aida-worker` autonomous-drain loop, emitted alongside the
/// `aida()` wrapper by `aida dev shell-init`. The function reads directives
/// from `.aida/worker.cmd` (a FIFO — one directive per line) and drives a
/// loop:
///
/// - bare/absent file or a `drain` line → run the queue head through a full
///   `aida queue work --auto-complete` lifecycle.
/// - `drain <args>` → run `aida queue work <args> --auto-complete`; the line
///   is consumed (popped) on success so a user can write an overnight plan
///   as a heredoc.
/// - `pause` → log and sleep 30s; line persists.
/// - `exit` → return 0.
/// - unknown verb → defensively treated as `pause`.
///
/// Each drain is wrapped in `timeout` (knob: `AIDA_WORKER_SPEC_TIMEOUT`,
/// default 1800s) so a hung session can't block the loop. The 2026-05-16
/// watchdog comment explicitly asked for this — it applies even today's
/// interactive Claude, where a walked-away user's Ctrl+D-blocked session
/// would otherwise wedge.
///
/// Empty-queue handling is *separate* from failure handling: the
/// canonical `aida queue work` error message contains the literal substring
/// `nothing to drive` for both an empty queue and an all-in-flight queue.
/// The worker greps for that and sleeps 30s (the queue may fill from another
/// session) — it does *not* auto-pause, which would wedge a productive
/// drain the moment it drained everything.
///
/// MUST call `command aida …` (not bare `aida`) so it bypasses the `aida()`
/// wrapper above and gets raw stdout/exit codes.
// trace:TASK-294 | ai:claude
pub(crate) const WORKER_FUNCTION: &str = r#"
# AIDA autonomous-drain worker (TASK-294).
#
# Loop: read .aida/worker.cmd, act on the head directive, re-read.
#
# Directives (one per line, blank/`#` lines skipped):
#   drain                  pick queue head; run `aida queue work --auto-complete`
#   drain <args>           run `aida queue work <args> --auto-complete`; line is
#                          consumed on success (FIFO)
#   pause                  sleep 30s; line persists (worker stays paused until edited)
#   exit                   return 0
#   <anything else>        defensively treated as `pause`
#
# An overnight plan is just a heredoc:
#   printf 'drain batch:autonomy-modes --zen\ndrain batch:cleanup\nexit\n' \
#       > .aida/worker.cmd
#   aida-worker
#
# Knob: AIDA_WORKER_SPEC_TIMEOUT (default 1800s) — per-spec watchdog.
# Exit 124 from `timeout` → log "TIMED OUT" + auto-pause; other non-zero →
# log "halted" + auto-pause; "nothing to drive" output → sleep 30s only.
aida-worker() {
    local project_root cmd_file head verb rest args raw output rc
    local sleep_short=30
    project_root="$(pwd)"
    while [ ! -d "$project_root/.aida" ] && [ "$project_root" != "/" ]; do
        project_root="$(dirname "$project_root")"
    done
    if [ ! -d "$project_root/.aida" ]; then
        echo "aida-worker: no .aida/ directory found from $(pwd); refusing to run" >&2
        return 1
    fi
    cmd_file="$project_root/.aida/worker.cmd"
    echo "aida-worker: starting; directive file = $cmd_file"
    while true; do
        head=""
        if [ -f "$cmd_file" ]; then
            # Read the first non-blank, non-comment line, normalised by
            # stripping leading/trailing whitespace so an indented directive
            # like `\tdrain batch:x` matches the trimmed form that
            # `parse_directives_from_str` produces and that
            # `_aida_worker_pop_head` compares against. trace:TASK-364 | ai:claude
            head=$(awk 'NF && $1 !~ /^#/ {sub(/^[[:space:]]+/, ""); sub(/[[:space:]]+$/, ""); print; exit}' "$cmd_file" 2>/dev/null || true)
        fi
        if [ -z "$head" ]; then
            verb="drain"
            rest=""
            raw=""
        else
            verb=$(printf '%s\n' "$head" | awk '{print $1}')
            rest=$(printf '%s\n' "$head" | awk '{$1=""; sub(/^ /, ""); print}')
            raw="$head"
        fi
        case "$verb" in
            exit)
                echo "aida-worker: exit directive — stopping (rc=0)"
                return 0
                ;;
            pause)
                echo "aida-worker: pause directive — sleeping ${sleep_short}s (edit $cmd_file to resume)"
                sleep "$sleep_short"
                continue
                ;;
            drain)
                if [ -n "$rest" ]; then
                    echo "aida-worker: drain $rest"
                else
                    echo "aida-worker: drain (head pickup)"
                fi
                # Build argv. Word-splitting `$rest` is the point — directives
                # like `drain batch:x --zen` forward each word as a separate
                # arg to `aida queue work`. Note: NO `command` prefix here —
                # `timeout` invokes its child via execvp(), bypassing shell
                # function lookup entirely, and `command` is a bash builtin
                # that execvp() cannot resolve (it would fail with rc 127).
                #
                # `--kill-after=5s` is defense in depth: if the child ignores
                # the initial SIGTERM, a SIGKILL follows 5s later.
                # (Verified: GNU `timeout` reaches normal forking children
                # and exec-chains via its process-group SIGTERM. A child that
                # `setsid()`s out of the group survives — that is the residual
                # the heartbeat followup addresses.)
                # shellcheck disable=SC2086
                output=$(timeout --kill-after=5s "${AIDA_WORKER_SPEC_TIMEOUT:-1800}" aida queue work $rest --auto-complete 2>&1)
                rc=$?
                printf '%s\n' "$output"
                case "$rc" in
                    0)
                        echo "aida-worker: drain succeeded"
                        # Pop the consumed line on a scoped drain (one
                        # whose directive was a literal line in the file).
                        # A bare/absent-file `drain` has nothing to pop.
                        if [ -n "$raw" ] && [ -f "$cmd_file" ]; then
                            _aida_worker_pop_head "$cmd_file" "$raw"
                        fi
                        ;;
                    124)
                        echo "aida-worker: TIMED OUT after ${AIDA_WORKER_SPEC_TIMEOUT:-1800}s; auto-pausing"
                        printf 'pause\n' > "$cmd_file"
                        ;;
                    *)
                        if printf '%s' "$output" | grep -q 'nothing to drive'; then
                            echo "aida-worker: queue empty — sleeping ${sleep_short}s"
                            sleep "$sleep_short"
                        else
                            echo "aida-worker: halted (exit $rc); auto-pausing"
                            printf 'pause\n' > "$cmd_file"
                        fi
                        ;;
                esac
                ;;
            *)
                echo "aida-worker: unknown directive '$verb' — treating as pause (sleeping ${sleep_short}s)"
                sleep "$sleep_short"
                ;;
        esac
    done
}

# Pop the first non-blank, non-comment line whose text matches $2 from $1.
# Re-reads the file fresh so directives the user *appended* during a multi-
# minute drain survive (overwrites mid-drain are documented as racey).
_aida_worker_pop_head() {
    local file="$1"
    local target="$2"
    local tmp
    tmp=$(mktemp "${file}.XXXXXX") || return 0
    # Trim both sides of `target` and of each candidate line so an indented
    # directive matches its own trimmed form — head extraction also trims,
    # but trimming `target` here keeps the pop defensive against any caller
    # passing a raw line. trace:TASK-364 | ai:claude
    awk -v target="$target" '
        BEGIN {
            sub(/^[[:space:]]+/, "", target)
            sub(/[[:space:]]+$/, "", target)
            popped = 0
        }
        {
            if (!popped) {
                line = $0
                t = line
                sub(/^[[:space:]]+/, "", t)
                sub(/[[:space:]]+$/, "", t)
                if (length(t) == 0 || t ~ /^#/) {
                    print line
                    next
                }
                if (t == target) {
                    popped = 1
                    next
                }
            }
            print
        }
    ' "$file" > "$tmp" 2>/dev/null && mv "$tmp" "$file" || rm -f "$tmp"
}
"#;
