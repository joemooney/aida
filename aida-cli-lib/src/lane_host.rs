//! Host readiness is diagnostic evidence, never vendor admission authority.
// trace:STORY-2642 | ai:codex
use aida_core::exec_context::Environment;
use anyhow::{Context, Result};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, serde::Serialize)]
pub(crate) struct Check {
    id: String,
    pub(crate) pass: bool,
    containment: bool,
    required: bool,
    #[serde(skip)]
    unsupported_headless_vendor: bool,
    detail: String,
    fix: String,
}

pub(crate) fn check(
    id: &str,
    pass: bool,
    containment: bool,
    detail: impl Into<String>,
    fix: &str,
) -> Check {
    Check {
        id: id.into(),
        pass,
        containment,
        required: true,
        unsupported_headless_vendor: false,
        detail: detail.into(),
        fix: fix.into(),
    }
}

fn matching_revision(built: &str, expected: Option<&str>) -> bool {
    !built.is_empty()
        && built != "unknown"
        && expected.is_some_and(|sha| sha == built || sha.starts_with(built))
}

fn matching_store(head: Option<&str>, remote: Option<&str>) -> bool {
    head.is_some_and(|sha| !sha.is_empty()) && head == remote
}

// trace:BUG-3100 | ai:codex
fn git_identity_check(name: Option<&str>, email: Option<&str>) -> Check {
    let mut missing = Vec::new();
    let mut commands = Vec::new();
    if name.is_none_or(|value| value.trim().is_empty()) {
        missing.push("user.name");
        commands.push(r#"git config --local user.name "<name>""#);
    }
    if email.is_none_or(|value| value.trim().is_empty()) {
        missing.push("user.email");
        commands.push(r#"git config --local user.email "<address>""#);
    }
    if missing.is_empty() {
        return check(
            "git-identity",
            true,
            false,
            "user.name and user.email are set",
            "",
        );
    }
    check(
        "git-identity",
        false,
        false,
        format!("missing {}", missing.join(" and ")),
        &format!("run in the main checkout: {}", commands.join(" && ")),
    )
}

fn read_git(mut cmd: Command) -> Option<String> {
    let (status, bytes) = aida_core::transport_policy::bounded(
        {
            cmd.env("GIT_TERMINAL_PROMPT", "0");
            cmd
        },
        &[],
        16384,
        Instant::now() + Duration::from_secs(8),
    )
    .ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&bytes).trim().to_owned())
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let mut config = Command::new("git");
    config
        .current_dir(root)
        .args(["config", "--get", "core.sshCommand"]);
    let env = Environment::capture();
    let ssh = env
        .get("GIT_SSH_COMMAND")
        .map(|s| s.to_string_lossy().into_owned())
        .or_else(|| read_git(config))
        .unwrap_or_else(|| "ssh".into());
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args(args)
        .env("GIT_SSH_COMMAND", batch_ssh(&ssh));
    read_git(cmd)
}

fn batch_ssh(command: &str) -> String {
    // Preserve operator wrappers, identity files and proxy configuration.
    format!("{command} -o BatchMode=yes -o ConnectTimeout=5")
}

// trace:STORY-2642 | ai:codex
fn is_dev_executable(exe: &Path, live_dir: Option<&Path>) -> bool {
    exe.components().any(|part| part.as_os_str() == "target")
        || live_dir.is_some_and(|live| exe == live.join("aida"))
}

fn binary_check(
    dev_build: bool,
    same_project: bool,
    built: &str,
    dirty: bool,
    main: Option<&str>,
) -> Check {
    let dev_project = dev_build && same_project;
    let row = check(
        "binary",
        dev_project && matching_revision(built, main) && !dirty,
        false,
        if dev_project {
            "development binary compared with locally known origin default branch"
        } else {
            "unverified: release freshness or binary source does not identify this project"
        },
        if dev_project {
            "fetch the project default branch, then run `aida dev build` from current clean main"
        } else {
            "check the installed AIDA release with `aida upgrade`"
        },
    );
    if dev_project {
        row
    } else {
        advisory(row)
    }
}

/// Advisory row: how far the live binary is behind origin/main and why the
/// autobuild is skipping. None when it is not behind or that is unknown.
// trace:BUG-2787 | ai:claude
fn autobuild_check(root: &Path, built: &str, now: i64, log: Option<&Path>) -> Option<Check> {
    use crate::binary_freshness::{check as fresh, FreshLimits, Freshness};
    let any = FreshLimits {
        max_behind: u32::MAX,
        max_hours: u32::MAX,
    };
    let (Freshness::Fresh { behind, hours } | Freshness::Stale { behind, hours }) =
        fresh(root, built, now, any)
    else {
        return None;
    };
    if behind == 0 {
        return None;
    }
    let note = crate::binary_freshness::autobuild_note(log, root);
    let detail =
        crate::binary_freshness::behind_line(behind, hours, note.as_ref().map(|n| n.0.as_str()));
    Some(advisory(check(
        "autobuild",
        note.is_none(),
        false,
        detail,
        note.as_ref().map_or("", |n| n.1.as_str()),
    )))
}

fn wrap_check(explicit: Option<bool>) -> Check {
    check(
        "os-wrap",
        explicit != Some(false),
        true,
        if explicit == Some(false) {
            "OS wrapping explicitly disabled"
        } else {
            "OS wrapping enabled or left to the lane default"
        },
        "unset AIDA_OS_WRAP; remove `os_wrap = false` from [contained] to use the lane default",
    )
}

fn bwrap_check(availability: crate::session::BwrapAvailability) -> Check {
    let pass = availability == crate::session::BwrapAvailability::Ok;
    check("bubblewrap", pass, true, format!("{availability:?}"),
        "run `aida doctor --fix-sandbox` for the exact install/sysctl/AppArmor steps; run its sudo commands yourself")
}

// trace:BUG-2972 | ai:codex
fn posture_check(vendor: &str, posture: Result<crate::session::ContainmentPosture>) -> Check {
    use aida_core::vendors::{session_name, SandboxSupport, PROFILES};
    let (pass, detail) = match posture {
        Ok(p) => (
            p != crate::session::ContainmentPosture::None,
            p.label().to_string(),
        ),
        Err(error) => (false, error.to_string().replace(char::is_control, " ")),
    };
    let mut row = check("agent-containment", pass, true, detail,
        "aida doctor --lane-host --fix; configure trusted [contained.vendors] for non-Claude vendors");
    if !pass
        && session_name(vendor).is_ok_and(|name| {
            PROFILES.iter().any(|profile| {
                profile.session_name == name
                    && profile.sandbox == SandboxSupport::OuterOnlyPendingConformance
            })
        })
    {
        row.unsupported_headless_vendor = true;
        row.fix = format!(
            "use --vendor {} for AIDA containment or --vendor {} with a trusted policy, or start an interactive operator session",
            crate::vendors::claude_profile().launch_name,
            crate::vendors::codex_profile().launch_name
        );
    }
    row
}

// Advisory evidence remains explicit in text/JSON without making readiness
// permanently fail for a capability the doctor cannot yet verify.
pub(crate) fn advisory(mut check: Check) -> Check {
    check.required = false;
    check
}

