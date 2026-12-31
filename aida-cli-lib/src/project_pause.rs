// trace:STORY-4658 | ai:codex
use anyhow::{ensure, Error, Result};
use serde_json::Value;
use std::path::Path;

#[derive(Debug, PartialEq)]
pub(crate) enum State {
    Running,
    Paused { since: String, by: String },
    Unreadable(String),
}

#[derive(Debug)]
pub(crate) struct ProjectPaused(String, pub(crate) String);

impl std::fmt::Display for ProjectPaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProjectPaused {}

fn display(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or("unknown")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}

pub(crate) fn read(main_root: &Path) -> State {
    let path = main_root.join(".aida/paused.json");
    match load(&path) {
        Ok(state) => state,
        Err(error) => State::Unreadable(format!(
            "because .aida/paused.json cannot be read ({error})"
        )),
    }
}

fn load(path: &Path) -> Result<State> {
    // The shared reader checks the opened handle and bounds even a growing file.
    let body =
        match aida_core::seat_clone_detect::read_regular_file_result_with_limit(path, 64 * 1024) {
            Ok(body) => body,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::Running),
            Err(e) => return Err(e.into()),
        };
    let data: Value = serde_json::from_str(&body)?;
    ensure!(
        data["schema_version"].as_u64() == Some(1),
        "expected schema_version 1"
    );
    match data["paused"].as_bool() {
        Some(false) => Ok(State::Running),
        Some(true) => Ok(State::Paused {
            since: display(&data["since"]),
            by: display(&data["by"]),
        }),
        None => anyhow::bail!("expected a boolean paused field"),
    }
}

pub(crate) fn for_pickup() -> State {
    let Ok(start) = crate::find_project_root() else {
        return State::Running;
    };
    let main = if let Some(clone) = crate::seat_clone::seat_clone_root(&start) {
        // Require the alternates and the host's lease as well as the marker.
        match crate::seat_clone::main_for(&clone) {
            crate::seat_clone::MainFor::Verified(main) => {
                crate::mail_retention::verified_clone_main(&main, &clone)
            }
            _ => None,
        }
    } else {
        crate::seat_clone::host_main_from(&start)
    };
    main.as_deref().map_or(State::Running, read)
}

pub(crate) type Target<'a> = (&'a Path, &'a str, Option<&'a str>, Option<&'a Path>);

impl State {
    pub(crate) fn admit(&self, target: Target<'_>, open: Result<bool, Error>) -> Result<()> {
        self.admit_scope(target, open, aida_core::id_identity::same_id)
    }

    fn admit_scope(
        &self,
        target: Target<'_>,
        open: Result<bool, Error>,
        matches: fn(&str, &str) -> bool,
    ) -> Result<()> {
        let reason = match self {
            Self::Running => return open.map(|_| ()),
            Self::Paused { since, by } => format!("since {since} by {by}"),
            Self::Unreadable(why) => why.clone(),
        };
        // Unlike the work limit, In Progress, --resume and a branch alone do not count.
        let spec = target.1;
        if matches!(open, Ok(true)) || local(target, matches) {
            return open.map(|_| ());
        }
        let mut message = format!(
            "{spec} was not started: this project is paused on this computer {reason}. Work under way goes on. The change keeps its status and its place in the queue. Other computers are not affected."
        );
        if let Err(error) = open {
            let why = format!("{error:#}");
            let fallback = "The forge could not be asked.";
            let reason = if why.contains(['/', '\n', '\r']) {
                fallback
            } else {
                &why
            };
            message.push_str(&format!(" {reason}"));
        }
        Err(ProjectPaused(message, self.detail()).into())
    }

    pub(crate) fn detail(&self) -> String {
        match self {
            Self::Paused { since, by } => format!("since {since}, by {by}"),
            Self::Unreadable(why) => why.clone(),
            Self::Running => "pause ended".into(),
        }
    }

    // trace:STORY-4658 | ai:codex
    pub(crate) fn check_impl(&self, target: Target<'_>) -> Result<()> {
        if *self == State::Running || local(target, str::eq_ignore_ascii_case) {
            return Ok(());
        }
        let changes = crate::forge::forge_for_open_change(target.0).open_changes_for_spec(target.1);
        let open = changes.map(|rows| !rows.is_empty());
        self.admit_scope(target, open, str::eq_ignore_ascii_case)
    }
}

fn local((root, spec, branch, path): Target<'_>, matches: fn(&str, &str) -> bool) -> bool {
    let slug = crate::slugify(spec);
    crate::list_leases(root)
        .iter()
        .any(|l| !l.claim_verb && matches(&l.scope, spec) && l.worktree_path.is_dir())
        || path
            .map(Path::to_owned)
            .or_else(|| crate::session_start::pickup_worktree_path(root, &slug).ok())
            .filter(|p| crate::session_start::registered_worktree(root, p))
            .and_then(|p| crate::current_branch_at(&p))
            .is_some_and(|current| current == branch.unwrap_or(&slug))
}

pub(crate) fn check_start(
    spec: &str,
    role: Option<&str>,
    (branch, path): (Option<&str>, Option<&Path>),
    observed: Option<Result<bool>>,
) -> Result<()> {
    let role = role.unwrap_or_else(|| crate::agent_launch::agent_new_scope_role(spec));
    if !crate::kernel::canonical_role_name(role).eq_ignore_ascii_case("implementer")
        || crate::session_start::parse_review_scope(spec).is_some()
    {
        return Ok(());
    }
    let state = for_pickup();
    if state == State::Running {
        return Ok(());
    }
    let root = crate::find_main_worktree_root()?;
    // trace:STORY-4658 | ai:claude — the start re-enters by the scope as typed.
    let leases = crate::worktree_gc::reenterable_leases(&root);
    if crate::leases::existing_lease_for_scope(&leases, spec).is_some() {
        return Ok(());
    }
    let store = crate::load_store_for_lookup(&crate::find_project_root()?);
    let req = match &store {
        Some(store) => store.get_requirement_unambiguous(spec)?,
        None => None,
    };
    // A scope that names no spec has no change to ask the forge about.
    let Some(req) = req else {
        let typed = (&*root, spec, branch, path);
        return state.admit_scope(typed, Ok(false), str::eq_ignore_ascii_case);
    };
    let id = crate::claim::claim_scope_id(req);
    let target = (&*root, id.as_str(), branch, path);
    if spec != id && local((&*root, spec, branch, path), str::eq_ignore_ascii_case) {
        return Ok(());
    }
    // trace:STORY-4658 | ai:claude — "no" to another text than the ID is no answer.
    let asked = spec.eq_ignore_ascii_case(&id);
    if let Some(open) = observed.filter(|open| asked || !matches!(open, Ok(false))) {
        return state.admit_scope(target, open, str::eq_ignore_ascii_case);
    }
    state.check_impl(target)
}

// trace:STORY-4658 | ai:codex — discovery's best-effort readers discard I/O errors.
pub(crate) fn refused(status: &std::process::ExitStatus, root: &Path, session: &str) -> bool {
    let absent = || -> Result<()> {
        let receipt = crate::orchestrated_lease_receipt_path(root, session);
        ensure!(!receipt.try_exists()?);
        let dir = crate::leases_dir(root);
        if dir.try_exists()? {
            for entry in std::fs::read_dir(dir)? {
                let path = entry?.path();
                if path.to_string_lossy().ends_with(".manifest.toml") {
                    let m = crate::session_manifest::load(&path)?;
                    ensure!(m.claude_session_id.as_deref() != Some(session));
                }
            }
        }
        Ok(())
    };
    status.code() == Some(45) && absent().is_ok()
}
