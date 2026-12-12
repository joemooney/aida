//! `aida ps` over a claim registry with sessions of several hosts.
// trace:TASK-4323 | ai:claude

use super::*;

const LONG: &str = "TASK-b6b1278890774ef993d2ebc327862470-4323";

/// A project root whose store holds the In-Progress TASK-43230.
fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let mut req = aida_core::Requirement::new("held elsewhere".into(), String::new());
    req.spec_id = Some(LONG.into());
    req.agreed_id = Some("TASK-43230".into());
    req.status = aida_core::RequirementStatus::InProgress;
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    let file = aida_core::Storage::new(root.path().join("requirements.yaml"));
    file.save(&store).unwrap();
    root
}

/// Record a claim whose last heartbeat is `age` seconds old.
fn claim(root: &Path, [host, clone, scope, agent]: [&str; 4], age: i64) {
    let path = coordination::claim_path(&root.join(".aida-store"), scope);
    let beat = (Utc::now() - chrono::Duration::seconds(age)).to_rfc3339();
    let record = serde_json::json!({
        "scope": scope, "node_id": "n", "clone_path": clone, "host": host, "pid": 1,
        "agent": agent, "started_at": beat, "heartbeat_at": beat, "ttl_secs": 1800,
    });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, toml::to_string(&record).unwrap()).unwrap();
}

fn view(root: &Path, all: bool) -> (RemoteSessions, bool) {
    let (_, orphans, remote) = gather(root, all, Utc::now());
    (remote, orphans.iter().any(|o| o.spec == "TASK-43230"))
}

#[test]
fn task_4323_lists_other_hosts_only_and_stale_claims_under_all() {
    let (tmp, here) = (project(), coordination::hostname());
    let root = tmp.path();
    let ours = root.canonicalize().unwrap().display().to_string();
    claim(root, ["dell1", "/srv/aida", "TASK-1", "claude"], 60);
    claim(root, ["dell2", "/srv/aida", "TASK-2", "codex"], 4000);
    claim(root, [&here, &ours, "TASK-3", "claude"], 60);
    claim(root, [&here, "/srv/other", "TASK-4", "claude"], 60);
    claim(root, ["", "/srv/aida", "TASK-5", "claude"], 60);
    claim(root, ["dell3", &ours, "TASK-6", "claude"], 60);
    let (remote, _) = view(root, false);
    let scopes: Vec<_> = remote.shown.iter().map(|r| r.scope.as_str()).collect();
    assert_eq!(scopes, ["TASK-1", "TASK-6"]);
    let age = remote.shown[0].age_secs;
    assert!((60..600).contains(&age.unwrap()));
    let want = serde_json::json!({"host": "dell1", "scope": "TASK-1", "agent": "claude",
        "age_secs": age, "live": true, "stale_reason": null});
    assert_eq!(serde_json::json!(remote.shown[0]), want);
    let human = remote.human();
    assert!(human.contains("last store sync") && human.contains("(1 on other hosts without"));
    assert!(!human.contains("/srv") && !human.contains(&ours), "{human}");

    let (remote, _) = view(root, true);
    assert_eq!((remote.shown.len(), remote.hidden), (3, 0));
    assert!(remote.shown[2].scope == "TASK-2" && !remote.shown[2].live);
    let why = remote.shown[2].stale_reason.as_deref().unwrap();
    assert!(why.starts_with("no sign of life for 1h 6m"), "{why}");
    assert!(remote.human().contains(why) && remote.toon().contains(why));
}

/// A claim past its limit holds its spec and is shown without --all; another one
/// is only counted. Rows past the limit come after the live ones, oldest last.
// trace:BUG-2937 | ai:claude
#[test]
fn bug_2937_a_claim_past_its_limit_holds_its_spec_and_is_shown() {
    for scope in ["TASK-43230", &LONG.to_lowercase()] {
        let tmp = project();
        claim(tmp.path(), ["dell1", "/srv", scope, "claude"], 4000);
        claim(tmp.path(), ["dell2", "/srv", "TASK-1", "codex"], 5000);
        claim(tmp.path(), ["dell2", "/srv", "TASK-2", "codex"], 2000);
        claim(tmp.path(), ["dell3", "/srv", "TASK-3", "codex"], 60);
        let (remote, orphaned) = view(tmp.path(), false);
        let rows: Vec<_> = remote
            .shown
            .iter()
            .map(|r| (r.scope.as_str(), r.live))
            .collect();
        assert_eq!(rows, [("TASK-3", true), (scope, false)]);
        assert!(!orphaned && remote.hidden == 2, "{scope}");
        let (remote, orphaned) = view(tmp.path(), true);
        let rows: Vec<_> = remote.shown.iter().map(|r| r.scope.as_str()).collect();
        assert_eq!(rows, ["TASK-3", "TASK-2", scope, "TASK-1"]);
        assert!(!orphaned && remote.hidden == 0, "{scope}");
    }
}

/// Every output names the age; an unreadable one says so; no row says stale.
// trace:BUG-2937 | ai:claude
#[test]
fn bug_2937_rows_past_the_limit_read_no_sign_of_life_with_the_age() {
    let tmp = project();
    claim(tmp.path(), ["dell1", "/srv", "TASK-43230", "claude"], 2830);
    let (mut remote, _) = view(tmp.path(), false);
    let (human, toon) = (remote.human(), remote.toon());
    for out in [&human, &toon] {
        assert!(out.contains("no sign of life for 47m"), "{out}");
    }
    assert!(
        !human.contains("stale") && !human.contains("orphan"),
        "{human}"
    );
    let mut c = coordination::list_claims(&tmp.path().join(".aida-store")).remove(0);
    c.heartbeat_at = "not a time".into();
    remote.shown[0].age_secs = None;
    remote.shown[0].stale_reason = no_sign_of_life(&c, Utc::now());
    assert!(remote
        .human()
        .contains("?          no sign of life, age unknown"));
}

#[test]
fn task_4323_text_from_another_machine_prints_as_one_clean_line() {
    let tmp = project();
    let (scope, agent) = ("a\u{1b}[31mb\nc", "x\u{1b}]0;\r\ny");
    claim(tmp.path(), ["dell1", "/srv", scope, agent], 60);
    let (remote, _) = view(tmp.path(), false);
    let (toon, human) = (remote.toon(), remote.human());
    assert_eq!((toon.lines().count(), human.lines().count()), (2, 3));
    for line in [toon.lines().last().unwrap(), human.lines().last().unwrap()] {
        assert!(line.contains("a [31mb c") && line.contains("x ]0;  y"));
        assert!(!line.contains(char::is_control), "{line:?}");
    }
}

#[test]
fn task_4323_a_missing_registry_is_an_empty_list() {
    let (remote, orphaned) = view(project().path(), true);
    assert!(remote.shown.is_empty() && remote.human().is_empty() && orphaned);
}
