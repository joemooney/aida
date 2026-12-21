//! BUG-2914: a person at a plain terminal completes a spec with unchecked
//! criteria by typing its ID; nobody else does. trace:BUG-2914 | ai:claude
use super::*;
use crate::bug_1638_race_seam_tests::{concurrently_edit, on_disk, open_backend};
use crate::bug_1638_race_seam_tests::{project_with, SPEC};
use crate::gate::seat_authority::{test_support::mint_grant_for, TASK_4292_TERMINAL};
use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER};
use crate::requirements_cli::EDIT;

const OPEN: &str = "## Acceptance\n- [ ] Finish\u{1b}[2K\r validation";
const ROUTES: [&str; 3] = ["edit", "done", "legacy"];
type Process = Option<(u32, String, Vec<String>, Option<String>)>;
type Project = (tempfile::TempDir, std::path::PathBuf, AmbientGuard);
thread_local! { static WRITER: std::cell::RefCell<Vec<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(Vec::new()) }; }

fn plain(pid: u32) -> Process {
    let (parent, name) =
        [(0, "init"), (1, "bash"), (3, "aida")][[1, 3, 4].binary_search(&pid).ok()?];
    Some((parent, name.into(), vec![name.into()], None))
}

fn under_agent(pid: u32) -> Process {
    let name = aida_core::vendors::AGY_EXECUTABLE.to_string();
    let agent = (pid == 3).then(|| (1, name.clone(), vec![name], None));
    agent.or_else(|| plain(pid))
}

/// Runs the next queued writer each time the terminal is checked.
fn racing(pid: u32) -> Process {
    let next = (pid == 4).then(|| WRITER.with(|w| w.borrow_mut().pop()));
    next.flatten().into_iter().for_each(|write| write());
    plain(pid)
}

pub(crate) fn person_types(answer: Option<&'static str>) {
    TASK_4292_TERMINAL.set(Some((3, true, plain, answer)));
}

fn project(description: &str) -> Project {
    let (dir, root, store, _) = project_with(RequirementStatus::Done);
    concurrently_edit(&store, |r| r.description = description.into());
    let mut env = AmbientGuard::hermetic(&root, None);
    env.set_terminal(true);
    env.set_key("USER", "person");
    (dir, store, env)
}

fn complete(route: &str, store: &Path) -> Result<()> {
    let backend = open_backend(store);
    if route == "done" {
        return crate::handle_done_command(SPEC, &backend, store);
    }
    let args = (EDIT.command)().get_matches_from(["edit", SPEC, "--status", "completed"]);
    let storage = crate::test_env::home_fixture_storage(store);
    let legacy = crate::cmdkit::StoreCtx::Legacy {
        storage: &storage,
        requirements_path: store,
    };
    let git = crate::cmdkit::StoreCtx::Git {
        store_path: store,
        backend: &backend,
    };
    let store = Some(if route == "legacy" { legacy } else { git });
    let crate::cmdkit::Handler::Store(run) = EDIT.run else {
        unreachable!()
    };
    let globals = None;
    run(&args, &crate::cmdkit::DispatchCtx { globals, store }).map(|_| ())
}

fn refused(route: &str, store: &Path, reason: &str) -> String {
    let before = serde_json::to_value(on_disk(store)).unwrap();
    let error = complete(route, store).unwrap_err().to_string();
    assert!(
        error.contains(&format!("{SPEC} was not completed: ")) && error.contains(reason),
        "{route}: {error}"
    );
    // The cause and the next step come before the terminal reason.
    // trace:TASK-4404 | ai:codex
    let cause = "1 acceptance criterion is unchecked (\"Finish validation\").";
    let next = format!("\"aida criteria {SPEC}\", mark a criterion [x] only with evidence");
    let at = [cause, &next, reason].map(|text| error.find(text).expect(text));
    assert!(at.is_sorted(), "{route}: {error}");
    let after = serde_json::to_value(on_disk(store)).unwrap();
    assert_eq!(after, before, "{route}");
    error
}

#[test]
fn a_person_types_the_spec_id_to_complete() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8(output.stderr).unwrap();
        let count = |text| stderr.matches(text).count();
        assert_eq!(count("\n  - Finish validation\n"), 3, "{stderr:?}");
        assert_eq!(count("1 acceptance criterion is unchecked. Check"), 0);
        return;
    }
    for route in ROUTES {
        let (_dir, store, mut env) = project(OPEN);
        env.set_terminal(false);
        refused(route, &store, "input or error output is not a terminal");
        assert_eq!(crate::events::read_all(store.parent().unwrap()).len(), 1);
        env.set_terminal(true);
        person_types(Some(SPEC));
        complete(route, &store).unwrap();
        let req = on_disk(&store).unwrap();
        assert_eq!(req.status, RequirementStatus::Completed, "{route}");
        let by_person = req.history.iter().filter(|entry| entry.author == "person");
        let mut changes = by_person.flat_map(|entry| &entry.changes);
        let change = changes.find(|c| c.field_name == "completion_override");
        assert!(change.unwrap().new_value.contains("validation"), "{route}");
    }
}

