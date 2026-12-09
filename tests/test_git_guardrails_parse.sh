#!/bin/bash
# Focused JSON parsing coverage for the git-guardrails hook. trace:BUG-1751
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd -P)"
HOOK="$ROOT/aida-core/templates/hooks/aida-git-guardrails.sh"
TMP=$(mktemp -d)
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
# trace:TASK-4341 | ai:codex
fixture= temp_repo=
trap 'rm -rf "$TMP" "${fixture:-}" "${temp_repo:-}"' EXIT
# The folder for the fixtures. The guard must not exempt its real path. trace:TASK-4341 | ai:claude
base=${GUARDRAILS_FIXTURE_ROOT:-$ROOT/.aida} skipped=
mkdir -p -- "$base" 2>/dev/null && base=$(CDPATH= cd -P -- "$base" && pwd) &&
    fixture=$(mktemp -d "$base/.guardrails.XXXXXX" 2>/dev/null) || fixture=
case "$fixture/" in
/) skipped="cannot write to $base" ;;
"$(cd -P /tmp && pwd)"/*|"$(cd -P /var/tmp && pwd)"/*|*/target/*|*/node_modules/*|*/.cargo/*|*/.cache/*|*/_deps/*|*/.terraform/*|*/.build/*|*/venv/*|*/.venv/*)
    skipped="the guard exempts temporary and build folders: $base" ;;
*[[:cntrl:]]*) skipped="the guard does not read paths with control characters" ;;
/*)
    temp_repo=$(mktemp -d /tmp/guardrails.XXXXXX) || exit 1
    main="$fixture/parent/two/repo space"
    linked="$fixture/linked"
    special="$fixture/\$literal*"
    mkdir -p "$fixture"/{target/repo/.git,near/a/b/c,far/a/b/c/d/.git,wide,cleanup/scratch/repo/.git} \
        "$fixture"/{aida-seat-ok/{.aida,.git},aida-seat-no-marker/.git,aida-seat-link/.git} "$special/.git" \
        "$fixture/home space/x/.git" "$TMP/slow" "$temp_repo/destination/x/.git" || exit 1
    touch "$fixture/file" "$fixture/aida-seat-ok/.aida/seat-clone.toml" &&
        ln -s "$fixture/aida-seat-ok/.aida" "$fixture/aida-seat-link/.aida" &&
        ln -s "$main" "$fixture/link" || exit 1
    export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=maintenance.auto GIT_CONFIG_VALUE_0=false
    export GIT_CONFIG_KEY_1=gc.auto GIT_CONFIG_VALUE_1=0
    export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
    unset GIT_CONFIG_PARAMETERS
    git init -q "$temp_repo" && git init -q "$main" && git init -q "$fixture/near/a/b/c" &&
        git -C "$main" -c core.hooksPath=/dev/null -c user.name=Test -c user.email=test@example.invalid \
            -c commit.gpgSign=false commit -q --allow-empty -m fixture &&
        git -C "$main" worktree add -q --detach "$linked" &&
        git -C "$main" worktree add -q --detach "$fixture/other" &&
        mkdir -p "$linked/destination/x/.git" || exit 1
    # Prints the payload. Escapes the fixture path in the command for the quotes around it.
    cat > "$TMP/payload.py" <<'PAYLOAD'
import json, re, sys
cwd, command, path = sys.argv[1:]
escaped = {"'": path.replace("'", "'\\''"), '"': re.sub(r'([\\"$`])', r"\\\1", path),
           "": re.sub(r"([^\w/.-])", r"\\\1", path)}
out, quote, i = "", "", 0
while i < len(command):
    part = command[i]
    if command.startswith(path, i):
        out, i = out + escaped[quote], i + len(path)
        continue
    if part == "\\" and quote != "'":
        part = command[i:i + 2]
    elif part == quote:
        quote = ""
    elif not quote and part in "'\"":
        quote = part
    out, i = out + part, i + len(part)
print(json.dumps(dict(cwd=cwd, tool_input=dict(command=out)), ensure_ascii=False))
PAYLOAD
    check_rm() {
        local payload actual
        payload=$(python3 "$TMP/payload.py" "${4-$linked}" "${3//<newline>/$'\n'}" "$fixture") || exit 1
        output=$(run_stderr "$payload"); actual=$?
        assert_exit "$1" "$2" "$actual"
        if [ "$2" = 2 ]; then
            assert_stderr "$1" 'nothing was deleted' "$output"
            assert_stderr "$1" 'aida worktree dismiss <path>' "$output"
            [[ "$output" == *'rm -'* ]] && { echo "FAIL - refusal suggests a delete command"; fail=1; }
            if [ -n "${BASELINE_HOOK:-}" ]; then
                assert_exit "integration allows $1" 0 "$(HOOK=$BASELINE_HOOK run "$payload")"
            fi
        fi
    }
    while IFS='|' read -r expected label cmd; do HOME="$fixture" check_rm "$label" "$expected" "$cmd"; done <<EOF_TABLE
2|absolute and double quoted|rm -rf "$main"
2|absolute and single quoted|rm -rf '$main'
0|operand ending in parent traversal|rm -rf '$main/.git/..' '$fixture/file'
0|operand ending in a dot|rm -rf '$main/.' '$main/./' '$fixture/file'
2|checkout after an operand that rm skips|rm -rf '$main/.' / '$main'
0|filesystem root beside a file|rm -rf / '$fixture/file'
2|filesystem root without its protection|rm -rf --no-preserve-root /
2|root protection removed after the path|rm -rf / --no-preserve-root
0|root protection removed in another command|rm -rf --no-preserve-root '$fixture/file'; rm -rf / '$fixture/file'
2|parent traversal inside the path|rm -rf '$fixture/parent/../parent/two/../two/${main##*/}'
2|read-write redirection|rm -rf '$main' 3<>/dev/null
2|unquoted and backslash-escaped space|rm -r $fixture/parent/two/repo\ space/
2|split flags|rm -r -f '$main'
2|absolute executable and long option|/bin/rm --recursive '$main'
2|flag after path|/usr/bin/rm '$main' -R
2|bare sudo wrapper|sudo rm -rf '$main'
2|after conditional separator|true && rm -rf '$main'
2|absolute after cd|cd somewhere; rm -rf '$main'
2|parent two levels up|rm -r '$fixture/parent'
2|checkout three levels deep|rm -r '$fixture/near'
2|current linked worktree|rm -r '$linked'
2|literal alongside dynamic operand after --|rm -rf -- "\$X" '$main'
2|seat without marker|rm -rf '$fixture/aida-seat-no-marker'
2|seat marker reached through symlink|rm -rf '$fixture/aida-seat-link'
2|single-quoted dollar and star|rm -rf '$special'
2|symlink with trailing slash|rm -rf '$fixture/link/'
2|assignment, joined command word and redirections|FOO='a b' r'm' 2>&1 -r -- '$main'
2|expandable redirection destination|rm -r '$main' >"\$X"
2|inline brace group|{ rm -r '$main'; }
2|before substitution|rm -rf '$main'; echo \$(echo later)
0|operand immediately before heredoc|rm -rf '$main'<<END<newline>ignored<newline>END
2|before false branch is evaluated|if false; then rm -rf '$main'; fi
0|regular file|rm -rf '$fixture/file'
0|build directory|rm -rf '$fixture/target'
0|temporary checkout|rm -rf '$temp_repo'
0|marked seat|rm -rf '$fixture/aida-seat-ok'
0|other linked worktree|rm -rf '$fixture/other'
0|symlink itself|rm -rf '$fixture/link'
0|nonrecursive|rm -f '$main'
0|missing path|rm -rf '$fixture/missing'
0|checkout beyond depth limit|rm -r '$fixture/far'
0|variable path|rm -rf "\$HOME/${main#"$fixture"/}"
0|home path|rm -rf ~/'${main#"$fixture"/}'
0|working-directory tilde|rm -rf ~+/../parent/two/repo\ space
0|glob|rm -rf '$fixture'/parent/two/repo*
0|braces|rm -rf '$fixture'/parent/two/{repo\ space,missing}
0|command substitution|rm -rf \$(printf '%s' '$main'); rm -rf '$main'
0|relative checkout|rm -rf '../parent/two/repo space'
0|unquoted HOME with space|HOME='$fixture/home space'; rm -rf \$HOME/x
0|array|a=(rm -rf '$main')
0|expanded option before path|mode=--help; rm "\$mode" -rf '$main'
0|expanded option after path|mode=--help; rm -rf '$main' "\$mode"
0|expanded end of options|mode=--; rm "\$mode" -rf '$main'
0|one filesystem option|rm -rf --one-file-system '$main'
0|preserve root option|rm -rf --preserve-root=all '$main'
0|interactive long option|rm -rf --interactive=never '$main'
0|interactive short option|rm -ri '$main'
0|arithmetic before file deletion|rm=8 r=4; (( rm -r / 2 )); rm -rf '$fixture/file'
0|regex parentheses|[[ x =~ (rm -r '$main') ]]
0|function definition|f () {<newline>rm -r '$main'<newline>}
0|other checkout Git directory|rm -rf '$fixture/near/a/b/c/.git'
0|unfinished delete before substitution|rm -rf '$main' \$(echo --help)
0|function keyword definition|function f {<newline>rm -r '$main'<newline>}
0|heredoc body and following command|cat <<'END'<newline>rm -rf '$main'<newline>END<newline>rm -rf '$main'
0|quoted prose|git commit -m "rm -rf '$main'"
0|comment|true # rm -rf '$main'
0|shell payload|bash -c "rm -rf '$main'"
0|wrapper with option|sudo -n rm -rf '$main'
0|brace after wrapper is an argument|env { rm -rf '$main'
0|unknown long option|rm -r --unknown '$main'
0|redirection operand|rm -rf '$fixture/file' >'$main'
0|unclosed quote|rm -rf '$main' "
EOF_TABLE
    check_rm "control character suppresses the check" 0 "rm -rf '$main'; echo "$'\b'
    check_rm "undecoded Unicode escape suppresses the check" 0 "rm -rf '$main'; echo '\u1234'"
    mirror="$fixture/target/mirrors/repo"
    git clone -q --bare "$main" "$mirror" && git -C "$mirror" worktree add -q --detach "$fixture/of-mirror" || exit 1
    check_rm "bare mirror below a build folder" 0 "rm -rf '$mirror'" "$mirror"
    check_rm "build folder around a bare mirror" 0 "rm -rf '$fixture/target'" "$mirror"
    check_rm "current worktree of a bare mirror" 2 "rm -rf '$fixture/of-mirror'" "$fixture/of-mirror"
    # trace:TASK-4341 | ai:claude
    for name in _deps .terraform .build venv .venv; do
        tool="$fixture/tool-$name"
        mkdir -p "$tool/$name/x/lib/.git" && git init -q "$tool/$name/project" || exit 1
        check_rm "clone inside $name" 0 "rm -rf '$tool/$name/x/lib'"
        check_rm "$name with clones" 0 "rm -rf '$tool/$name'"
        check_rm "folder around $name" 0 "rm -rf '$tool'"
        check_rm "current project inside $name" 2 "rm -rf '$tool/$name'" "$tool/$name/project"
        mkdir -p "$tool/app/.git" "$tool/my$name/.git" || exit 1
        check_rm "checkout next to $name" 2 "rm -rf '$tool'"
        check_rm "checkout whose name only ends in $name" 2 "rm -rf '$tool/my$name'"
    done
    for layout in 'dep-prefix/src/dep dep-prefix/src/dep-stamp' 'src/dep src/dep-stamp' 'Source/dep Stamp/dep'; do
        cmake="$fixture/cmake/${layout%%/*}"
        dep="$cmake/${layout% *}" stamp="$cmake/${layout#* }"
        mkdir -p "$stamp" && git clone -q "$main" "$dep" &&
            git -C "$dep" worktree add -q --detach "$cmake-linked" || exit 1
        check_rm "CMake build folder with $layout" 0 "rm -rf '$cmake'"
        check_rm "CMake's clone with $layout" 0 "rm -rf '$dep'"
        check_rm "current project is the clone with $layout" 2 "rm -rf '$cmake'" "$dep"
        check_rm "main checkout of the current worktree with $layout" 2 "rm -rf '$cmake'" "$cmake-linked"
        mkdir -p "${dep%/*}/own/.git" || exit 1
        check_rm "another checkout beside the clone with $layout" 2 "rm -rf '$cmake'"
        rm -r "${dep%/*}/own" && mkdir -p "$cmake/app/.git" || exit 1
        check_rm "checkout in the CMake build folder with $layout" 2 "rm -rf '$cmake'"
        rm -r "$cmake/app" "$stamp" || exit 1
        check_rm "no stamp folder: $layout" 2 "rm -rf '$cmake'"
    done
    cmake="$fixture/cmake/fetch" dep="$fixture/cmake/fetch/third/dep-src"
    build="$cmake/third/dep-build"
    git clone -q "$main" "$dep" && mkdir "$build" || exit 1
    check_rm "own checkout beside its own build folder" 2 "rm -rf '$cmake'"
    for mark in dep-subbuild/CMakeCache.txt dep-build/cmake_install.cmake; do
        mkdir -p "$cmake/third/${mark%/*}" && touch "$cmake/third/$mark" || exit 1
        check_rm "FetchContent's clone with $mark" 0 "rm -rf '$cmake'"
        check_rm "current project is FetchContent's clone with $mark" 2 "rm -rf '$cmake'" "$dep"
        mkdir -p "$cmake/third/own/.git" || exit 1
        check_rm "another checkout beside FetchContent's clone with $mark" 2 "rm -rf '$cmake'"
        rm -r "$cmake/third/own" && rm "$cmake/third/$mark" && rmdir "$cmake/third/${mark%/*}" || exit 1
        check_rm "FetchContent's layout without $mark" 2 "rm -rf '$cmake'"
    done
    mkdir "$build" && touch "$build/cmake_install.cmake" "$build/CMakeCache.txt" || exit 1
    check_rm "own checkout beside a CMake build folder of its own" 2 "rm -rf '$cmake'"
    check_rm "temporary checkout is current project" 0 "rm -rf '$temp_repo'" "$temp_repo"
    TMPDIR="$fixture/parent" check_rm "main checkout inside inherited TMPDIR" 2 "rm -rf '$main'"
    TMPDIR="$fixture/cleanup/scratch" check_rm "temporary checkout under operand" 0 "rm -rf '$fixture/cleanup'"
    cat > "$TMP/slow/find" <<'FIND'
#!/bin/sh
echo $$ > "$FIND_MARKER"
exec sleep 5
FIND
    chmod +x "$TMP/slow/find" || exit 1
    start=$SECONDS
    FIND_MARKER="$TMP/slow.pid" PATH="$TMP/slow:$PATH" check_rm "search deadline allows" 0 "rm -rf '$fixture/wide'"
    if (( SECONDS - start >= 4 )) || [ -n "$output" ] || [ ! -s "$TMP/slow.pid" ] || kill -0 "$(cat "$TMP/slow.pid")" 2>/dev/null; then
        echo "FAIL - search exceeded its deadline, did not start, or left a process"; fail=1
    fi
    FIND_MARKER="$TMP/direct.pid" PATH="$TMP/slow:$PATH" check_rm "all direct targets checked before find" 2 "rm -rf '$fixture/wide' '$main'"
    if [ -e "$TMP/direct.pid" ]; then echo "FAIL - find started before direct refusal"; fail=1; fi
    registered="$fixture/far/a/b/c/d/registered"
    git -C "$main" worktree add -q --detach "$registered" &&
        mv "$registered/.git" "$registered/gitfile" && git init -q "$registered" || exit 1
    check_rm "deep registered checkout with a real Git directory" 2 "rm -rf '$fixture/far'"
    ;;
esac
[ "$fail" -eq 0 ] || exit 1
if [ -n "$skipped" ]; then
    echo "GIT GUARDRAILS PARSE: checkout cases SKIPPED ($skipped); the other checks passed"
    exit 0
fi
# Once more from a folder whose name needs escaping in every kind of quotes.
if [ -z "${GUARDRAILS_NESTED:-}" ]; then
    GUARDRAILS_NESTED=1 GUARDRAILS_FIXTURE_ROOT="$fixture/it's \$HOME \`x\` \"q\"" bash "$0" || exit 1
fi
echo "GIT GUARDRAILS PARSE: all checks passed"
