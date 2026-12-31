// BUG-2212: `agent ls` from a sandboxed shell must not pass off "no visible
// process" as "no agents". trace:BUG-2212 | ai:claude
use super::*;

fn view(liveness: agent_registry::LivenessBasis) -> agent_registry::AgentRegistryView {
    let now = chrono::Utc::now();
    agent_registry::AgentRegistryView {
        id: "claude-4242".to_string(),
        agent_type: "claude".to_string(),
        pid: 4242,
        pid_start: None,
        name: None,
        description: None,
        tty: None,
        terminal: None,
        started_at: now,
        last_active_at: now,
        role: Some("implementer".to_string()),
        seat: None,
        current_spec: None,
        worktree_path: std::path::PathBuf::from("aida-fixture"),
        source: "session-start-hook".to_string(),
        binary_version: None,
        build_sha: None,
        status: agent_registry::AgentStatus::Idle,
        availability: agent_registry::Availability::Available,
        paused_since: None,
        paused_reason: None,
        expected_back: None,
        native_session_id: None,
        ended_at: None,
        resumed_from: None,
        liveness,
        mail_wake: None,
    }
}

const HOST: agent_registry::PidObserver = agent_registry::PidObserver {
    namespace: Some(agent_registry::INITIAL_PID_NAMESPACE),
    isolated: false,
};
const SANDBOX: agent_registry::PidObserver = agent_registry::PidObserver {
    namespace: Some(7),
    isolated: true,
};

#[test]
fn host_listing_has_no_notes() {
    assert!(unobserved_liveness_notes(&[], HOST).is_empty());
    assert!(
        unobserved_liveness_notes(&[view(agent_registry::LivenessBasis::Process)], HOST).is_empty()
    );
}

#[test]
fn empty_sandboxed_listing_says_liveness_is_unobservable() {
    let notes = unobserved_liveness_notes(&[], SANDBOX);
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].contains("cannot observe agent processes"));
    assert!(notes[0].contains("does not mean no agents are running"));
    assert!(notes[1].contains("outside the sandbox"));
}

#[test]
fn heartbeat_rows_are_footnoted_as_heartbeat_based() {
    let rows = [view(agent_registry::LivenessBasis::Heartbeat)];
    let result = agent_list_json(std::path::Path::new(""), &rows, 0, true);
    assert!(result["agents"][0]["live"].is_null());
    assert_eq!(result["complete"], false);
    let notes =
        unobserved_liveness_notes(&[view(agent_registry::LivenessBasis::Heartbeat)], SANDBOX);
    assert!(notes[0].starts_with("* heartbeat-based"), "{notes:?}");
    assert!(notes[0].contains("24h"));
    assert!(notes[1].contains("outside the sandbox"));
}

#[test]
fn notes_never_name_internal_spec_ids() {
    let id = regex::Regex::new(r"\b(BUG|TASK|STORY|FR|SPIKE)-\d+").unwrap();
    for notes in [
        unobserved_liveness_notes(&[], SANDBOX),
        unobserved_liveness_notes(&[view(agent_registry::LivenessBasis::Heartbeat)], HOST),
    ] {
        for note in notes {
            assert!(!id.is_match(&note), "{note}");
        }
    }
}