/// An unterminated escape in one criterion must not hide the next one.
// trace:TASK-4404 | ai:codex
#[test]
fn a_refusal_names_every_unchecked_criterion() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let open =
        "## Acceptance\n- [ ] First\u{1b}]0;title\n- [ ] \u{1b}]0;all\n- [ ] \"Run\" `aida list`";
    for route in ROUTES {
        let (_dir, store, mut env) = project(open);
        env.set_terminal(false);
        let error = complete(route, &store).unwrap_err().to_string();
        let cause = r#"3 acceptance criteria are unchecked ("First"; "\u{1b}]0;all"; "\"Run\" 'aida list'")."#;
        let at = [cause, "is not a terminal"].map(|text| error.find(text));
        assert!(at[0].is_some() && at[0] < at[1], "{route}: {error:?}");
        assert!(!error.contains('\u{1b}'), "{route}: {error:?}");
    }
}

#[test]
fn everyone_else_is_refused_with_the_reason() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (_dir, store, mut env) = project(OPEN);
    let mint = |seat| mint_grant_for(store.parent().unwrap(), HERMETIC_TEST_USER, seat, &[]);
    for answer in [Some("yes"), None] {
        person_types(answer);
        ROUTES.map(|route| refused(route, &store, "the spec ID was not typed"));
    }
    TASK_4292_TERMINAL.set(Some((3, true, under_agent, Some(SPEC))));
    ROUTES.map(|route| refused(route, &store, "this is not a plain terminal"));
    person_types(Some(SPEC));
    let grant = "an AIDA grant is set in this shell (AIDA_SESSION_GRANT";
    for (key, value, reason) in [
        ("AIDA_AGENT_NAME", "seated".to_string(), "an agent session"),
        ("AIDA_HEADLESS", "1".into(), "this session is headless"),
        (crate::deputy::JOB_ENV, "job".into(), "a deputy job"),
        (crate::deputy_shell::JOB_ENV, "job".into(), "a deputy job"),
        (GRANT_ENV, mint("advisor"), grant),
        (GRANT_ENV, mint("operator"), grant),
        (GRANT_FILE_ENV, "secret".into(), "(AIDA_SESSION_GRANT_FILE)"),
    ] {
        env.set_key(key, &value);
        ROUTES.map(|route| {
            // The count is no leak of the value "1". trace:TASK-4404 | ai:codex
            let error = refused(route, &store, reason).replace("1 acceptance criterion", "");
            assert!(!error.contains(&value) || value == "job")
        });
        if key.starts_with(GRANT_ENV) {
            env.set_key("AIDA_AGENT_NAME", "seated"); // the grant is named first
            refused("edit", &store, reason);
            env.unset_key("AIDA_AGENT_NAME");
        }
        env.unset_key(key);
    }
}

#[test]
fn criteria_changed_while_answering_are_not_overwritten() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for route in ROUTES {
        let (_dir, store, _env) = project(OPEN);
        let path = store.clone();
        let write = move || concurrently_edit(&path, |r| r.description.push_str("\n- [ ] New"));
        WRITER.set(vec![Box::new(write), Box::new(|| ())]);
        TASK_4292_TERMINAL.set(Some((3, true, racing, Some(SPEC))));
        let error = complete(route, &store).unwrap_err().to_string();
        let expected = format!("{SPEC} was not completed: {CRITERIA_CHANGED}");
        assert_eq!(error, expected, "{route}");
        let req = on_disk(&store).unwrap();
        assert_eq!(req.status, RequirementStatus::Done, "{route}");
        assert!(req.description.ends_with("New"), "{route}");
    }
}

#[test]
fn checked_criteria_need_no_question_and_no_terminal() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for route in ROUTES {
        let (_dir, store, mut env) = project("## Acceptance\n- [x] Finished");
        env.set_terminal(false);
        TASK_4292_TERMINAL.set(Some((3, true, |_| panic!("asked"), None)));
        complete(route, &store).unwrap();
        let req = on_disk(&store).unwrap();
        assert_eq!(req.status, RequirementStatus::Completed);
    }
}
