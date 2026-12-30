// trace:STORY-4658 | ai:codex
use anyhow::{ensure, Result};
use serde_json::Value;
use std::path::Path;

#[derive(Debug, PartialEq)]
pub(crate) enum State {
    Running,
    Paused { since: String, by: String },
    Unreadable(String),
}

#[derive(Debug)]
pub(crate) struct ProjectPaused(String);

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
            "because {} cannot be read ({error})",
            path.display()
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

impl State {
    pub(crate) fn admit(
        &self,
        root: &Path,
        spec: &str,
        open: Result<bool, &anyhow::Error>,
    ) -> Result<()> {
        let reason = match self {
            Self::Running => return Ok(()),
            Self::Paused { since, by } => format!("since {since} by {by}"),
            Self::Unreadable(why) => why.clone(),
        };
        // Unlike the work limit, In Progress, --resume and a branch alone do not count.
        if matches!(open, Ok(true))
            || crate::list_leases(root)
                .iter()
                .any(|l| l.scope == spec && l.worktree_path.is_dir())
            || crate::session_start::pickup_worktree_path(root, &crate::slugify(spec))
                .is_ok_and(|p| p.is_dir())
        {
            return Ok(());
        }
        let mut message = format!(
            "{spec} was not started: this project is paused on this computer {reason}. Work under way goes on. The change keeps its status and its place in the queue. Other computers are not affected."
        );
        if let Err(error) = open {
            message.push_str(&format!(" {error:#}"));
        }
        Err(ProjectPaused(message).into())
    }
}

pub(crate) fn check_start(spec: &str, role: Option<&str>) -> Result<()> {
    let role = role.unwrap_or_else(|| crate::agent_launch::agent_new_scope_role(spec));
    if crate::kernel::canonical_role_name(role) != "implementer"
        || crate::session_start::parse_review_scope(spec).is_some()
    {
        return Ok(());
    }
    let state = for_pickup();
    if state == State::Running {
        return Ok(());
    }
    let root = crate::find_main_worktree_root()?;
    let forge = crate::forge::forge_for_open_change(&root);
    let change = crate::session_start::pickup_pr_branch(&*forge, spec, None);
    state.admit(&root, spec, change.as_ref().map(Option::is_some))?;
    change.map(|_| ())
}
