#!/bin/bash
# Focused JSON parsing coverage for the git-guardrails hook. trace:BUG-1751
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=maintenance.auto GIT_CONFIG_VALUE_0=false GIT_CONFIG_KEY_1=gc.auto GIT_CONFIG_VALUE_1=0
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
HOOK="${HOOK_OVERRIDE:-$ROOT/aida-core/templates/hooks/aida-git-guardrails.sh}"
TMP=$(mktemp -d)
trap 'rm -rf -- "$TMP" "${fixture:-}" "${temp_repo:-}"' EXIT
fail=0
REAL_GREP=$(command -v grep)
mkdir -p "$TMP/no-pcre"
cat >"$TMP/no-pcre/grep" <<EOF
#!/bin/sh
for arg do case "\$arg" in --perl-regexp|-*P*) echo 'PCRE unavailable' >&2; exit 2;; esac; done
exec "$REAL_GREP" "\$@"
EOF
chmod +x "$TMP/no-pcre/grep"
run() { printf '%s' "$1" | PATH="$TMP/no-pcre:$PATH" "$HOOK" >/dev/null 2>&1; echo $?; }
assert_exit() {
    local desc="$1" expected="$2" actual="$3"
    if [ "$actual" -eq "$expected" ]; then echo "ok   - $desc (exit $actual)"
    else echo "FAIL - $desc (expected $expected, got $actual)"; fail=1; fi
}
assert_exit "PCRE unavailable: destructive reset is blocked" 2 "$(run '{"tool_name":"Bash","tool_input":{"command":"git reset --hard"}}')"
assert_exit "PCRE unavailable: harmless status is allowed" 0 "$(run '{"tool_name":"Bash","tool_input":{"command":"git status --short"}}')"
assert_exit "escaped quote does not truncate destructive command" 2 "$(run '{"tool_name":"Bash","tool_input":{"command":"echo \\\"quoted\\\"; git reset --hard"}}')"
assert_exit "non-Bash payload without command is allowed" 0 "$(run '{"tool_name":"Write","tool_input":{"file_path":"x.rs"}}')"

# Prose that merely MENTIONS a destructive git operation — in a heredoc body, a
# quoted argument spanning lines, or a comment — is not a git invocation and
# must be allowed; real invocations still block, with the reason on STDERR.
# trace:BUG-1936 | ai:claude
run_stderr() { printf '%s' "$1" | PATH="$TMP/no-pcre:$PATH" "$HOOK" 2>&1 >/dev/null; }
assert_stderr() {
    local desc="$1" needle="$2" stderr="$3"
    if [ -n "$stderr" ] && printf '%s' "$stderr" | grep -qF -- "$needle"; then echo "ok   - $desc (stderr has '$needle')"
    else echo "FAIL - $desc (stderr missing '$needle'; got: ${stderr:-<empty>})"; fail=1; fi
}
assert_exit "heredoc body mentioning a force-push to main is allowed" 0 "$(run '{"tool_input":{"command":"cat > /tmp/x.md <<EOF\nnever git push --force origin main\nEOF"}}')"
assert_exit "quoted <<-'EOF' heredoc body with reset --hard is allowed" 0 "$(run '{"tool_input":{"command":"cat > /tmp/x.md <<-'"'"'EOF'"'"'\n\tdo not git reset --hard\n\tEOF\necho done"}}')"
assert_exit "double-quoted arg spanning lines mentioning a force-push is allowed" 0 "$(run '{"tool_input":{"command":"aida add --description \"line1\ngit push --force origin main\nline3\""}}')"
assert_exit "single-line quoted description mentioning a force push is allowed" 0 "$(run '{"tool_input":{"command":"aida add --description \"mentions a force push: git push --force origin main\""}}')"
assert_exit "comment mentioning a force-push is allowed" 0 "$(run '{"tool_input":{"command":"ls # don'"'"'t git push --force origin main"}}')"
assert_exit "arithmetic shift is not a heredoc" 0 "$(run '{"tool_input":{"command":"echo $((1<<2))"}}')"
assert_exit "bare force-push to main is blocked" 2 "$(run '{"tool_input":{"command":"git push --force origin main"}}')"
assert_stderr "bare force-push to main states its reason on stderr" "BLOCKED: force-push to a protected branch" "$(run_stderr '{"tool_input":{"command":"git push --force origin main"}}')"
assert_stderr "reset --hard states its reason on stderr" "BLOCKED: 'git reset --hard'" "$(run_stderr '{"tool_input":{"command":"git reset --hard"}}')"