#[test]
fn agent_list_json_registry_completeness() {
    use agent_registry::{agent_views_for_list, agents_dir, AgentClassifyContext, LivenessBasis};
    let tmp = tempfile::tempdir().unwrap();
    let ctx = AgentClassifyContext::new(chrono::Utc::now(), 30, vec![]);
    let dir = agents_dir(tmp.path());
    let (empty, errors) = agent_views_for_list(tmp.path(), &ctx, false, false);
    assert!(empty.is_empty() && errors > 0);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("broken.toml"), "[").unwrap();
    let mut seat = view(LivenessBasis::Process);
    seat.seat = Some("advisor".into());
    let pid = aida_core::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
    seat.pid = pid.pid;
    seat.pid_start = Some(pid.legacy().start);
    let mut record = toml::to_string(&seat).unwrap();
    record += &format!("pid_namespace = {}\n", pid.pidns_inode);
    std::fs::write(dir.join("good.toml"), record).unwrap();
    let (entries, errors) = agent_views_for_list(tmp.path(), &ctx, false, false);
    let result = agent_list_json(std::path::Path::new(""), &entries, errors, false);
    assert_eq!(result["complete"], false, "corrupt registry entry");
    let row = &result["agents"][0];
    assert_eq!(row.as_object().unwrap().len(), 10);
    assert_eq!(row["id"], seat.id.as_str());
    assert_eq!(row["seat"], "advisor");
    assert_eq!(row["role"], "implementer");
    assert_eq!(row["live"], true);

    std::fs::remove_file(dir.join("broken.toml")).unwrap();
    let listing = |ended| agent_list_inputs(tmp.path(), ended, true, HOST);
    seat.role = None;
    seat.pid = 0;
    for (days, name) in [(0, Some("advisor")), (2, Some("advisor")), (2, None)] {
        seat.seat = name.map(str::to_owned);
        seat.last_active_at = ctx.now - chrono::Duration::days(days);
        let record = toml::to_string(&seat).unwrap() + "pid_namespace = 7\n";
        std::fs::write(dir.join("good.toml"), record).unwrap();
        let (rows, errors, unknown) = listing(false);
        let json = agent_list_json(std::path::Path::new(""), &rows, errors, unknown);
        assert_eq!(json["complete"], name.is_none(), "foreign seat at {days}d");
        assert!(json["agents"][0]["live"].is_null());
    }
    seat.current_spec = Some("fixture".into());
    let registration = dir.join("good.toml");
    std::fs::write(&registration, toml::to_string(&seat).unwrap()).unwrap();
    let lease = crate::leases::lease_path(tmp.path(), "fixture");
    std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
    std::fs::write(&lease, format!("id='fixture'\nscope='fixture'\nslug='fixture'\nowner='test'\nworktree_path=''\nbranch=''\nhostname='local'\nstarted_at='{}'\npid_namespace={}\nclaim_verb=true\ncreator_pid={}\n", seat.started_at.to_rfc3339(), pid.pidns_inode, pid.pid)).unwrap();
    let (rows, _, _) = listing(false);
    assert_eq!(rows.len(), 1, "dead registration was not pruned");
    assert_eq!(rows[0].source, "lease", "live lease hidden");
    assert_eq!(rows[0].status, agent_registry::AgentStatus::Busy);
    assert!(registration.exists());
    std::fs::write(lease, "[").unwrap();
    assert_ne!(listing(false).1, 0, "unparseable lease");
    assert_eq!(listing(true).1, 0);
}

#[test]
fn bug_3014_empty_registry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let parent = root.join(".aida");
    let dir = agent_registry::agents_dir(root);
    let ctx = agent_registry::AgentClassifyContext::new(chrono::Utc::now(), 30, vec![]);
    let listing = || {
        let (rows, errors) = agent_registry::agent_views_for_list(root, &ctx, false, false);
        (
            errors,
            agent_list_json(std::path::Path::new(""), &rows, errors, false),
        )
    };

    std::fs::create_dir(&parent).unwrap();
    let (errors, json) = listing();
    assert_eq!(errors, 0, "missing agents: {json}");
    assert_eq!(json["complete"], true);
    assert_eq!(json["agents"], serde_json::json!([]));
    assert!(!dir.try_exists().unwrap());
    assert!(std::fs::read_dir(&parent).unwrap().next().is_none());

    std::fs::remove_dir(&parent).unwrap();
    assert_eq!(listing().1["complete"], false, "missing .aida");
    std::fs::create_dir(&parent).unwrap();
    std::os::unix::fs::symlink("absent", &dir).unwrap();
    assert_eq!(listing().1["complete"], false, "dangling agents link");
    std::fs::remove_file(&dir).unwrap();
    std::fs::write(&dir, "").unwrap();
    assert_eq!(listing().1["complete"], false, "agents file");
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("broken.toml"), "[").unwrap();
    assert_eq!(listing().1["complete"], false, "invalid row");
}
