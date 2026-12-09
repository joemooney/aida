// trace:TASK-4367 | ai:codex
#[cfg(target_os = "linux")]
use std::{io::Write, process::Command};

#[cfg(target_os = "linux")]
fn fixture(case: &str) {
    let root = tempfile::tempdir().unwrap();
    let mut cmd = Command::new("bash");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("AIDA_BIN", env!("CARGO_BIN_EXE_aida"))
        .current_dir(root.path());
    if case == "wave" {
        use aida_core::{Requirement, RequirementStatus, RequirementType};
        let mut req = Requirement::new("Ready wave member".into(), String::new());
        req.spec_id = Some("TASK-0-1".into());
        req.status = RequirementStatus::Approved;
        req.req_type = RequirementType::Task;
        aida_core::object_store::write_object(&root.path().join("objects"), &req).unwrap();
        cmd.env("TASK_UUID", req.id.to_string());
    }
    let out = cmd.args(["-ec", FIXTURE, "--", case]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    std::io::stderr().write_all(stderr.as_bytes()).unwrap();
}

#[cfg(target_os = "linux")]
const FIXTURE: &str = r#"
set -u
export TEST_ROOT=$PWD HOME=$PWD/home PATH=$PWD/bin:$PATH GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=Fixture GIT_COMMITTER_NAME=Fixture
export GIT_AUTHOR_EMAIL=fixture@example.org GIT_COMMITTER_EMAIL=fixture@example.org
mkdir home bin project other
for repo in . project other; do
    git -C "$repo" init -q -b main
    git -c maintenance.auto=false -c gc.auto=0 -C "$repo" commit -qm initial --allow-empty
done
git -C project worktree add -q --detach linked
export GIT_TRACE=$PWD/trace
foreign=$PWD/other/.git
cd project

refuses() {
    local reason=$1 rc=0
    shift
    "$@" >"$TEST_ROOT/out" 2>&1 || rc=$?
    if [[ $rc != 78 ]] || ! grep -Fq -- "$reason" "$TEST_ROOT/out"; then
        printf 'expected 78 and %s, got %s\n' "$reason" "$rc" >&2
        cat "$TEST_ROOT/out" >&2
        return 1
    fi
}

no_fetch() {
    ! grep -Eq '(^|[[:space:]])fetch([[:space:]]|$)' "$GIT_TRACE"
}

snapshot() (
    cd "$TEST_ROOT"
    for path in project/.aida other/.aida home/.aida casts receipt; do
        if [[ -e $path ]]; then cp -a --parents "$path" "$1"; fi
    done
)

case $1 in
pty)
    if ! command -v script >/dev/null; then
        echo 'skipped: script(1) is required for the PTY presence test' >&2
        exit 0
    fi
    "$AIDA_BIN" away
    printf '%s\n' '#!/bin/sh' '[ "$1" = --version ] || { touch "$6"; exec sh -c "$3"; }' > ../bin/asciinema
    chmod +x ../bin/asciinema
    mkdir ../before ../after
    snapshot before
    export GIT_DIR=$foreign AIDA_TELEMETRY=1 AIDA_ORCHESTRATED_LEASE_RECEIPT=$TEST_ROOT/receipt
    # Exercise the cast wrapper and the already-wrapped PTY path independently.
    for wrapped in 1 ''; do
        unset AIDA_ASCIINEMA_WRAPPED
        if [[ -n $wrapped ]]; then export AIDA_ASCIINEMA_WRAPPED=$wrapped; fi
        refuses GIT_DIR script -qec '"$AIDA_BIN" --asciinema --cast-out "$TEST_ROOT/casts/run.cast" land run --once' /dev/null
        snapshot after
        diff -r ../before ../after >&2
    done
    no_fetch
    ;;
relative)
    cd linked
    GIT_DIR=../project/.git "$AIDA_BIN" land run --once > ../out 2>&1 && exit 1
    grep -Fq 'no valid parent seat grant is active' ../out || { cat ../out >&2; exit 1; }
    ;;
enclosing)
    cd linked
    refuses GIT_DIR env GIT_DIR=../.git "$AIDA_BIN" land run --once
    [[ ! -e ../.aida/admission-owner && ! -e ../.aida/cache/land-run.lock ]]
    ;;
train)
    refuses GIT_DIR env GIT_DIR="$foreign" "$AIDA_BIN" pr train 1
    [[ ! -e .aida/admission-owner && ! -e .aida/train ]]
    no_fetch
    ;;
deadline)
    printf '%s\n' '#!/bin/sh' 'exec sleep 60' > ../bin/git
    chmod +x ../bin/git
    refuses 'Git did not answer within 3 seconds' timeout 5 env GIT_DIR="$foreign" "$AIDA_BIN" pr train --check 1 --timeout 3
    ;;
wave)
    git worktree add -qb aida-store .aida-store
    mkdir -p .aida .aida-store/registry/queues
    printf '[store]\nmode="distributed"\nstore_path=".aida-store"\n' > .aida/config.toml
    mv ../objects .aida-store/
    printf -- '- user_id: test\n  requirement_id: %s\n  position: 0\n  added_by: test\n  added_at: 2026-01-01T00:00:00Z\n' "$TASK_UUID" > .aida-store/registry/queues/test.yaml
    git -C .aida-store add .
    git -c maintenance.auto=false -c gc.auto=0 -C .aida-store commit -qm 'ready wave member'
    "$AIDA_BIN" burndown run --force --dry-run > ../out 2>&1 || :
    grep -Fq '1 blessed spec(s) will drain' ../out || { cat ../out >&2; exit 1; }
    cp -a .aida-store ../before
    refuses GIT_DIR env GIT_DIR="$foreign" "$AIDA_BIN" burndown run --force
    diff -r ../before .aida-store >&2
    ;;
safe)
    printf 'requirements: []\n' > requirements.yaml
    GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*' \
        "$AIDA_BIN" burndown run --force --dry-run > ../out 2>&1
    grep -Fq '0 blessed specs to drain' ../out || { cat ../out >&2; exit 1; }
    ;;
remote)
    refuses remote.origin.url env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=remote.origin.url \
        GIT_CONFIG_VALUE_0=/foreign "$AIDA_BIN" burndown run --force --dry-run
    ;;
esac
"#;

#[cfg(target_os = "linux")]
macro_rules! cases {
    ($($name:ident => $case:literal),+ $(,)?) => {$(
        #[test]
        fn $name() {
            fixture($case);
        }
    )+};
}

#[cfg(target_os = "linux")]
cases! {
    task_4367_land_run_foreign_selector_writes_nothing => "pty",
    task_4367_land_run_main_relative_selector_reaches_admission => "relative",
    task_4367_land_run_linked_relative_enclosing_refused => "enclosing",
    task_4367_pr_train_foreign_selector_refused_before_admission => "train",
    task_4367_pr_train_check_stalled_git_refuses_within_budget => "deadline",
    task_4367_burndown_refusal_parks_nothing => "wave",
    task_4367_seat_config_injection_passes => "safe",
    task_4367_injected_remote_url_refused => "remote",
}