fn cache_check(home: Option<&Path>, env: &Environment) -> Check {
    use std::os::unix::fs::PermissionsExt;
    let wrapper = env
        .get("RUSTC_WRAPPER")
        .map(std::ffi::OsStr::to_os_string)
        .or_else(|| {
            home.and_then(|home| {
                let legacy = home.join("config");
                let path = if legacy.exists() {
                    legacy
                } else {
                    home.join("config.toml")
                };
                let body = std::fs::read_to_string(path).ok()?;
                let doc = body.parse::<toml::Value>().ok()?;
                let wrapper = doc.get("build")?.get("rustc-wrapper")?.as_str()?;
                Some(std::ffi::OsString::from(wrapper))
            })
        });
    let wrapper = wrapper.filter(|w| !w.is_empty()).and_then(|wrapper| {
        let path = Path::new(&wrapper);
        if path.is_absolute() {
            Some(path.to_path_buf())
        } else if path.components().count() == 1 {
            env.get("PATH").and_then(|paths| {
                std::env::split_paths(paths)
                    .map(|dir| dir.join(path))
                    .find(|candidate| {
                        std::fs::metadata(candidate)
                            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    })
            })
        } else {
            None
        }
    });
    let pass = wrapper.is_some_and(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    });
    check("build-cache", pass, false,
        "user Cargo build.rustc-wrapper configuration and executable presence (not lane reachability)",
        "install sccache and configure RUSTC_WRAPPER or [build] rustc-wrapper in CARGO_HOME/config.toml (default ~/.cargo); aida doctor --lane-host --fix configures an installed CARGO_HOME/bin/sccache")
}

// trace:STORY-2642 | ai:codex
fn cache_reachability_check(result: Result<()>) -> Check {
    let (pass, detail) = match result {
        Ok(()) => (
            true,
            "lane-job sandbox reached its private sccache server and writable cache".into(),
        ),
        Err(error) => (false, format!("lane-job cache probe failed: {error:#}")),
    };
    check("lane-cache-reachability", pass, false, detail,
        "configure host Cargo build.rustc-wrapper = 'sccache'; enable bubblewrap and repair ~/.cache/aida/lane-sccache ownership/mode (0700), then retry on the host")
}

// trace:BUG-2519 | ai:codex
fn cache_reuse_check(result: Result<()>) -> Check {
    let (pass, detail) = match result {
        Ok(()) => (
            true,
            "Rust cache reused an identical compilation across working directories".into(),
        ),
        Err(error) => (
            false,
            format!("lane-job cache reuse probe failed: {error:#}"),
        ),
    };
    let mut row = check("lane-cache-reuse", pass, false, detail,
        "inspect sccache working-directory cache keys; a reachable cache does not prove cross-seat Rust reuse");
    // Performance evidence is advisory, never launch admission authority.
    row.required = false;
    row
}

// Release evidence is live and independent of the inspected project's Git refs.
// trace:STORY-2642 | ai:codex
fn latest_release() -> Option<String> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--max-time",
        "8",
        "https://api.github.com/repos/joemooney/aida/releases/latest",
    ]);
    let (status, bytes) = aida_core::transport_policy::bounded(
        cmd,
        &[],
        65536,
        Instant::now() + Duration::from_secs(10),
    )
    .ok()?;
    if !status.success() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value.get("tag_name")?.as_str().map(str::to_owned)
}