STASH_DROP='{"tool_input":{"command":"git stash drop"}}'
assert_exit "stash drop is blocked" 2 "$(run "$STASH_DROP")"
STASH_DROP_STDERR="$(run_stderr "$STASH_DROP")"
assert_stderr "stash drop explains that confirmation does not unlock it" "User confirmation does not unlock it." "$STASH_DROP_STDERR"
assert_stderr "stash drop asks the agent to explain the impact" "show the user the exact command and what it would delete or overwrite" "$STASH_DROP_STDERR"
assert_stderr "stash drop names the Claude Code prefix" "In Claude Code, type '! ' followed by the command" "$STASH_DROP_STDERR"
assert_stderr "stash drop names the user's terminal" "Otherwise, run it in your own terminal" "$STASH_DROP_STDERR"
if printf '%s' "$STASH_DROP_STDERR" | grep -qF 'To proceed anyway, ask the user to confirm the destructive operation.'; then
    echo "FAIL - stash drop still asks for confirmation"; fail=1
else echo "ok   - stash drop no longer asks for confirmation"; fi

assert_exit "real force-push after a heredoc is still blocked" 2 "$(run '{"tool_input":{"command":"cat > /tmp/x.md <<EOF\nnotes\nEOF\ngit push --force origin main"}}')"
assert_exit "force-push split by a line continuation is blocked" 2 "$(run '{"tool_input":{"command":"git push \\\n  --force origin main"}}')"
assert_exit "unterminated quote fails closed" 2 "$(run '{"tool_input":{"command":"git push origin main \"oops"}}')"
assert_stderr "unterminated quote states its reason on stderr" "BLOCKED: could not parse" "$(run_stderr '{"tool_input":{"command":"git push origin main \"oops"}}')"
assert_exit "unterminated heredoc fails closed" 2 "$(run '{"tool_input":{"command":"cat <<EOF\ngit push --force origin main"}}')"
assert_stderr "unterminated heredoc states its reason on stderr" "BLOCKED: could not parse" "$(run_stderr '{"tool_input":{"command":"cat <<EOF\ngit push --force origin main"}}')"
# Fail-closed applies ONLY to git-bearing commands: an unparseable non-git
# command must never be blocked by the tokenizer. trace:BUG-1936 | ai:claude
assert_exit "unterminated quote in a non-git command is allowed" 0 "$(run '{"tool_input":{"command":"echo \"unterminated"}}')"
assert_exit "unterminated non-git heredoc is allowed" 0 "$(run '{"tool_input":{"command":"cat <<EOF\nhello"}}')"
assert_exit "unterminated quote in python3 -c is allowed" 0 "$(run '{"tool_input":{"command":"python3 -c \"print(1)"}}')"
assert_exit "unterminated quote with rm -rf .git fails closed" 2 "$(run '{"tool_input":{"command":"rm -rf .git \"oops"}}')"

# Agents may not bypass the cargo-slot limiter; mentions and unsets are fine.
# trace:STORY-1853 | ai:claude
assert_exit "AIDA_CARGO_NO_SLOT=1 prefix is blocked" 2 "$(run '{"tool_input":{"command":"AIDA_CARGO_NO_SLOT=1 cargo test --workspace"}}')"
assert_exit "exported AIDA_CARGO_NO_SLOT is blocked" 2 "$(run '{"tool_input":{"command":"export AIDA_CARGO_NO_SLOT=1 && make check"}}')"
assert_exit "env AIDA_CARGO_NO_SLOT=\"1\" is blocked" 2 "$(run '{"tool_input":{"command":"cd x && env AIDA_CARGO_NO_SLOT=\"1\" cargo build"}}')"
assert_stderr "the NO_SLOT block names the limiter" "cargo build-slot limiter" "$(run_stderr '{"tool_input":{"command":"AIDA_CARGO_NO_SLOT=1 cargo test"}}')"
# trace:TASK-2238 | ai:claude — the block names the LIGHT gate, not make test-touched
NO_SLOT_STDERR="$(run_stderr '{"tool_input":{"command":"AIDA_CARGO_NO_SLOT=1 cargo test"}}')"
assert_stderr "the NO_SLOT block names the LIGHT pre-push gate" "one targeted cargo test --profile agent run + make check-ci-fast" "$NO_SLOT_STDERR"
if printf '%s' "$NO_SLOT_STDERR" | grep -qF "make test-touched"; then
    echo "FAIL - the NO_SLOT block still names make test-touched as the pre-push step"; fail=1
