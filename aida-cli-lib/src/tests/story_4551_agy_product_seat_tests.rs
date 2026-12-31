//! STORY-4551 slice 2: an Antigravity session can hold the product seat, and
//! nothing more. Each launch runs `aida agent new antigravity ...` as parsed
//! from its words, with a made-up `agy` that writes down what it was given.
//! No test imitates a person's terminal: the project's
//! `[agents] contained = false` stands in for the person's choice, as in the
//! BUG-2151 tests.
// trace:STORY-4551 | ai:claude
use super::*;
use crate::gate::seat_authority::{self as authority, test_support, GRANT_ENV};
use std::path::PathBuf;

const OPERATOR: &str = "agy-seat-operator";

struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    project: PathBuf,
    parent: String,
    env: crate::test_env::EnvVarsGuard,
}

/// A project that starts Antigravity without asking, a made-up `agy` on
/// PATH, and a parent grant that delegates `delegable`.
fn fixture(delegable: &[&str], agents_extra: &str) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let project = base.join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(project.join(".aida/config.toml"), "").unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        format!("[agents]\ncontained = false\n{agents_extra}"),
    )
    .unwrap();
    // It writes its environment, then the registry row once the launcher
    // has written it.
    crate::test_exec::write_executable(
        &base.join("agy"),
        &format!(
            r#"#!/bin/sh
case " $* " in *" --probe-seat "*) echo "seat_grant_valid=true expected_seat=true"; exit 0;; esac
case "$1" in --version) echo "1.6.5"; exit 0;; esac
env | sort > '{out}/env.txt'
d="$AIDA_PROJECT_ROOT/.aida/agents"
for i in $(seq 1 50); do ls "$d"/*.toml >/dev/null 2>&1 && break; sleep 0.1; done
cat "$d"/*.toml > '{out}/rows.txt' 2>/dev/null
exit 0
"#,
            out = base.display()
        ),
    );
    let mut env = crate::test_env::EnvVarsGuard::snapshot(&[
        "AIDA_USER",
        "AIDA_HOME",
        "AIDA_CONTAINED",
        "AIDA_AGENT_TYPE",
        "AIDA_SESSION_ROLE",
        "PATH",
        GRANT_ENV,
        crate::agent_rotation::SEAT_ENV,
    ]);
    env.set_key("PATH", format!("{}:/usr/bin:/bin", base.display()));
    env.set_key("AIDA_USER", OPERATOR);
    env.set_key("AIDA_HOME", base.join("home"));
    for key in [
        "AIDA_CONTAINED",
        "AIDA_AGENT_TYPE",
        "AIDA_SESSION_ROLE",
        crate::agent_rotation::SEAT_ENV,
    ] {
        env.unset_key(key);
    }
    let parent = test_support::mint_grant_for(&project, OPERATOR, "advisor", delegable);
    env.set_key(GRANT_ENV, &parent);
    Fixture {
        _tmp: tmp,
        base,
        project,
        parent,
        env,
    }
}

/// `aida agent new antigravity <flags>`, checked and started as the command
/// handler does.
fn launch(fx: &Fixture, flags: &str) -> Result<(), String> {
    let argv = format!(
        "aida agent new antigravity {flags} --no-title --no-context --no-prompt --cwd {}",
        fx.project.display()
    );
    let cli = crate::TEST_CLI
        .try_parse_from(argv.split_whitespace())
        .map_err(|e| e.to_string())?;
    let AgentArgs {
        inner: AgentCommand::New {
            command: Some(command),
            ..
        },
    } = cli.command.registered::<AgentArgs>()
    else {
        panic!("expected agent new");
    };
    crate::vendors::validate_agent_new_options(&command)
        .and_then(|()| dispatch_agent_new(&command, false))
        .map_err(|e| format!("{e:#}"))
}

/// The made-up `agy`'s environment, `KEY=value` lines.
fn child_env(fx: &Fixture) -> String {
    std::fs::read_to_string(fx.base.join("env.txt")).unwrap_or_default()
}

fn child_var(fx: &Fixture, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    child_env(fx)
        .lines()
        .find_map(|line| line.strip_prefix(&prefix).map(str::to_string))
}

fn grant_count() -> usize {
    std::fs::read_dir(authority::grant_dir().unwrap())
        .map(|dir| dir.count())
        .unwrap_or(0)
}

/// Refused, and nothing was started or written: no child, no row, no lease,
/// no grant beyond the parent's.
fn assert_refused_before_anything(fx: &Fixture, flags: &str, reason: &str) {
    let grants = grant_count();
    let error = launch(fx, flags).expect_err(flags);
    assert!(error.contains(reason), "{flags}: {error}");
    assert!(!fx.base.join("env.txt").exists(), "{flags}: a child ran");
    let rows = agent_registry::agents_dir(&fx.project);
    assert!(
        std::fs::read_dir(&rows).map_or(true, |mut d| d.next().is_none()),
        "{flags}: a row was written"
    );
    assert!(list_leases(&fx.project).is_empty(), "{flags}: a lease");
    assert_eq!(grant_count(), grants, "{flags}: a grant was issued");
}

/// (a) The child's environment and its row name the seat; its grant is a
/// child of the parent grant, for the role product.
pub(super) fn seat_reaches_child_row_and_grant() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture(&["product"], "");
    launch(&fx, "--role product --seat product").unwrap();
    assert_eq!(
        child_var(&fx, crate::agent_rotation::SEAT_ENV).as_deref(),
        Some("product"),
        "{}",
        child_env(&fx)
    );
    assert_eq!(
        child_var(&fx, "AIDA_SESSION_ROLE").as_deref(),
        Some("product")
    );
    let rows = std::fs::read_to_string(fx.base.join("rows.txt")).unwrap();
    assert!(rows.contains("seat = \"product\""), "{rows}");
    let id = child_var(&fx, GRANT_ENV).expect("the child has a grant");
    let grant = authority::read_grant(&id).unwrap();
    assert_eq!(grant.seat, "product");
    assert_eq!(grant.parent_grant_id.as_deref(), Some(fx.parent.as_str()));
}

#[cfg(unix)]
#[test]
fn story_4551_seat_reaches_child_row_and_grant() {
    seat_reaches_child_row_and_grant();
}

/// (b) A parent grant that does not delegate product: the refusal the other
/// vendors get.
#[cfg(unix)]
#[test]
fn story_4551_undelegated_product_is_refused_as_for_the_others() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture(&["implementer"], "");
    let others = preflight_agent_new_delegation(&fx.project, Some("product"))
        .expect_err("not delegated")
        .to_string();
    assert!(others.contains("product"), "{others}");
    assert_refused_before_anything(&fx, "--role product --seat product", &others);
}

/// (c) The child, with a row and an environment that name another vendor,
/// may neither approve nor act under a mandate: its grant's role refuses.
#[cfg(unix)]
#[test]
fn story_4551_role_not_vendor_refuses_approval_and_mandate() {
    use crate::gate::mandate::{self, MandateRefusal, MandateState, ShipCheck};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let mut fx = fixture(&["product"], "");
    launch(&fx, "--role product --seat product").unwrap();
    let id = child_var(&fx, GRANT_ENV).unwrap();
    let name = child_var(&fx, "AIDA_USER").unwrap();
    fx.env.set_key(GRANT_ENV, &id);
    fx.env.set_key("AIDA_USER", &name);
    fx.env.set_key("AIDA_AGENT_TYPE", "claude");
    fx.env.set_key("AIDA_SESSION_ROLE", "advisor");
    agent_registry::register_spawned_agent_with_row(
        &fx.project,
        "claude",
        std::process::id(),
        agent_registry::SpawnedRow {
            role: Some("advisor".into()),
            current_spec: None,
            worktree_path: fx.project.clone(),
            binary: None,
            name: Some(name),
            native_session_id: None,
            resumed_from: None,
            description: None,
            delegate_seats: Vec::new(),
            seat: Some("advisor".into()),
        },
    )
    .unwrap();
    let grant = authority::current_grant(&fx.project).expect("the child's grant");
    assert_eq!(grant.seat, "product");

    // The approval list of BUG-3123.
    use crate::gate::review_verdict::{approval_seat_refusal, VerdictKind};
    assert!(!crate::gate::rework_hold_release::record_kind_allowed(
        Some(&grant.seat),
        VerdictKind::Approved
    ));
    assert!(approval_seat_refusal(Some(&grant.seat)).contains("a `product` seat"));

    // The mandate: `NotAdvisor` for the grant's seat, not for the vendor.
    let now = chrono::Utc::now();
    let state = MandateState::Active(mandate::Mandate {
        id: "6f1c1d6e-0000-4000-8000-000000004551".into(),
        principal: grant.principal.clone(),
        seat: mandate::MANDATE_SEAT.into(),
        scope: mandate::SCOPE_SHIP_HELD.into(),
        include_supervised: false,
        include_gate_paths: false,
        reason: None,
        issued_at: now - chrono::Duration::hours(1),
        expires_at: now + chrono::Duration::hours(1),
        revoked_at: None,
        revoked_by: None,
        scopes: Default::default(),
        kind: None,
        renewals: Vec::new(),
        relay_parent: None,
        revived: None,
    });
    let (policy, ledger, paths) = (
        Default::default(),
        Ok(Default::default()),
        ["README.md".into()],
    );
    let hold = mandate::HoldFacts::ClearedByHuman;
    let decide = |seat: &str| {
        mandate::ship_decision(&ShipCheck {
            state: &state,
            now,
            grant: Some((seat, grant.principal.as_str())),
            specs: &[],
            specs_resolved: true,
            candidates: &[],
            policy: &policy,
            head: None,
            override_stale_approval: false,
            ledger: &ledger,
            hold: &hold,
            changed_paths: Some(&paths),
            protected: crate::gate::mandate_gates::ProtectedPaths::floor_ref(),
            ship_gate: None,
            hold_clear_gate: None,
            carry_over: None,
            rework_verdicts: &[],
        })
    };
    assert_eq!(
        decide(&grant.seat),
        Err(MandateRefusal::NotAdvisor {
            seat: Some("product".into())
        })
    );
    assert!(!matches!(
        decide("advisor"),
        Err(MandateRefusal::NotAdvisor { .. })
    ));
}

/// (d) Never the advisor: by name, with a seat, and by the role's alias.
pub(super) fn advisor_is_refused_before_anything() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture(&["advisor", "product"], "");
    for role in ["advisor", "Advisor", "dialog"] {
        for seat in ["", " --seat advisor", " --seat product"] {
            assert_refused_before_anything(
                &fx,
                &format!("--role {role}{seat}"),
                "an Antigravity session can not be the advisor: it runs without AIDA's \
                 containment, and the advisor approves landings.",
            );
        }
    }
    assert!(crate::vendors::picker_hides_role("antigravity", "dialog"));
    assert!(!crate::vendors::picker_hides_role("antigravity", "product"));
    assert!(!crate::vendors::picker_hides_role("claude", "advisor"));
    assert!(!crate::vendors::picker_hides_role("codex", "advisor"));
}

#[cfg(unix)]
#[test]
fn story_4551_advisor_is_refused_before_anything() {
    advisor_is_refused_before_anything();
}

/// (e) Any other seat, any other role with a seat, a seat without a role.
#[cfg(unix)]
#[test]
fn story_4551_only_the_product_seat_with_the_product_role() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture(&["product", "implementer", "integrator"], "");
    for flags in [
        "--seat integration --role product",
        "--seat product --role implementer",
        "--seat product",
    ] {
        assert_refused_before_anything(
            &fx,
            flags,
            "an Antigravity session can hold the product seat only",
        );
    }
    assert_refused_before_anything(&fx, "--role product --seat ../x", "invalid seat name");
}

/// (f) `--rotate` is refused with what is missing; a configured
/// `rotate = true` starts and says once that it has no effect.
#[cfg(unix)]
#[test]
fn story_4551_rotate_is_refused_and_the_setting_says_so() {
    const LINE: &str = "  rotation: off; `rotate = true` in [agents.antigravity] has no effect, \
                        this session can not be supervised across rotations yet";
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.lines().filter(|l| *l == LINE).count(), 1, "{stderr}");
        return;
    }
    let fx = fixture(&["product"], "\n[agents.antigravity]\nrotate = true\n");
    let error = launch(&fx, "--role product --seat product --rotate").unwrap_err();
    assert!(
        error.contains(
            "antigravity does not support --rotate (its context limit can not be read yet, \
             and a later session would need a person's consent to start without containment)"
        ),
        "{error}"
    );
    assert!(!fx.base.join("env.txt").exists());
    launch(&fx, "--role product --seat product").unwrap();
    assert_eq!(
        child_var(&fx, crate::agent_rotation::SEAT_ENV).as_deref(),
        Some("product")
    );
}

/// (g) The opening text of an agy seat has the wait in three sentences;
/// Claude's and Codex's are unchanged.
#[test]
fn story_4551_opening_text_names_the_wait() {
    const OTHERS: &str = "Other agents send you mail here. Only Claude Code auto-surfaces new \
mail; every other vendor must use a shell/event-driven wait. Check your inbox with `aida mailbox \
inbox` (reads + acks) or `aida mailbox notice` (ambient, non-marking peek). For unattended \
waiting, keep the model asleep behind a `Monitor` over `aida watch --emit-wakes` or a background \
shell wait around `aida awaiting --notice`; never create model-side CronCreate, /loop, or \
ScheduleWakeup mailbox polls.\n";
    const AGY: &str = "Start `aida watch --until-wake --seat product` as a background command \
and end your turn. When it ends, read what it printed, act on it, and start it again with the \
command in its last line. Never ask for mail in a loop.\n";
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(project.join(".aida/config.toml"), "").unwrap();
    for (agent_type, binary) in [
        ("claude", "claude"),
        ("codex", "codex"),
        ("antigravity", "agy"),
    ] {
        let config = AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type,
            binary,
            default_args: Vec::new(),
            prompt_style: AgentPromptStyle::Positional,
            contained: false,
        };
        let plan = AgentLaunchPlan {
            project_root: project.clone(),
            launch_cwd: project.clone(),
            role: Some("product".into()),
            role_instance: RoleInstanceKind::Driver,
            seat: Some("product".into()),
            current_spec: None,
            name: format!("{agent_type}-product"),
            lease_id: None,
            native_session_id: None,
            resumed_from: None,
        };
        let text = render_agent_launch_context(&config, &plan, "token-4551").unwrap();
        let agy = agent_type == "antigravity";
        assert_eq!(text.contains(AGY), agy, "{agent_type}: {text}");
        assert_eq!(text.contains(OTHERS), !agy, "{agent_type}: {text}");
    }
    let section = render_launch_mailbox_section(&project, "codex-product");
    assert!(section.ends_with(OTHERS), "{section}");
}

/// (i) Without `--seat`, an implementer starts as before.
#[cfg(unix)]
#[test]
fn story_4551_implementer_without_a_seat_starts_as_before() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let fx = fixture(&["implementer"], "");
    launch(&fx, "--role implementer").unwrap();
    assert_eq!(
        child_var(&fx, "AIDA_SESSION_ROLE").as_deref(),
        Some("implementer")
    );
    assert_eq!(child_var(&fx, crate::agent_rotation::SEAT_ENV), None);
    let grant = authority::read_grant(&child_var(&fx, GRANT_ENV).unwrap()).unwrap();
    assert_eq!(grant.seat, "implementer");
}