fn release_binary_check(installed: &str, latest: Option<&str>, dirty: bool) -> Check {
    // Require a conventional release version; malformed API evidence never passes.
    let version = |s: &str| {
        s.strip_prefix('v')
            .unwrap_or(s)
            .split('.')
            .map(str::parse::<u64>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()
            .filter(|v| v.len() == 3)
    };
    let pass = !dirty
        && version(installed)
            .zip(latest.and_then(version))
            .is_some_and(|(installed, latest)| installed == latest);
    check("binary", pass, false,
        format!("installed release {installed}; latest published release {}", latest.unwrap_or("unverified (release lookup failed)")),
        "run `aida upgrade` to install the latest release; check GitHub connectivity if lookup failed")
}

pub(crate) fn containment_checks(root: &Path, vendor: &str, sandbox: bool) -> Vec<Check> {
    let posture = crate::agent_config::load_agents_contained(root)
        .map_err(|_| {
            anyhow::anyhow!(
                "the containment setting in .aida/agents.toml or .aida/config.toml is unreadable or invalid"
            )
        })
        .and_then(|configured| crate::session::containment_posture_in(root, vendor, sandbox || configured));
    let mut checks = vec![
        posture_check(vendor, posture),
        wrap_check(crate::session::os_wrap_explicit(root)),
        bwrap_check(crate::session::bwrap_availability()),
    ];
    if let Some(check) = crate::vendors::host_diagnostics::workspace_check(vendor) {
        checks.push(check);
    }
    checks
}

pub(crate) fn needs_preflight(
    no_human: bool,
    dry_run: bool,
    no_launch: bool,
    list_sessions: bool,
) -> bool {
    no_human && !dry_run && !no_launch && !list_sessions
}

pub(crate) fn preflight(root: &Path, vendor: &str, sandbox: bool) -> Result<()> {
    preflight_at(root, vendor, sandbox, chrono::Utc::now())
}

// A vendor past its usage limit is refused before any lease.
// trace:STORY-3134 | ai:claude
// trace:STORY-3134 | ai:codex
pub(crate) fn preflight_at(
    root: &Path,
    vendor: &str,
    sandbox: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    hinted(root, vendor, sandbox, now, &|| None)
}

// Only after a failed check, `hint` may replace the host report. trace:TASK-4406 | ai:claude
pub(crate) fn hinted(root: &Path, vendor: &str, sandbox: bool, now: Now, hint: Hint) -> Result<()> {
    crate::vendor_outage::refuse_launch_at(root, vendor, now)?;
    crate::session::aida_contained_env()?;
    let inspect = || containment_checks(root, vendor, sandbox);
    preflight_with(crate::session::process_contained(), inspect, hint)
}
type Now = chrono::DateTime<chrono::Utc>;
pub(crate) type Hint<'a> = &'a dyn Fn() -> Option<anyhow::Error>;
fn preflight_with(contained: bool, inspect: impl FnOnce() -> Vec<Check>, hint: Hint) -> Result<()> {
    // A contained parent has already crossed host admission. Its filesystem
    // view and nested bwrap probe cannot establish host readiness. Ordinary
    // child admission still enforces monotonic containment and vendor policy.
    if contained {
        return Ok(());
    }
    let checks = inspect();
    match checks.iter().any(|c| c.containment && !c.pass) {
        true => hint().map_or_else(|| validate_containment(&checks), Err),
        false => Ok(()),
    }
}

fn validate_containment(checks: &[Check]) -> Result<()> {
    if checks.iter().any(|c| c.containment && !c.pass) {
        render(checks);
        let mut required_failures = checks.iter().filter(|c| c.required && !c.pass);
        if matches!(
            (required_failures.next(), required_failures.next()),
            (Some(c), None) if c.unsupported_headless_vendor
        ) {
            anyhow::bail!("lane host containment checks failed");
        }
        anyhow::bail!("lane host containment checks failed; run `aida doctor --lane-host --fix` on the host before retrying");
    }
    Ok(())
}

fn render(checks: &[Check]) {
    for c in checks {
        print!("{}", check_text(c));
    }
}

fn check_text(c: &Check) -> String {
    let status = match (c.required, c.pass) {
        (false, _) => "NOTE",
        (true, true) => "PASS",
        (true, false) => "FAIL",
    };
    let mut text = format!("{status} {}: {}\n", c.id, c.detail);
    if !c.pass {
        text.push_str(&format!("  Fix: {}\n", c.fix));
    }
    text
}

fn inspect(root: &Path, live_store: bool) -> Vec<Check> {
    let vendors = crate::init_cmd::read_enabled_agent_selection(root)
        .map(crate::session::enabled_headless_vendors)
        .unwrap_or_else(|| vec![crate::session::resolve_headless_vendor(root)]);
    let env = Environment::capture();
    let home = crate::aida_home_dir();
    let mut checks = Vec::new();
    for vendor in &vendors {
        let mut vendor_checks = containment_checks(root, vendor.as_str(), false);
        vendor_checks.push(crate::vendors::host_diagnostics::auth_check(
            vendor.as_str(),
            home.as_deref(),
            &env,
        ));
        // trace:BUG-2510 | ai:codex
        match crate::agent_config::load_vendor_env_passthrough(root, vendor.as_str()) {
            Ok(names) => vendor_checks.extend(names.iter().map(|name| {
                advisory(check(
                    &format!("env-passthrough-{name}"),
                    env.get(name).is_some(),
                    false,
                    if env.get(name).is_some() {
                        format!("configured environment name is set: {name}")
                    } else {
                        format!("configured environment name is unset: {name}")
                    },
                    &format!("set {name} in the launching host environment"),
                ))
            })),
            Err(error) => vendor_checks.push(check(
                "env-passthrough-config",
                false,
                false,
                &format!("invalid credential passthrough configuration: {error}"),
                "fix env_passthrough in agents.toml",
            )),
        }
        for check in &mut vendor_checks {
            check.id = format!("{}:{}", vendor.as_str(), check.id);
        }
        checks.extend(vendor_checks);
    }
    // trace:STORY-3202 | ai:claude
    let names: Vec<_> = vendors.iter().map(|v| v.as_str()).collect();
    // `live_store` is false only for `report` (aida init): no outward agy call.
    let probe =
        crate::vendors::host_diagnostics::agy_lane_probe(&names, &env, home.as_deref(), live_store);
    checks.extend(probe);
    if vendors.is_empty() {
        checks.push(check(
            "enabled-agents",
            false,
            true,
            "no lane vendors are enabled",
            "enable at least one [agents] profile before launching lanes",
        ));
    }
    let main = git(root, &["rev-parse", "refs/remotes/origin/HEAD"]);
    let built = crate::upgrade_release::build_git_sha();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let live_dir = crate::live_binary::default_live_dir().ok();
    let dev_build = crate::aida_bin::current_executable_path()
        .is_some_and(|exe| is_dev_executable(&exe, live_dir.as_deref()));
    let same_project = root.join("aida-cli-lib/build.rs").is_file()
        && git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .zip(git(
            source,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ))
        .is_some_and(|(project, built)| project == built);
    let binary = binary_check(
        dev_build,
        same_project,
        built,
        crate::upgrade_release::build_git_dirty(),
        main.as_deref(),
    );
    // A behind dev binary also says why the autobuild is not promoting.
    // trace:BUG-2787 | ai:claude
    let behind = (dev_build && same_project && !binary.pass)
        .then(|| {
            let log = crate::binary_freshness::autobuild_log_path();
            autobuild_check(root, built, chrono::Utc::now().timestamp(), log.as_deref())
        })
        .flatten();
    checks.push(if dev_build || !live_store {
        binary
    } else {
        release_binary_check(
            crate::upgrade_release::current_version(),
            latest_release().as_deref(),
            crate::upgrade_release::build_git_dirty(),
        )
    });
    checks.extend(behind);
    // trace:BUG-3100 | ai:codex
    let identity = |key: &str| {
        let mut cmd = Command::new("git");
        cmd.current_dir(root).args(["config", "--get", key]);
        crate::review_watch::forge::clear_routing(&mut cmd);
        // GIT_CONFIG redirects `git config` alone. GIT_CONFIG_GLOBAL and
        // GIT_CONFIG_SYSTEM stay: every Git process of this person reads them.
        cmd.env_remove("GIT_CONFIG");
        read_git(cmd)
    };
    let name = identity("user.name");
    let email = identity("user.email");
    checks.push(git_identity_check(name.as_deref(), email.as_deref()));
    let store = root.join(".aida-store");
    let head = git(&store, &["rev-parse", "HEAD"]);
    let remote = live_store
        .then(|| {
            git(
                &store,
                &[
                    "ls-remote",
                    "--exit-code",
                    "origin",
                    "refs/heads/aida-store",
                ],
            )
        })
        .flatten()
        .and_then(|s| s.split_whitespace().next().map(str::to_string));
    if live_store {
        checks.push(check(
            "store-remote",
            matching_store(head.as_deref(), remote.as_deref()),
            false,
            "store HEAD compared with live origin aida-store (bounded read-only probe)",
            "run `aida pull` and resolve any store divergence; verify origin connectivity",
        ));
    }
    // The separate lane cache transport must provide real in-sandbox evidence.
    // Host config or a successful host-side `sccache --show-stats` cannot prove it.
    checks.push(cache_check(
        crate::session::cargo_home_dir().as_deref(),
        &env,
    ));
    if live_store {
        checks.push(cache_reachability_check(crate::lane_job::probe_cache(root)));
        checks.push(cache_reuse_check(crate::lane_job::probe_cache_reuse(root)));
    }
    checks
}

// Only point Cargo at an already-installed user executable. This is not a
// cache transport or an in-lane reachability assertion. Preserve other settings.
fn fix_cargo_cache(home: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let wrapper = home.join("bin/sccache");
    if !std::fs::metadata(&wrapper)
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    {
        return Ok(());
    }
    let path = home.join("config.toml");
    // Cargo's legacy extensionless file wins; leave that manual configuration alone.
    if home.join("config").exists() {
        return Ok(());
    }
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("reading user Cargo config"),
    };
    let mut doc = body
        .parse::<toml_edit::DocumentMut>()
        .context("parsing user Cargo config")?;
    if doc
        .get("build")
        .is_some_and(|b| !b.is_table() && !b.is_inline_table())
    {
        anyhow::bail!("user Cargo [build] must be a table; repair it manually");
    }
    if doc
        .get("build")
        .and_then(|b| b.get("rustc-wrapper"))
        .is_some()
    {
        return Ok(());
    }
    let wrapper = wrapper.to_str().context("sccache path is not Unicode")?;
    doc["build"]["rustc-wrapper"] = toml_edit::value(wrapper);
    aida_core::write_config_atomic(&path, doc.to_string())?;
    Ok(())
}

/// `aida init`'s one-line readiness summary. A first run never asked for
/// unattended agent runs, so their unmet checks are not failures here; the
/// full list stays behind `aida doctor --lane-host`.
// trace:TASK-3961 | ai:claude
pub(crate) fn first_run_summary(checks: &[Check]) -> String {
    let unmet = checks.iter().filter(|c| c.required && !c.pass).count();
    if unmet == 0 {
        "Unattended agent runs: ready (details: `aida doctor --lane-host`)".into()
    } else {
        format!(
            "Optional: unattended agent runs need setup ({unmet} item{}); see `aida doctor --lane-host` when you want them",
            if unmet == 1 { "" } else { "s" }
        )
    }
}

pub(crate) fn report_summary(root: &Path) {
    println!("  {}", first_run_summary(&inspect(root, false)));
}