else echo "ok   - the NO_SLOT block no longer names make test-touched"; fi
assert_exit "unsetting AIDA_CARGO_NO_SLOT is allowed" 0 "$(run '{"tool_input":{"command":"env -u AIDA_CARGO_NO_SLOT cargo test -p aida-core x; unset AIDA_CARGO_NO_SLOT"}}')"
assert_exit "bash -c wrapping AIDA_CARGO_NO_SLOT=1 is blocked" 2 "$(run '{"tool_input":{"command":"timeout 3000 bash -c \"AIDA_CARGO_NO_SLOT=1 make check\""}}')"
assert_exit "sh -c wrapping AIDA_CARGO_NO_SLOT=1 is blocked" 2 "$(run '{"tool_input":{"command":"sh -c '"'"'AIDA_CARGO_NO_SLOT=1 cargo test'"'"'"}}')"
assert_exit "AIDA_CARGO_NO_SLOT+=1 is blocked" 2 "$(run '{"tool_input":{"command":"AIDA_CARGO_NO_SLOT+=1; export AIDA_CARGO_NO_SLOT; make check"}}')"
assert_exit "a bare export AIDA_CARGO_NO_SLOT=1 is blocked" 2 "$(run '{"tool_input":{"command":"export AIDA_CARGO_NO_SLOT=1"}}')"
assert_exit "env -u AIDA_CARGO_NO_SLOT alone is allowed" 0 "$(run '{"tool_input":{"command":"env -u AIDA_CARGO_NO_SLOT make check-ci-fast"}}')"
# TASK-1643: quoted text nothing executes is prose; a payload a shell runs is not.
# trace:TASK-1952 | trace:TASK-1643 | ai:claude
assert_exit "a mailbox heredoc spelling out AIDA_CARGO_NO_SLOT=1 is allowed" 0 "$(run '{"tool_input":{"command":"aida mailbox send --to advisor --stdin <<EOF\nfix-2725 ran with AIDA_CARGO_NO_SLOT=1\nEOF"}}')"
assert_exit "an rg search for the assignment is allowed" 0 "$(run '{"tool_input":{"command":"rg -n '"'"'AIDA_CARGO_NO_SLOT='"'"' aida-core"}}')"
assert_exit "a commit message quoting it is allowed" 0 "$(run '{"tool_input":{"command":"git commit -m \"docs: never set AIDA_CARGO_NO_SLOT=1\""}}')"
assert_exit "an aida comment quoting it is allowed" 0 "$(run '{"tool_input":{"command":"aida comment add TASK-1 \"ran with AIDA_CARGO_NO_SLOT=1 by mistake\""}}')"
assert_exit "a shell heredoc payload is blocked" 2 "$(run '{"tool_input":{"command":"bash <<EOF\nAIDA_CARGO_NO_SLOT=1 make check\nEOF"}}')"
assert_exit "a payload piped into sh is blocked" 2 "$(run '{"tool_input":{"command":"echo '"'"'AIDA_CARGO_NO_SLOT=1 make check'"'"' | sh"}}')"
assert_exit "an eval payload is blocked" 2 "$(run '{"tool_input":{"command":"eval \"AIDA_CARGO_NO_SLOT=1 make check\""}}')"
assert_exit "a command substitution in a quoted arg is blocked" 2 "$(run '{"tool_input":{"command":"echo \"$(AIDA_CARGO_NO_SLOT=1 make check)\""}}')"
assert_exit "an absolute-path shell payload is blocked" 2 "$(run '{"tool_input":{"command":"/bin/bash -c '"'"'AIDA_CARGO_NO_SLOT=1 cargo test'"'"'"}}')"
assert_exit "an env-prefixed shell payload is blocked" 2 "$(run '{"tool_input":{"command":"/usr/bin/env bash -c \"AIDA_CARGO_NO_SLOT=1 make check\""}}')"
assert_exit "a payload piped into /bin/sh is blocked" 2 "$(run '{"tool_input":{"command":"echo '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' | /bin/sh"}}')"
assert_exit "a shell named in quoted prose is allowed" 0 "$(run '{"tool_input":{"command":"aida comment add TASK-1 \"never run bash -c with AIDA_CARGO_NO_SLOT=1\""}}')"
assert_exit "a heredoc body line ending in a shell name is allowed" 0 "$(run '{"tool_input":{"command":"aida mailbox send --to advisor --stdin <<EOF\nAIDA_CARGO_NO_SLOT=1 was set by a script run with bash\nEOF"}}')"
assert_exit "a -c payload with ; before the assignment is blocked" 2 "$(run '{"tool_input":{"command":"bash -c \"echo; AIDA_CARGO_NO_SLOT=1 make check\""}}')"
assert_exit "a -c payload with && before the assignment is blocked" 2 "$(run '{"tool_input":{"command":"bash -c '"'"'cd x && AIDA_CARGO_NO_SLOT=1 make check'"'"'"}}')"
assert_exit "an eval payload with | before the assignment is blocked" 2 "$(run '{"tool_input":{"command":"eval \"true | AIDA_CARGO_NO_SLOT=1 make check\""}}')"
assert_exit "env with a quoted assignment word is blocked" 2 "$(run '{"tool_input":{"command":"env \"AIDA_CARGO_NO_SLOT=1\" make check"}}')"
assert_exit "export with a quoted assignment word is blocked" 2 "$(run '{"tool_input":{"command":"export '"'"'AIDA_CARGO_NO_SLOT=1'"'"'"}}')"
assert_exit "declare -x with a quoted assignment word is blocked" 2 "$(run '{"tool_input":{"command":"declare -x \"AIDA_CARGO_NO_SLOT=1\"; make check"}}')"
assert_exit "a process substitution is blocked" 2 "$(run '{"tool_input":{"command":"source <(echo \"AIDA_CARGO_NO_SLOT=1\")"}}')"
assert_exit "a quoted export in a commit message is allowed" 0 "$(run '{"tool_input":{"command":"git commit -m \"docs: never export AIDA_CARGO_NO_SLOT=1\""}}')"
assert_exit "a similarly named variable is allowed" 0 "$(run '{"tool_input":{"command":"MY_AIDA_CARGO_NO_SLOT=1 true"}}')"
# TASK-2139: make reads a quoted VAR=1 argument as a variable it exports to
# recipes; fish runs a -c payload; env -S / --split-string runs its string;
# a file written then sourced runs its body.
# trace:TASK-1952 | trace:TASK-2139 | ai:claude
assert_exit "make with a quoted assignment argument is blocked" 2 "$(run '{"tool_input":{"command":"make check '"'"'AIDA_CARGO_NO_SLOT=1'"'"'"}}')"
assert_exit "gmake with a quoted assignment argument is blocked" 2 "$(run '{"tool_input":{"command":"gmake \"AIDA_CARGO_NO_SLOT=1\" check"}}')"
assert_exit "a fish -c payload is blocked" 2 "$(run '{"tool_input":{"command":"fish -c '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"'"}}')"
assert_exit "env --split-string= is blocked" 2 "$(run '{"tool_input":{"command":"env --split-string='"'"'AIDA_CARGO_NO_SLOT=1 make'"'"'"}}')"
assert_exit "env -S is blocked" 2 "$(run '{"tool_input":{"command":"env -S \"AIDA_CARGO_NO_SLOT=1 make check\""}}')"
assert_exit "write then source is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh && source x.sh"}}')"
assert_exit "write then dot-source is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; . ./x.sh"}}')"
assert_exit "a path containing sh- is not a shell" 0 "$(run '{"tool_input":{"command":"ls scripts/sh-helper; rg '"'"'AIDA_CARGO_NO_SLOT=1'"'"'"}}')"
assert_exit "a dot argument is not a dot-source" 0 "$(run '{"tool_input":{"command":"ls . && rg '"'"'AIDA_CARGO_NO_SLOT=1'"'"' ."}}')"
assert_exit "make named in a commit message is allowed" 0 "$(run '{"tool_input":{"command":"git commit -m \"docs: never make check AIDA_CARGO_NO_SLOT=1\""}}')"
# TASK-2140: a quoted name with an unquoted = is still one assignment word
# after quote removal.
# trace:TASK-1952 | trace:TASK-2140 | ai:claude
assert_exit "export with a quoted name is blocked" 2 "$(run '{"tool_input":{"command":"export \"AIDA_CARGO_NO_SLOT\"=1"}}')"
assert_exit "env with a single-quoted name is blocked" 2 "$(run '{"tool_input":{"command":"env '"'"'AIDA_CARGO_NO_SLOT'"'"'=1 make check"}}')"
assert_exit "declare -x with a quoted name is blocked" 2 "$(run '{"tool_input":{"command":"declare -x \"AIDA_CARGO_NO_SLOT\"=1"}}')"
assert_exit "export with an empty quote after the name is blocked" 2 "$(run '{"tool_input":{"command":"export AIDA_CARGO_NO_SLOT\"\"=1"}}')"
assert_exit "make with a quoted name is blocked" 2 "$(run '{"tool_input":{"command":"make \"AIDA_CARGO_NO_SLOT\"=1 check"}}')"
# PR-2837 review: a quote inside the name is joined too (TASK-2140), and a
# sourced or executed file after then/do/else/command/builtin/! (TASK-2139).
# trace:TASK-1952 | trace:TASK-2139 | trace:TASK-2140 | ai:claude
assert_exit "a quoted tail of the name is blocked" 2 "$(run '{"tool_input":{"command":"export AIDA_CARGO_NO_\"SLOT\"=1"}}')"
assert_exit "a quoted head of the name is blocked" 2 "$(run '{"tool_input":{"command":"export \"AIDA_CARGO\"_NO_SLOT=1"}}')"
assert_exit "a single-quoted middle of the name is blocked" 2 "$(run '{"tool_input":{"command":"env AIDA_'"'"'CARGO_NO'"'"'_SLOT=1 make check"}}')"
assert_exit "a dot-source after then is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; if true; then . ./x.sh; fi"}}')"
assert_exit "a source after do is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; for f in x.sh; do source $f; done"}}')"
assert_exit "a dot-source after else is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; if false; then true; else . ./x.sh; fi"}}')"
assert_exit "command dot-source is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; command . ./x.sh"}}')"
assert_exit "builtin source is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; builtin source x.sh"}}')"
assert_exit "a negated source is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; ! source x.sh"}}')"
assert_exit "write then execute is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; ./x.sh"}}')"
assert_exit "a commit message naming source is allowed" 0 "$(run '{"tool_input":{"command":"git commit -m \"docs: never source a file that sets AIDA_CARGO_NO_SLOT=1\""}}')"
assert_exit "a ./script without the variable is allowed" 0 "$(run '{"tool_input":{"command":"chmod +x x.sh; ./x.sh"}}')"
# TASK-2246: a time prefix before the dot-source, env fed through xargs, and
# setters with no `=` (printf -v, read, a bare export).
# trace:TASK-1952 | trace:TASK-2246 | ai:claude
assert_exit "a dot-source after time is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; time . ./x.sh"}}')"
assert_exit "a source after time -p is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; time -p source x.sh"}}')"
assert_exit "env fed through xargs is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; xargs -a x.sh env"}}')"
assert_exit "printf -v of the name is blocked" 2 "$(run '{"tool_input":{"command":"printf -v AIDA_CARGO_NO_SLOT 1; make check"}}')"
assert_exit "read of the name is blocked" 2 "$(run '{"tool_input":{"command":"read AIDA_CARGO_NO_SLOT <<< 1; make check"}}')"
assert_exit "a bare export of the name is blocked" 2 "$(run '{"tool_input":{"command":"export AIDA_CARGO_NO_SLOT"}}')"
assert_exit "export of another name is allowed" 0 "$(run '{"tool_input":{"command":"export FOO; time make check"}}')"
assert_exit "unset of the name is allowed" 0 "$(run '{"tool_input":{"command":"unset AIDA_CARGO_NO_SLOT; make check"}}')"
assert_exit "a search for the name is allowed" 0 "$(run '{"tool_input":{"command":"rg -n AIDA_CARGO_NO_SLOT aida-core; git ls-files | xargs wc -l"}}')"
# PR-2837 review round 4: quoted names after a bare setter, write-then-run
# through exec prefixes, and reads or prose that only name the variable.
# trace:TASK-1952 | trace:TASK-2246 | ai:claude
assert_exit "a bare export of a double-quoted name is blocked" 2 "$(run '{"tool_input":{"command":"export \"AIDA_CARGO_NO_SLOT\""}}')"
assert_exit "a bare export of a single-quoted name is blocked" 2 "$(run '{"tool_input":{"command":"export '"'"'AIDA_CARGO_NO_SLOT'"'"'"}}')"
assert_exit "a bare export of a partly quoted name is blocked" 2 "$(run '{"tool_input":{"command":"export AIDA_CARGO_NO_\"SLOT\""}}')"
assert_exit "printf -v with a quoted name is blocked" 2 "$(run '{"tool_input":{"command":"printf -v \"AIDA_CARGO_NO_SLOT\" 1; make check"}}')"
assert_exit "write then run under nohup is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; nohup ./x.sh"}}')"
assert_exit "write then run under nice -n is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; nice -n 5 ./x.sh"}}')"
assert_exit "write then run under timeout is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; timeout 10 ./x.sh"}}')"
assert_exit "write then run under setsid is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; setsid ./x.sh"}}')"
assert_exit "write then run under stdbuf is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; stdbuf -oL ./x.sh"}}')"
assert_exit "write then run under env -i is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; env -i ./x.sh"}}')"
assert_exit "declare -p of the name is allowed" 0 "$(run '{"tool_input":{"command":"declare -p AIDA_CARGO_NO_SLOT; make check"}}')"
assert_exit "printf of the name is allowed" 0 "$(run '{"tool_input":{"command":"printf '"'"'%s\\n'"'"' AIDA_CARGO_NO_SLOT"}}')"
assert_exit "a commit message naming a bare export is allowed" 0 "$(run '{"tool_input":{"command":"git commit -m \"docs: never export AIDA_CARGO_NO_SLOT; queue for a slot\""}}')"
assert_exit "a commit message naming printf -v is allowed" 0 "$(run '{"tool_input":{"command":"git commit -m \"guard: block printf -v AIDA_CARGO_NO_SLOT\""}}')"
assert_exit "nohup without the variable is allowed" 0 "$(run '{"tool_input":{"command":"nohup make check > log 2>&1"}}')"
# PR-2837 review round 5: every bare-setter form blocked at 893de128 stays
# blocked (export --, declare -x --, export -p NAME, a quoted ; or | in an
# earlier word), setters inside shell/eval payloads, and more exec prefixes.
# trace:TASK-1952 | trace:TASK-2246 | ai:claude
assert_exit "export -- of the name is blocked" 2 "$(run '{"tool_input":{"command":"export -- AIDA_CARGO_NO_SLOT; make check"}}')"
assert_exit "declare -x -- of the name is blocked" 2 "$(run '{"tool_input":{"command":"declare -x -- AIDA_CARGO_NO_SLOT"}}')"
assert_exit "export -p of the name is blocked" 2 "$(run '{"tool_input":{"command":"export -p AIDA_CARGO_NO_SLOT"}}')"
assert_exit "declare -px of the name is blocked" 2 "$(run '{"tool_input":{"command":"declare -px AIDA_CARGO_NO_SLOT"}}')"
assert_exit "declare -g of the name is blocked" 2 "$(run '{"tool_input":{"command":"declare -g AIDA_CARGO_NO_SLOT"}}')"
assert_exit "a quoted ; in an earlier export word is blocked" 2 "$(run '{"tool_input":{"command":"export FOO=\"x;y\" AIDA_CARGO_NO_SLOT; make"}}')"
assert_exit "a quoted | in an earlier export word is blocked" 2 "$(run '{"tool_input":{"command":"export FOO='"'"'a|b'"'"' AIDA_CARGO_NO_SLOT; make"}}')"
assert_exit "readonly of the name is blocked" 2 "$(run '{"tool_input":{"command":"readonly AIDA_CARGO_NO_SLOT"}}')"
assert_exit "local of the name is blocked" 2 "$(run '{"tool_input":{"command":"f() { local AIDA_CARGO_NO_SLOT; }"}}')"
assert_exit "readarray of the name is blocked" 2 "$(run '{"tool_input":{"command":"readarray AIDA_CARGO_NO_SLOT < x"}}')"
assert_exit "mapfile of the name is blocked" 2 "$(run '{"tool_input":{"command":"mapfile -t AIDA_CARGO_NO_SLOT < x"}}')"
assert_exit "read -r of the name is blocked" 2 "$(run '{"tool_input":{"command":"read -r AIDA_CARGO_NO_SLOT < x"}}')"
assert_exit "a bare export inside bash -c is blocked" 2 "$(run '{"tool_input":{"command":"bash -c '"'"'export AIDA_CARGO_NO_SLOT; make'"'"'"}}')"
assert_exit "a bare export inside sh -c is blocked" 2 "$(run '{"tool_input":{"command":"sh -c \"export AIDA_CARGO_NO_SLOT\""}}')"
assert_exit "a bare export inside eval is blocked" 2 "$(run '{"tool_input":{"command":"eval '"'"'export AIDA_CARGO_NO_SLOT'"'"'"}}')"
assert_exit "write then exec is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; exec ./x.sh"}}')"
assert_exit "write then run under env -u is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; env -u FOO ./x.sh"}}')"
assert_exit "write then run under nohup env with an assignment is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; nohup env FOO=1 ./x.sh"}}')"
assert_exit "write then run under timeout -s is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; timeout -s KILL 5 ./x.sh"}}')"
assert_exit "write then run under ionice is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; ionice -c3 ./x.sh"}}')"
assert_exit "write then run under taskset is blocked" 2 "$(run '{"tool_input":{"command":"printf '"'"'AIDA_CARGO_NO_SLOT=1 make'"'"' > x.sh; chmod +x x.sh; taskset -c 0 ./x.sh"}}')"
assert_exit "typeset -p of the name is allowed" 0 "$(run '{"tool_input":{"command":"typeset -p AIDA_CARGO_NO_SLOT"}}')"
assert_exit "export -p alone is allowed" 0 "$(run '{"tool_input":{"command":"export -p | grep CARGO"}}')"
case "$ROOT/" in # trace:TASK-dba5aefa4a8f4b11ae8f4609ac7dd19a-017 | ai:codex
    /tmp/*|/var/tmp/*|/private/tmp/*|/private/var/tmp/*)
    skipped="; checkout deletion cases skipped ($ROOT)" ;;
*)
    fixture=$(mktemp -d "$ROOT/.guardrails.XXXXXX") || exit 1
    checkout="$fixture/parent/two/repo space"
    mkdir -p "$fixture"/{aida-seat-ok/{.aida,.git},aida-seat-fake/.git,target/repo/.git,near/a/b/c/.git,far/a/b/c/d/.git} "$TMP/repo/.git" &&
        touch "$fixture/aida-seat-ok/.aida/seat-clone.toml" "$fixture/file" || exit 1
    git init -q "$checkout" && git -C "$checkout" -c core.hooksPath=/dev/null -c user.name=Test \
        -c user.email=test@example.invalid commit -q --allow-empty -m fixture &&
        git -C "$checkout" worktree add -q --detach "$fixture/linked" &&
        git -C "$checkout" worktree add -q --detach "$fixture/linked-other" &&
        ln -s "$checkout" "$fixture/link" || exit 1
    while IFS='|' read -r expected cmd; do
        payload=$(python3 -c 'import json,sys; print(json.dumps(dict(cwd=sys.argv[1],tool_input=dict(command=sys.argv[2]))))' \
            "$fixture/linked" "${cmd//<newline>/$'\n'}")
        output=$(run_stderr "$payload"); actual=$?
        if [ -n "${BASELINE_HOOK:-}" ] && [ "$expected" = 2 ]; then
            assert_exit "baseline allows $cmd" 0 "$(HOOK=$BASELINE_HOOK run "$payload")"; fi
        assert_exit "$cmd" "$expected" "$actual"
        if [ "$expected" = 2 ]; then
            [[ "$cmd" == */unknown/* ]] || assert_stderr "$cmd" 'aida worktree dismiss' "$output"
            assert_stderr "$cmd" 'nothing was deleted' "$output"
            if [[ "$output" == *'rm -'* || "$output" == *'show the user the exact command'* ]]; then fail=1; fi
        fi
    done <<EOF
2|rm -rf "$checkout"
2|rm -rf '../parent/two/repo space/'
2|rm -rf ..
2|rm -r -f "$checkout"
2|/bin/rm --recursive "$checkout"
2|/usr/bin/rm "$checkout" -R
2|cd ../parent/two && sudo \rm -rf repo\ space
2|rm -r "$fixture/parent"
2|rm -r "$fixture/near"
2|rm -rf "\$PWD"
2|rm -rf /unknown/\$UNKNOWN/path
2|rm -rf "$fixture/aida-seat-fake"
2|command env X=y nohup time rm -rf "$fixture"/parent/two/r?po*
0|rm -rf "$fixture/file" "$fixture/target" "$TMP/repo" "$fixture/aida-seat-ok" "$fixture/link"
0|rm -rf "$fixture/linked-other" "$fixture/far"
0|rm -rf "\$DIR"; pushd ./elsewhere; rm -rf ..
0|git commit -m "rm -rf $fixture/parent"
0|cat <<'END'<newline>rm -rf $fixture/parent<newline>END
0|rm -f "$checkout"
EOF
    check_rm() {
        local payload
        payload=$(python3 -c 'import json,sys; print(json.dumps(dict(cwd=sys.argv[1],tool_input=dict(command=sys.argv[2]))))' "${4:-$fixture/linked}" "$3")
        output=$(HOOK=${ROUND2_BASELINE:-$HOOK} run_stderr "$payload"); assert_exit "$1" "$2" "$?"
    }
    mkdir -p "$fixture/cleanup/scratch/repo/.git" "$fixture/old/output/.git" "$fixture/wide" "$TMP/slow"
    TMPDIR="$fixture/cleanup/scratch" check_rm "temporary checkout below operand" 0 "rm -rf '$fixture/cleanup'"
    mkdir -p "$fixture/cleanup/live/.git"
    TMPDIR="$fixture/cleanup/scratch" check_rm "ordinary checkout beside temporary checkout" 2 "rm -rf '$fixture/cleanup'"
    temp_repo=$(mktemp -d /tmp/guardrails.XXXXXX) && git init -q "$temp_repo" || exit 1
    check_rm "current project in a temporary folder" 0 "rm -rf '$temp_repo'" "$temp_repo"
    TMPDIR="$fixture/parent" check_rm "main checkout inside TMPDIR" 2 "rm -rf '$checkout'"
    check_rm "unknown named home with build directory" 0 'rm -rf ~aida-test-no-such-user/target/cache'
    check_rm "unknown named home with parent traversal" 2 'rm -rf ~aida-test-no-such-user/target/../repo'
    assert_stderr "unresolved named home retains operand" '~aida-test-no-such-user/target/../repo' "$output"
    login=$(id -un)
    passwd_home=$(awk -F: -v "name=$login" '$1 == name { print $6; exit }' /etc/passwd)
    if [[ -n "$passwd_home" && "$fixture" == "${passwd_home%/}/"* ]]; then
        check_rm "known named home finds checkout" 2 "rm -rf ~$login/'${checkout#"${passwd_home%/}/"}'"
        assert_stderr "known named home resolves to checkout" 'contains a Git checkout' "$output"
    else echo "SKIP - fixture outside the login home in /etc/passwd"; fi
    HOME="$fixture/old" check_rm "literal HOME replaces old HOME" 0 "HOME='$fixture'; rm -rf \"\$HOME/output\""
    check_rm "exported literal HOME finds checkout" 2 "export HOME='$fixture/old'; rm -rf \"\$HOME/output\""
    HOME="$fixture/old" check_rm "command prefix uses old HOME" 2 "HOME='$fixture' rm -rf \"\$HOME/output\""
    HOME="$fixture/old" check_rm "computed HOME starts an unresolved path" 0 'HOME=$(mktemp -d); rm -rf "$HOME/output"'
    HOME="$fixture/old" check_rm "subshell HOME does not leak" 2 "(HOME='$fixture'); rm -rf \"\$HOME/output\""
    check_rm "command TMPDIR does not grant a temporary exception" 2 "TMPDIR='$fixture/old'; rm -rf \"\$TMPDIR/output\""
    check_rm "literal PWD resolves independently of cwd" 2 "PWD='$fixture/old'; rm -rf \"\$PWD/output\""
    check_rm "cd with --" 2 "cd -- '$checkout/.git' && rm -rf .."
    check_rm "sudo no-value option" 2 "sudo -n rm -rf '$checkout'"
    check_rm "env no-value option" 2 "env -i rm -rf '$checkout'"
    cat > "$TMP/slow/find" <<EOF
#!/bin/sh
[ -e '$TMP/find.pid' ] && exit 0
echo \$\$ > '$TMP/find.pid'; exec sleep 30
EOF
    chmod +x "$TMP/slow/find" && mkdir "$fixture/wide"/item-{0..249} || exit 1
    start=$SECONDS; PATH="$TMP/slow:$PATH" check_rm "wide search stops within budget and closes its pipe" 0 "rm -rf '$fixture/wide'"
    if (( SECONDS - start >= 10 )) || [ ! -s "$TMP/find.pid" ] ||
        [[ "$(ps -o stat= -p "$(cat "$TMP/find.pid")")" =~ ^[[:space:]]*[^[:space:]Z] ]]; then
        echo "FAIL - search took too long or left its worker alive"; fail=1
    fi
    PATH="$TMP/slow:$PATH" check_rm "main checkout checked before descendant search" 2 "rm -rf '$fixture/wide' '$fixture/parent'"
    check_rm "large absolute glob without checkout" 0 "rm -rf '$fixture/wide'/*"
    git -C "$checkout" worktree move "$fixture/linked-other" "$fixture/far/a/b/c/d/registered" || exit 1
    (cd "$fixture/far/a/b/c/d/registered" && mv .git gitfile && mkdir .git) || exit 1
    PATH="$TMP/slow:$PATH" check_rm "deep registered checkout checked ahead of a slow search" 2 "rm -rf '$fixture/wide' '$fixture/far'"
    mv "$fixture/wide"/item-* "${checkout%/*}/" || exit 1
    check_rm "large absolute glob with main checkout" 2 "rm -rf '${checkout%/*}'/*"
    check_rm "large relative glob with main checkout" 2 'rm -rf ../parent/two/*'
    ;;
esac
[ "$fail" -eq 0 ] || exit 1
echo "GIT GUARDRAILS PARSE: checks passed${skipped:-}"