pub(crate) fn run(root: &Path, fix: bool, json: bool) -> Result<()> {
    let home = crate::aida_home_dir().context("cannot resolve user home")?;
    if fix && !crate::vendors::host_diagnostics::user_preset_matches(&home) {
        crate::config_cmd::apply_permission_posture(
            root,
            crate::cli::ConfigPermissionTier::Contained,
            crate::config_cmd::PermissionPostureScope::User,
        )
        .context("applying user permission preset")?;
    }
    if fix {
        let env = Environment::capture();
        if env.get("RUSTC_WRAPPER").is_none() {
            if let Some(cargo) = crate::session::cargo_home_dir() {
                fix_cargo_cache(&cargo)?;
            }
        }
    }
    let checks = inspect(root, true);
    if json {
        println!("{}", serde_json::to_string_pretty(&checks)?);
    } else {
        render(&checks);
    }
    if checks.iter().any(|c| c.required && !c.pass) {
        if json {
            return Err(crate::TypedPayloadEmitted.into());
        }
        anyhow::bail!("lane host is not fully verified; see failed checks above");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vendors::host_diagnostics::{auth_check, codex_config_check};

    // trace:BUG-3100 | ai:codex
    #[test]
    fn bug_3100_identity_reports_only_missing_keys() {
        let name = "Quasar 3100 Fiddlehead";
        let email = "quasar-3100@example.test";
        let missing = git_identity_check(None, None);
        assert!(missing.required && !missing.containment && !missing.pass);
        assert_eq!(missing.detail, "missing user.name and user.email");
        assert_eq!(
            missing.fix,
            r#"run in the main checkout: git config --local user.name "<name>" && git config --local user.email "<address>""#
        );
        let no_email = git_identity_check(Some(name), None);
        assert!(!no_email.pass);
        assert_eq!(no_email.detail, "missing user.email");
        assert_eq!(
            no_email.fix,
            r#"run in the main checkout: git config --local user.email "<address>""#
        );
        let blank = git_identity_check(Some(" \t\n"), Some(email));
        assert!(!blank.pass);
        assert_eq!(blank.detail, "missing user.name");
        assert_eq!(
            blank.fix,
            r#"run in the main checkout: git config --local user.name "<name>""#
        );
        let ready = git_identity_check(Some(name), Some(email));
        assert!(ready.pass);
        assert_eq!(ready.detail, "user.name and user.email are set");
        for row in [missing, no_email, blank, ready] {
            assert_eq!(row.id, "git-identity");
            for output in [check_text(&row), serde_json::to_string(&row).unwrap()] {
                assert!(!output.contains(name) && !output.contains(email));
            }
        }
    }

    #[test]
    fn bug_3100_inspect_reads_main_checkout_config() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let linked = temp.path().join("linked");
        let home = temp.path().join("home");
        std::fs::create_dir(&main).unwrap();
        std::fs::create_dir(&home).unwrap();
        let global = home.join("gitconfig");
        let mut ambient = crate::test_env::AmbientGuard::hermetic_and(
            &linked,
            None,
            &[
                ("HOME", home.to_str()),
                ("AIDA_HOME", home.to_str()),
                ("GIT_CONFIG_GLOBAL", global.to_str()),
                ("GIT_CONFIG_NOSYSTEM", Some("1")),
                ("GIT_CONFIG", None),
                ("GIT_CONFIG_COUNT", None),
                ("GIT_CONFIG_PARAMETERS", None),
                ("GIT_DIR", None),
                ("GIT_WORK_TREE", None),
                ("GIT_INDEX_FILE", None),
                ("GIT_AUTHOR_NAME", None),
                ("GIT_AUTHOR_EMAIL", None),
                ("GIT_COMMITTER_NAME", None),
                ("GIT_COMMITTER_EMAIL", None),
            ],
        );
        crate::test_git::commit_fixture(&main);
        let git = crate::test_git::submodule::git;
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
            ],
        );
        let identity = || {
            let root = crate::main_worktree_root_from(&crate::find_project_root().unwrap());
            assert_eq!(root, main);
            inspect(&root, false)
                .into_iter()
                .find(|row| row.id == "git-identity")
                .expect("missing git-identity check")
        };
        assert!(!identity().pass);
        let other = crate::test_git::submodule::repo();
        for key in ["user.name", "user.email"] {
            let value = git(other.path(), &["config", "--local", "--get", key]);
            assert!(
                !value.trim().is_empty(),
                "{key} missing in the other repository"
            );
        }
        for (variable, target) in [("GIT_DIR", ".git"), ("GIT_CONFIG", ".git/config")] {
            ambient.set_key(variable, other.path().join(target).to_str().unwrap());
            let row = inspect(&main, false)
                .into_iter()
                .find(|row| row.id == "git-identity")
                .unwrap();
            assert!(!row.pass, "{variable}");
            assert_eq!(row.detail, "missing user.name and user.email");
            ambient.unset_key(variable);
        }

        git(&main, &["config", "--local", "user.name", "Fixture"]);
        assert!(!identity().pass);
        git(
            &main,
            &["config", "--local", "user.email", "fixture@example.test"],
        );
        assert!(identity().pass);

        git(&main, &["config", "extensions.worktreeConfig", "true"]);
        git(&linked, &["config", "--worktree", "user.email", " "]);
        assert!(identity().pass);
        git(&main, &["config", "--local", "--remove-section", "user"]);
        git(&main, &["config", "--global", "user.name", "Fixture"]);
        git(
            &main,
            &["config", "--global", "user.email", "fixture@example.test"],
        );
        assert!(identity().pass);

        std::fs::remove_file(global).unwrap();
        ambient.set_key("GIT_AUTHOR_NAME", "Fixture");
        ambient.set_key("GIT_AUTHOR_EMAIL", "fixture@example.test");
        ambient.set_key("GIT_COMMITTER_NAME", "Fixture");
        ambient.set_key("GIT_COMMITTER_EMAIL", "fixture@example.test");
        assert!(!identity().pass);
    }

    // trace:TASK-3961 | ai:claude
    #[test]
    fn task3961_first_run_summary_is_one_line_without_fail() {
        let unmet = [
            check("claude:bubblewrap", false, true, "blocked", "fix"),
            check("build-cache", false, false, "no sccache", "fix"),
            advisory(check("binary", false, false, "unverified", "fix")),
            check("claude:os-wrap", true, true, "ok", "fix"),
        ];
        let line = first_run_summary(&unmet);
        assert_eq!(line.lines().count(), 1);
        assert!(!line.contains("FAIL"), "{line}");
        assert!(line.starts_with("Optional:"), "{line}");
        assert!(
            line.contains("(2 items)"),
            "advisory checks are not counted: {line}"
        );
        assert!(line.contains("aida doctor --lane-host"), "{line}");
        let one = first_run_summary(&unmet[..1]);
        assert!(one.contains("(1 item)"), "{one}");
        let ready = first_run_summary(&unmet[2..]);
        assert!(ready.starts_with("Unattended agent runs: ready"), "{ready}");
    }

    #[test]
    // The host applies this reviewed FAQ-151 text from the PR body to the store.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.acbeedc3 | ai:codex
    fn faq_pointer_retains_manual_steps_and_required_cache_probe() {
        let faq = include_str!("../../docs/advanced/lane-host-checklist.md");
        for required in [
            "aida doctor --lane-host",
            "aida doctor --lane-host --fix",
            "docs/cli/07-project-setup.md#lane-host-readiness",
            "Configure SSH access",
            "may need an `/etc/hosts` pin",
            "the mirror's LAN address or loopback on the server itself",
            "~/.local/bin",
            "aida doctor --fix-sandbox",
            "Clone the project",
            "Log in with the selected vendor CLI",
            "Fetch dependencies on the host",
            "required finding with a fix hint",
        ] {
            assert!(faq.contains(required), "FAQ-151 missing {required}");
        }
        assert!(!faq.contains("in-sandbox cache reachability remains advisory"));
    }

    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn policy_errors_and_uncontained_posture_refuse() {
        use crate::session::ContainmentPosture::*;
        let posture_check =
            |posture| posture_check(crate::session::HeadlessVendor::Claude.as_str(), posture);
        assert!(!posture_check(Ok(None)).pass);
        let error = anyhow::anyhow!("opaque parse diagnostic").context("reading\u{85}policy");
        let failed = posture_check(Err(error));
        assert!(!failed.pass);
        assert_eq!(failed.detail, "reading policy");
        assert!(posture_check(Ok(Aida)).pass);
        let native = posture_check(Ok(Native));
        assert!(native.pass);
        assert!(native.detail.contains("not AIDA-contained"));
    }

    #[test]
    fn bug_2972_reports_headless_policy_refusals() {
        use crate::session::HeadlessVendor::{Agy, Claude, Codex};
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_HOME", root.to_str().unwrap())]);
        let policy = format!(
            "[contained.vendors]\n{} = 'none'\n{} = 'invalid'\n",
            Agy.launch_vendor().as_str(),
            Codex.as_str()
        );
        let _remove_policy_blob = crate::trusted_config::task_2161_commit_policy(root, &policy);
        let check = |vendor: crate::session::HeadlessVendor| {
            containment_checks(root, vendor.launch_vendor().as_str(), true).remove(0)
        };
        let agy = check(Agy);
        assert!(!agy.pass);
        for output in [check_text(&agy), serde_json::to_string(&agy).unwrap()] {
            for reason in [
                "only to an interactive operator start",
                "Supported [contained.vendors] settings",
                "explicit opt-in in the trusted default-branch config",
            ] {
                assert!(output.contains(reason), "{output}");
            }
            assert!(!output.contains("--lane-host --fix"), "{output}");
        }
        assert!(agy.fix.contains(Claude.as_str()) && agy.fix.contains(Codex.as_str()));
        assert!(agy.fix.contains("interactive"));
        let final_line = |checks: &[Check]| validate_containment(checks).unwrap_err().to_string();
        assert!(!final_line(std::slice::from_ref(&agy)).contains("--lane-host --fix"));
        assert!(final_line(&[agy, wrap_check(Some(false))]).contains("--lane-host --fix"));

        let invalid = check(Codex);
        let missing =
            containment_checks(tempfile::tempdir().unwrap().path(), Codex.as_str(), true).remove(0);
        for (row, reason) in [
            (invalid, "must be \"aida\" or \"native\""),
            (missing, "without a trusted policy"),
        ] {
            assert!(!row.pass);
            assert!(row.detail.contains(reason), "{}", row.detail);
        }
    }

    #[test]
    fn bug_2972_redacts_malformed_agents_toml() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_HOME", root.to_str().unwrap())]);
        let path = root.join(".aida/agents.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for body in [
            "[vendors.sentinel-credential]\nenv_passthrough = true\n",
            "[agents]\ndefault_flags = [\"sentinel-credential\x1b[31m\"\n",
        ] {
            std::fs::write(&path, body).unwrap();
            let row =
                containment_checks(root, crate::session::HeadlessVendor::Claude.as_str(), true)
                    .remove(0);
            assert!(!row.pass);
            for output in [check_text(&row), serde_json::to_string(&row).unwrap()] {
                assert!(
                    !output.contains("sentinel-credential"),
                    "config text leaked: {output}"
                );
                assert!(!output.contains('\x1b') && !output.contains("\\u001b"));
                assert!(output.contains("the containment setting in .aida/agents.toml or .aida/config.toml is unreadable or invalid"), "{output}");
            }
        }
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn cache_never_claims_host_installation_proves_lane_reachability() {
        let check = cache_reachability_check(Err(anyhow::anyhow!("unreachable")));
        assert!(check.required);
        assert!(!check.pass);
        assert!(!check.containment);
        assert!(check.detail.contains("unreachable"));
        assert!(cache_reachability_check(Ok(())).pass);
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn release_freshness_requires_current_clean_version_and_live_evidence() {
        assert!(release_binary_check("1.2.3", Some("v1.2.3"), false).pass);
        for (latest, dirty) in [
            (None, false),
            (Some("v1.2.4"), false),
            (Some("bad"), false),
            (Some("v1.2.3"), true),
        ] {
            let row = release_binary_check("1.2.3", latest, dirty);
            assert!(row.required && !row.pass);
            assert!(row.fix.contains("aida upgrade"));
        }
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn explicit_off_refuses_and_unset_uses_lane_default() {
        assert!(!wrap_check(Some(false)).pass);
        assert!(wrap_check(None).pass);
        assert!(wrap_check(Some(true)).pass);
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn missing_or_blocked_bwrap_refuses() {
        use crate::session::BwrapAvailability::*;
        assert!(!bwrap_check(NotInstalled).pass);
        assert!(
            !bwrap_check(UsernsBlocked {
                hint: "blocked".into()
            })
            .pass
        );
        assert!(bwrap_check(Ok).pass);
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn codex_requires_explicit_current_preset() {
        let valid = "sandbox_mode='workspace-write'\napproval_policy='never'\n[sandbox_workspace_write]\nnetwork_access=true\nwritable_roots=[]\n";
        assert!(codex_config_check(Some(valid)).pass);
        for invalid in [
            None,
            Some("bad ["),
            Some(""),
            Some("sandbox_mode='danger-full-access'"),
        ] {
            assert!(!codex_config_check(invalid).pass);
        }
        assert!(!codex_config_check(Some(&valid.replace("[]", "['~/.cargo']"))).pass);
        assert!(
            !codex_config_check(Some(
                &valid.replace("network_access=true", "network_access=false")
            ))
            .pass
        );
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn credential_presence_is_not_assumed() {
        let env = Environment::default();
        for vendor in ["codex", "claude", "agy"] {
            assert!(!auth_check(vendor, None, &env).pass);
        }
        let env = Environment::from_pairs([("OPENAI_API_KEY".into(), "fixture".into())]);
        assert!(auth_check("codex", None, &env).pass);
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        std::fs::write(home.path().join(".codex/auth.json"), "fixture").unwrap();
        assert!(auth_check("codex", Some(home.path()), &Environment::default()).pass);
    }
    #[test]
    fn unknown_or_stale_binary_is_not_current() {
        assert!(!matching_revision("unknown", Some("abc123")));
        assert!(!matching_revision("", Some("abc123")));
        assert!(!matching_revision("abc123", None));
        assert!(!matching_revision("abc123", Some("def456")));
        assert!(matching_revision("abc123", Some("abc123456")));
    }
    #[test]
    fn promoted_live_binary_checks_dev_freshness() {
        let live = Path::new("/home/operator/.local/share/aida/live");
        for exe in [
            live.join("aida"),
            Path::new("/repo/target/agent/aida").into(),
        ] {
            let dev = is_dev_executable(&exe, Some(live));
            assert!(dev);
            let stale = binary_check(dev, true, "abc", false, Some("def"));
            assert!(stale.required && !stale.pass);
            assert!(stale.fix.contains("aida dev build"));
            assert!(binary_check(dev, true, "abc", false, Some("abcdef")).pass);
            assert!(!binary_check(dev, false, "abc", false, Some("def")).required);
        }
        let custom = Path::new("/srv/aida-dev");
        assert!(is_dev_executable(&custom.join("aida"), Some(custom)));
        assert!(!is_dev_executable(Path::new("/usr/bin/aida"), Some(live)));
        assert!(!is_dev_executable(&live.join("other"), Some(live)));
    }

    #[test]
    fn binary_release_and_foreign_project_are_advisory() {
        for (dev, same) in [(false, true), (false, false), (true, false)] {
            let row = binary_check(dev, same, "abc", false, Some("def"));
            assert!(!row.required);
            assert!(!row.pass);
            assert!(row.detail.contains("unverified"));
        }
        assert!(binary_check(true, true, "abc", false, Some("abcdef")).pass);
        assert!(binary_check(true, true, "abc", false, Some("def")).required);
        assert!(!binary_check(true, true, "abc", true, Some("abcdef")).pass);
    }

    #[test]
    fn relocated_claude_auth_and_oauth_are_recognized() {
        let dir = tempfile::tempdir().unwrap();
        let env = Environment::from_pairs([(
            "CLAUDE_CONFIG_DIR".into(),
            dir.path().as_os_str().to_os_string(),
        )]);
        assert!(!auth_check("claude", None, &env).pass);
        std::fs::write(dir.path().join(".credentials.json"), "fixture").unwrap();
        assert!(auth_check("claude", None, &env).pass);
        let env = Environment::from_pairs([("CLAUDE_CODE_OAUTH_TOKEN".into(), "fixture".into())]);
        assert!(auth_check("claude", None, &env).pass);
    }

    #[test]
    fn ssh_probe_preserves_operator_options() {
        assert_eq!(
            batch_ssh("ssh -i /custom/key -o ProxyJump=jump"),
            "ssh -i /custom/key -o ProxyJump=jump -o BatchMode=yes -o ConnectTimeout=5"
        );
    }

    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn store_needs_both_live_and_local_evidence() {
        assert!(!matching_store(None, None));
        assert!(!matching_store(Some("abc"), None));
        assert!(!matching_store(Some("abc"), Some("def")));
        assert!(matching_store(Some("abc"), Some("abc")));
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ac4b8ea3 | ai:codex
    fn relocated_cargo_home_is_used_for_checks_and_fixes() {
        use std::os::unix::fs::PermissionsExt;
        let relocated = tempfile::tempdir().unwrap();
        let _guard = crate::test_env::EnvVarsGuard::set(&[(
            "CARGO_HOME",
            relocated.path().to_str().unwrap(),
        )]);
        let cargo = crate::session::cargo_home_dir().unwrap();
        assert_eq!(cargo, relocated.path());
        std::fs::create_dir(cargo.join("bin")).unwrap();
        let wrapper = cargo.join("bin/sccache");
        std::fs::write(&wrapper, "fixture").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        fix_cargo_cache(&cargo).unwrap();
        assert!(cargo.join("config.toml").is_file());
        assert!(cache_check(Some(&cargo), &Environment::default()).pass);
    }

    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ac4b8ea3 | ai:codex
    fn cargo_fix_needs_installed_wrapper_and_preserves_custom_config() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        fix_cargo_cache(home.path()).unwrap();
        let config = home.path().join("config.toml");
        assert!(!config.exists());
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wrapper = bin.join("sccache");
        std::fs::write(&wrapper, "fixture").unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&config, "[net]\noffline = true\n").unwrap();
        fix_cargo_cache(home.path()).unwrap();
        let once = std::fs::read_to_string(&config).unwrap();
        let parsed: toml::Value = once.parse().unwrap();
        assert_eq!(parsed["build"]["rustc-wrapper"].as_str(), wrapper.to_str());
        assert_eq!(parsed["net"]["offline"].as_bool(), Some(true));
        fix_cargo_cache(home.path()).unwrap();
        assert_eq!(once, std::fs::read_to_string(&config).unwrap());
        std::fs::write(&config, "[build]\nrustc-wrapper = '/custom/wrapper'\n").unwrap();
        fix_cargo_cache(home.path()).unwrap();
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("/custom/wrapper"));
    }
    #[test]
    fn lane_host_flag_preserves_store_fix_syntax() {
        use clap::Parser;
        let args =
            crate::doctor_cmd::DoctorArgs::try_parse_from(["doctor", "--lane-host", "--fix"])
                .unwrap();
        assert!(args.lane_host);
        assert_eq!(args.fix.as_deref(), Some("lane-host"));
        let args = crate::doctor_cmd::DoctorArgs::try_parse_from([
            "doctor",
            "--fix",
            "id-collisions",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(args.fix.as_deref(), Some("id-collisions"));
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn configured_cache_can_pass_without_claiming_lane_reachability() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let env = Environment::default();
        assert!(!cache_check(Some(home.path()), &env).pass);
        std::fs::create_dir_all(home.path().join("bin")).unwrap();
        let wrapper = home.path().join("bin/sccache");
        std::fs::write(&wrapper, "fixture").unwrap();
        let config = home.path().join("config.toml");
        std::fs::write(
            &config,
            format!("[build]\nrustc-wrapper = {:?}\n", wrapper.to_str().unwrap()),
        )
        .unwrap();
        assert!(!cache_check(Some(home.path()), &env).pass);
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(cache_check(Some(home.path()), &env).pass);
        std::fs::write(
            home.path().join("config"),
            "[build]\nrustc-wrapper = '/missing'\n",
        )
        .unwrap();
        assert!(
            !cache_check(Some(home.path()), &env).pass,
            "Cargo's legacy config wins"
        );
        let env =
            Environment::from_pairs([("RUSTC_WRAPPER".into(), wrapper.as_os_str().to_os_string())]);
        assert!(
            cache_check(None, &env).pass,
            "environment wrapper overrides Cargo config"
        );
        let env = Environment::from_pairs([("RUSTC_WRAPPER".into(), "".into())]);
        assert!(
            !cache_check(Some(home.path()), &env).pass,
            "empty env wrapper disables caching"
        );
        assert!(cache_reachability_check(Ok(())).required);
    }

    #[test]
    // trace:BUG-2519 | ai:codex
    fn cache_reuse_is_separate_advisory_performance_evidence() {
        let failed = cache_reuse_check(Err(anyhow::anyhow!("path-sensitive")));
        assert!(!failed.pass && !failed.required && !failed.containment);
        assert!(failed.detail.contains("path-sensitive"));
        let passed = cache_reuse_check(Ok(()));
        assert!(passed.pass && !passed.required && !passed.containment);
    }

    #[test]
    fn unsupported_auth_is_explicitly_advisory() {
        let check = auth_check("unsupported", None, &Environment::default());
        assert!(!check.pass);
        assert!(!check.required);
        assert!(check.detail.contains("unverifiable"));
    }

    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ace1a25e | ai:codex
    fn agy_auth_source_is_required_with_a_login_hint() {
        for vendor in ["agy", "antigravity"] {
            let row = auth_check(vendor, None, &Environment::default());
            assert!(row.required && !row.pass);
            assert!(row.fix.contains("OAuth login"));
        }
    }

    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ac1692c8 | ai:codex
    fn containment_refusals_stop_before_following_mutation() {
        use crate::session::{BwrapAvailability, ContainmentPosture};
        let posture_check =
            |posture| posture_check(crate::session::HeadlessVendor::Claude.as_str(), posture);
        for failed in [
            posture_check(Ok(ContainmentPosture::None)),
            wrap_check(Some(false)),
            bwrap_check(BwrapAvailability::NotInstalled),
            codex_config_check(None),
        ] {
            let mut mutated = false;
            let result = (|| -> Result<()> {
                preflight_with(false, || vec![failed], &|| None)?;
                mutated = true;
                Ok(())
            })();
            assert!(!mutated);
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("aida doctor --lane-host --fix"));
        }
        // trace:TASK-4406 | ai:claude — a hint never refuses passing checks.
        let aida = || vec![posture_check(Ok(ContainmentPosture::Aida))];
        assert!(preflight_with(false, aida, &|| Some(anyhow::anyhow!("denied"))).is_ok());
    }

    #[test]
    fn previews_skip_host_gate_and_contained_parent_skips_host_probes() {
        assert!(needs_preflight(true, false, false, false));
        for (headless, dry, no_launch, list) in [
            (false, false, false, false),
            (true, true, false, false),
            (true, false, true, false),
            (true, false, false, true),
        ] {
            assert!(!needs_preflight(headless, dry, no_launch, list));
        }
        let probe = || panic!("nested launches must not probe host files or bwrap");
        preflight_with(true, probe, &|| None).unwrap();
    }

    #[test]
    fn lane_host_rejects_ignored_doctor_options() {
        use clap::Parser;
        for flag in [
            "--yes",
            "--force",
            "--all",
            "--heal",
            "--lane-capacity",
            "--fix-sandbox",
            "--contradictions",
        ] {
            assert!(
                crate::doctor_cmd::DoctorArgs::try_parse_from(["doctor", "--lane-host", flag])
                    .is_err(),
                "{flag}"
            );
        }
        assert!(crate::doctor_cmd::DoctorArgs::try_parse_from([
            "doctor",
            "--lane-host",
            "--category",
            "foo"
        ])
        .is_err());
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ac4b8ea3 | ai:codex
    fn relocated_codex_home_is_checked_and_fixed_consistently() {
        let home = tempfile::tempdir().unwrap();
        let relocated = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_HOME", home.path().to_str().unwrap()),
            ("CODEX_HOME", relocated.path().to_str().unwrap()),
        ]);
        use crate::vendors::host_diagnostics::{codex_home, user_preset_matches, workspace_check};
        assert!(!workspace_check("codex").unwrap().pass);
        crate::config_cmd::apply_permission_posture(
            project.path(),
            crate::cli::ConfigPermissionTier::Contained,
            crate::config_cmd::PermissionPostureScope::User,
        )
        .unwrap();
        assert!(relocated.path().join("config.toml").is_file());
        assert!(!home.path().join(".codex/config.toml").exists());
        assert!(workspace_check("codex").unwrap().pass);
        assert!(user_preset_matches(home.path()));
        let once = std::fs::read(relocated.path().join("config.toml")).unwrap();
        // The same predicate used by --fix now sees the effective config.
        assert!(user_preset_matches(home.path()));
        crate::config_cmd::apply_permission_posture(
            project.path(),
            crate::cli::ConfigPermissionTier::Contained,
            crate::config_cmd::PermissionPostureScope::User,
        )
        .unwrap();
        assert_eq!(std::fs::read_dir(project.path()).unwrap().count(), 0);
        assert_eq!(
            once,
            std::fs::read(relocated.path().join("config.toml")).unwrap()
        );
        std::fs::write(relocated.path().join("auth.json"), "fixture").unwrap();
        assert!(auth_check("codex", Some(home.path()), &Environment::capture()).pass);
        assert_eq!(
            codex_home(
                home.path(),
                &Environment::from_pairs([("CODEX_HOME".into(), "".into())])
            ),
            home.path().join(".codex")
        );
    }

    #[test]
    fn real_preflight_refuses_missing_policy_and_nested_parent_defers_to_child_admission() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_HOME", home.path().to_str().unwrap()),
            ("AIDA_CONTAINED", "0"),
        ]);
        assert!(!containment_checks(root.path(), "claude", false)[0].pass);
        assert!(
            containment_checks(root.path(), "claude", true)[0].pass,
            "explicit sandbox supplies the launch containment request"
        );
        let result = preflight(root.path(), "claude", false);
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("aida doctor --lane-host --fix"));
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
        env.set_key("AIDA_CONTAINED", "1");
        preflight(root.path(), "claude", false).unwrap();
        env.set_key("AIDA_CONTAINED", "typo");
        assert!(preflight(root.path(), "claude", false).is_err());
    }
    #[test]
    // trace:STORY-b6b1278890774ef993d2ebc327862470-565.ac1692c8 | ai:codex
    fn queue_work_no_human_refuses_before_queue_lease_or_worktree_writes() {
        if let Some(output) = crate::test_env::run_path_isolated_test_output() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains("FAIL agent-containment"), "{stdout}");
            assert!(stdout.contains("FAIL os-wrap"), "{stdout}");
            assert!(stdout.contains("FAIL bubblewrap"), "{stdout}");
            assert!(stdout.contains("FAIL codex-config"), "{stdout}");
            assert!(
                stdout.contains("Fix: aida doctor --lane-host --fix"),
                "{stdout}"
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut ambient = crate::test_env::AmbientGuard::hermetic_and(
            root.path(),
            None,
            &[
                ("AIDA_HOME", Some(home.path().to_str().unwrap())),
                ("HOME", Some(home.path().to_str().unwrap())),
                ("AIDA_CONTAINED", Some("0")),
                ("AIDA_HEADLESS_VENDOR", Some("claude")),
                ("AIDA_OS_WRAP", Some("0")),
            ],
        );
        let output = crate::test_git::git_command()
            .current_dir(root.path())
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let storage = aida_core::Storage::new(root.path().join(".aida-store"));
        // Deliberately no queued spec: the host gate must win even over queue
        // lookup and implicit insertion, and it must leave the fixture untouched.
        fn snapshot(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
            fn walk(root: &Path, path: &Path, out: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
                for entry in std::fs::read_dir(path).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        walk(root, &path, out);
                    } else {
                        out.push((
                            path.strip_prefix(root).unwrap().into(),
                            std::fs::read(path).unwrap(),
                        ));
                    }
                }
            }
            let mut out = vec![];
            walk(root, root, &mut out);
            out.sort();
            out
        }
        // Commit only fixture policy so the Codex case passes its independent
        // trusted-default-branch posture check. No real vendor is launched.
        std::fs::create_dir(root.path().join(".aida")).unwrap();
        std::fs::write(
            root.path().join(".aida/config.toml"),
            "[contained.vendors]\ncodex = 'native'\n",
        )
        .unwrap();
        for args in [
            vec!["add", ".aida/config.toml"],
            vec![
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.com",
                "commit",
                "-qm",
                "fixture policy",
            ],
            vec!["update-ref", "refs/remotes/origin/main", "HEAD"],
            vec![
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        ] {
            let output = crate::test_git::git_command()
                .current_dir(root.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let bwrap = bin.join("bwrap");
        std::fs::write(&bwrap, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bwrap, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(home.path().join(".aida")).unwrap();
        let env = Environment::capture();
        let git = std::env::split_paths(env.get("PATH").unwrap())
            .map(|dir| dir.join("git"))
            .find(|path| path.is_file())
            .expect("fixture requires git");
        std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
        ambient.set_key("PATH", &bin);
        ambient.set_key("CODEX_HOME", home.path().join(".codex"));
        let before = snapshot(root.path());
        // Exercise each failure alone, through the actual fresh and drain
        // dispatchers. Positive controls ensure another failed row cannot
        // accidentally make the refusal test pass. trace:STORY-2642 | ai:codex
        for (vendor, contained, wrap, have_bwrap, failed_id) in [
            ("claude", false, "1", true, "agent-containment"),
            ("claude", true, "0", true, "os-wrap"),
            ("claude", true, "1", false, "bubblewrap"),
            ("codex", true, "1", true, "codex-config"),
        ] {
            ambient.set_key("AIDA_HEADLESS_VENDOR", vendor);
            ambient.set_key("AIDA_OS_WRAP", wrap);
            std::fs::write(
                home.path().join(".aida/agents.toml"),
                format!("[agents]\ncontained = {contained}\n"),
            )
            .unwrap();
            let hidden = bin.join("disabled-bwrap");
            if !have_bwrap {
                std::fs::rename(&bwrap, &hidden).unwrap();
            }
            let checks = containment_checks(root.path(), vendor, false);
            let failures: Vec<_> = checks
                .iter()
                .filter(|c| c.containment && !c.pass)
                .map(|c| c.id.as_str())
                .collect();
            assert_eq!(failures, vec![failed_id], "{vendor}: {checks:?}");
            let home_before = snapshot(home.path());
            for route in [
                vec!["TASK-2642", "--no-human"],
                vec!["--drain", "--no-human"],
            ] {
                let mut argv = vec!["aida", "queue", "work"];
                argv.extend(route);
                let cli = crate::TEST_CLI.try_parse_from(argv).unwrap();
                let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
                let err = crate::queue_cmd::handle_queue_command(
                    &args.inner,
                    &storage,
                    &root.path().join(".aida-store"),
                )
                .unwrap_err();
                assert!(
                    err.to_string()
                        .contains("lane host containment checks failed"),
                    "{err:#}"
                );
                assert_eq!(before, snapshot(root.path()));
                assert_eq!(home_before, snapshot(home.path()));
                assert!(!root.path().join(".aida-store").exists());
            }
            if !have_bwrap {
                std::fs::rename(&hidden, &bwrap).unwrap();
            }
        }
        // trace:TASK-4406 | ai:claude — failed checks above + a denied bind: dispatch.
        let home_before = snapshot(home.path());
        let store = root.path().join(".aida-store");
        for (route, full) in [
            (&["PR-123", "--no-human"][..], false),
            (&["TASK-2642", "--role", "implementer", "--no-human"], true),
            (&["next3", "--role", "implementer", "--no-human"], false),
        ] {
            crate::lane_admission::DENY_NEXT_BIND.set(true);
            let argv = ["aida", "queue", "work"].iter().chain(route);
            let cli = crate::TEST_CLI.try_parse_from(argv).unwrap();
            let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
            let err = crate::queue_cmd::handle_queue_command(&args.inner, &storage, &store);
            let err = format!("{:#}", err.unwrap_err());
            assert!(!err.contains("doctor --lane-host"), "{err}");
            let shown = ["impl-task-2642 ", "--spec", "--help`."].map(|t| err.contains(t));
            assert_eq!(shown, [full, full, !full], "{route:?}: {err}");
        }
        assert_eq!(
            (before, home_before),
            (snapshot(root.path()), snapshot(home.path()))
        );
        assert!(!store.exists());
        for preview in ["--dry-run", "--no-launch", "--list-sessions"] {
            let cli = crate::TEST_CLI
                .try_parse_from(["aida", "queue", "work", "TASK-2642", "--no-human", preview])
                .unwrap();
            let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
            if let Err(err) = crate::queue_cmd::handle_queue_command(
                &args.inner,
                &storage,
                &root.path().join(".aida-store"),
            ) {
                assert!(
                    !err.to_string()
                        .contains("lane host containment checks failed"),
                    "{preview}: {err:#}"
                );
            }
        }
    }

    // trace:BUG-2787 | ai:claude
    #[test]
    fn behind_binary_row_names_autobuild_skip_streak_and_hint() {
        fn git(repo: &Path, args: &[&str], date: Option<&str>) -> String {
            let mut cmd = crate::test_git::git_command();
            cmd.arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE");
            if let Some(date) = date {
                cmd.env("GIT_AUTHOR_DATE", date)
                    .env("GIT_COMMITTER_DATE", date);
            }
            let out = cmd.output().expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }
        let commit = |repo: &Path, secs: i64| {
            let date = format!("@{secs} +0000");
            let args = ["commit", "-q", "--allow-empty", "--no-verify", "-m", "c"];
            git(repo, &args, Some(&date));
            git(repo, &["rev-parse", "--short", "HEAD"], None)
        };
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-q", "-b", "main"], None);
        let t0 = 1_700_000_000;
        let built = commit(repo, t0);
        let now = t0 + 12 * 3600;
        for age in [9, 2] {
            commit(repo, now - age * 3600);
        }
        git(
            repo,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
            None,
        );
        let dirty = "skip: primary checkout must be on main with no visible tracked changes or other hidden entries";
        let log = repo.join("fake-autobuild.log");
        std::fs::write(
            &log,
            format!(
                "2026-11-27 01:00:01 promoted and verified: abc\n\
                 2026-11-27 02:00:01 {dirty}\n\
                 2026-11-27 02:30:01 {dirty}\n\
                 2026-11-27 03:00:01 {dirty}\n"
            ),
        )
        .unwrap();

        let row = autobuild_check(repo, &built, now, Some(&log)).expect("behind");
        assert_eq!(row.id, "autobuild");
        assert!(!row.required, "the autobuild row is advisory");
        assert!(!row.pass, "a skip streak is reported as a failing advisory");
        assert_eq!(
            row.detail,
            "live binary 9h / 2 change(s) behind main; autobuild skipping since \
             2026-11-27 02:00:01 (last 2026-11-27 03:00:01): primary checkout must be \
             on main with no visible tracked changes or other hidden entries"
        );
        assert!(
            row.fix
                .contains(&format!("git -C {} status", repo.display())),
            "{}",
            row.fix
        );
        assert!(row.fix.contains("scripts/aida-autobuild.sh"), "{}", row.fix);

        // A streak ended by a promotion: the row still says how far behind, with no skip note.
        std::fs::write(
            &log,
            format!(
                "2026-11-27 02:00:01 {dirty}\n2026-11-27 03:00:01 promoted and verified: abc\n"
            ),
        )
        .unwrap();
        let row = autobuild_check(repo, &built, now, Some(&log)).expect("behind");
        assert!(row.pass, "{}", row.detail);
        assert_eq!(row.detail, "live binary 9h / 2 change(s) behind main");
        // Not behind: no row.
        let head = git(repo, &["rev-parse", "--short", "HEAD"], None);
        assert!(autobuild_check(repo, &head, now, Some(&log)).is_none());
    }
}
