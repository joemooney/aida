//! `aida upgrade` self-update command cluster — check the latest GitHub
//! release, then download + install (or `cargo install`) the new binary over
//! the running one, a `--target` path, or stale sibling installs found from a
//! developer build.
//!
//! Extracted verbatim from `main.rs` (SPIKE-78, pure movement; no behavior
//! change). Shared helpers stay in `main.rs` and are reached via `crate::`:
//! the `InstallMethod` enum + `detect_install_method` / `current_version` /
//! `build_banner`, the `release_target` / `strip_v` / `confirm` /
//! `find_aida_repo_above` helpers (also used by `aida release` / `aida dev`),
//! and the `git_describe_latest_tag` / `git_commits_since_tag` repo probes.

use crate::process_retry::RetryEtxtbsy;
use crate::{
    arm64_linux_release_message, build_banner, confirm, current_version, detect_install_method,
    find_aida_repo_above, git_commits_since_tag, git_describe_latest_tag, normalize_upgrade_mode,
    release_target, strip_v, InstallMethod,
};
use anyhow::{Context, Result};
use colored::Colorize;

// trace:STORY-1728 | ai:claude
#[path = "upgrade_cmd_args.rs"]
pub(crate) mod upgrade_cmd_args;
pub(crate) use upgrade_cmd_args::*;

/// Query GitHub for the latest release tag. Uses curl; no extra dep needed.
fn fetch_latest_release_tag() -> Result<String> {
    let out = std::process::Command::new("curl")
        .args([
            "-sSL",
            "-H",
            "Accept: application/vnd.github+json",
            "https://api.github.com/repos/joemooney/aida/releases/latest",
        ])
        .output()
        .context("Failed to invoke curl — is it installed?")?;
    if !out.status.success() {
        anyhow::bail!("curl failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let body = String::from_utf8(out.stdout).context("GitHub API response not UTF-8")?;
    // Tiny parser — avoids a serde_json dep here and keeps the code simple.
    for line in body.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("\"tag_name\":") {
            let v = rest.trim().trim_start_matches('"');
            if let Some(end) = v.find('"') {
                return Ok(v[..end].to_string());
            }
        }
    }
    anyhow::bail!("Could not parse latest release tag from GitHub response");
}

pub(crate) fn handle_upgrade_command(
    check: bool,
    version: Option<&str>,
    yes: bool,
    target: Option<&str>,
    diff: bool,
) -> Result<()> {
    // --target path: upgrade a specific binary, regardless of what's running.
    if let Some(target) = target {
        return upgrade_specific_binary(std::path::Path::new(target), check, version, yes);
    }

    let install = detect_install_method()?;

    // Developer build: don't try to upgrade ourselves; instead scan for
    // sibling installs and offer to upgrade them.
    if let InstallMethod::DeveloperBuild(_) = &install {
        return upgrade_dev_mode_sibling_scan(check, version, yes, diff);
    }

    upgrade_running_binary(install, check, version, yes)
}

/// The original "upgrade the binary I'm running" flow. Used for cargo and
/// pre-built binary installs.
fn upgrade_running_binary(
    install: InstallMethod,
    check: bool,
    version: Option<&str>,
    yes: bool,
) -> Result<()> {
    check_binary_upgrade_platform(&install)?;
    let current = current_version();
    let install_label = match &install {
        InstallMethod::Cargo(p) => format!("cargo install ({})", p.display()),
        InstallMethod::Binary(p) => format!("pre-built binary ({})", p.display()),
        InstallMethod::DeveloperBuild(p) => format!("developer build ({})", p.display()),
    };
    println!("Current version: {}", build_banner());
    println!("Installed via:   {}", install_label);
    let _ = current; // version is included in build_banner()

    let target_tag = resolve_target_tag(version)?;
    let target_version = strip_v(&target_tag);
    println!("Target version:  {}", target_tag);

    if target_version == current {
        println!("\n{}: already on {}.", "OK".green(), target_tag);
        return Ok(());
    }

    if check {
        println!(
            "\n{}: an upgrade is available. Run `aida upgrade` to install.",
            "INFO".blue()
        );
        return Ok(());
    }

    if !yes
        && !confirm(&format!(
            "\nUpgrade from v{} to {}? [y/N]: ",
            current, target_tag
        ))
    {
        println!("Cancelled.");
        return Ok(());
    }

    match install {
        InstallMethod::Cargo(p) => upgrade_via_cargo(&target_tag, &p),
        InstallMethod::Binary(p) => upgrade_via_release_tarball(&p, &target_tag),
        InstallMethod::DeveloperBuild(_) => unreachable!(),
    }
}

/// `--target PATH` flow: upgrade a specific binary path regardless of what's
/// currently running. Lets a dev-build session refresh `~/.local/bin/aida`.
fn upgrade_specific_binary(
    target_path: &std::path::Path,
    check: bool,
    version: Option<&str>,
    yes: bool,
) -> Result<()> {
    let install = classify_install_path(target_path);
    check_binary_upgrade_platform(&install)?;

    let probed = query_binary_version(target_path);
    let current_version = probed.as_ref().map(|(v, _)| v.clone());
    let current_banner = probed
        .as_ref()
        .map(|(_, b)| b.clone())
        .unwrap_or_else(|| "(not installed)".into());
    let target_tag = resolve_target_tag(version)?;

    println!("Target binary: {}", target_path.display());
    println!("Install type:  {}", install_method_label(&install));
    println!("Current:       {}", current_banner);
    println!("Target:        {}", target_tag);

    if let InstallMethod::DeveloperBuild(p) = &install {
        anyhow::bail!(
            "Refusing to upgrade a developer build at {}.\n\
             Pass --target pointing at a real install (e.g. ~/.local/bin/aida).",
            p.display()
        );
    }

    if current_version.as_deref() == Some(strip_v(&target_tag)) {
        println!(
            "\n{}: {} already on {}.",
            "OK".green(),
            target_path.display(),
            target_tag
        );
        return Ok(());
    }

    if check {
        println!(
            "\n{}: upgrade available for {}. Run `aida upgrade` to install.",
            "INFO".blue(),
            target_path.display()
        );
        return Ok(());
    }

    if !yes
        && !confirm(&format!(
            "\nUpgrade {} to {}? [y/N]: ",
            target_path.display(),
            target_tag
        ))
    {
        println!("Cancelled.");
        return Ok(());
    }

    match install {
        InstallMethod::Cargo(p) => upgrade_via_cargo(&target_tag, &p),
        InstallMethod::Binary(p) => upgrade_via_release_tarball(&p, &target_tag),
        InstallMethod::DeveloperBuild(_) => unreachable!(),
    }
}

/// From a developer build, scan known install locations and report on
/// sibling aida installs, offering to upgrade any that are stale.
pub(crate) fn upgrade_dev_mode_sibling_scan(
    check: bool,
    version: Option<&str>,
    yes: bool,
    diff: bool,
) -> Result<()> {
    let exe = crate::aida_exe_path();
    println!("Current version: {}", build_banner());
    println!("Installed via:   developer build ({})", exe.display());
    println!("Note: developer build doesn't need upgrading. Looking for other installs...");
    println!();

    let target_tag = resolve_target_tag(version)?;
    let target_version = strip_v(&target_tag);

    let candidates = sibling_install_candidates();
    let mut found: Vec<(std::path::PathBuf, Option<(String, String)>)> = Vec::new();
    for path in candidates {
        if path.exists() && path != exe {
            let probed = query_binary_version(&path);
            found.push((path, probed));
        }
    }

    if found.is_empty() {
        println!("(no other aida installs found at common locations)");
        println!("  Searched: ~/.local/bin/, ~/.cargo/bin/, /usr/local/bin/, /opt/aida/bin/");
        return Ok(());
    }

    println!("Found:");
    let mut stale: Vec<std::path::PathBuf> = Vec::new();
    for (path, probed) in &found {
        let mtime = file_mtime_short(path);
        let (label, is_stale) = match probed {
            Some((v, banner)) if v == target_version => (
                format!("{}  · mtime {}  {}", banner, mtime, "up to date".green()),
                false,
            ),
            Some((_, banner)) => (
                format!(
                    "{}  · mtime {}  ({}, latest is {})",
                    banner,
                    mtime,
                    "stale".yellow(),
                    target_tag
                ),
                true,
            ),
            None => (
                format!("(could not detect version) · mtime {}", mtime),
                false,
            ),
        };
        println!("  {:<36}  {}", path.display(), label);
        if is_stale {
            stale.push(path.clone());
        }
    }
    println!();

    if check {
        if stale.is_empty() {
            println!(
                "{}: all sibling installs are at {}.",
                "OK".green(),
                target_tag
            );
            print_unreleased_dev_hint(&exe, &target_tag, diff);
        } else {
            println!(
                "{}: {} sibling install(s) are stale. Run `aida upgrade` to upgrade.",
                "INFO".blue(),
                stale.len()
            );
        }
        return Ok(());
    }

    if stale.is_empty() {
        println!(
            "{}: nothing to do — all sibling installs are at {}.",
            "OK".green(),
            target_tag
        );
        print_unreleased_dev_hint(&exe, &target_tag, diff);
        return Ok(());
    }

    for path in stale {
        println!();
        if !yes
            && !confirm(&format!(
                "Upgrade {} to {}? [y/N]: ",
                path.display(),
                target_tag
            ))
        {
            println!("  skipped {}", path.display());
            continue;
        }
        let install = classify_install_path(&path);
        let result = match install {
            InstallMethod::Cargo(p) => upgrade_via_cargo(&target_tag, &p),
            InstallMethod::Binary(_) => upgrade_via_release_tarball(&path, &target_tag),
            InstallMethod::DeveloperBuild(_) => {
                eprintln!(
                    "  {} {} is itself a developer build, skipping",
                    "warning:".yellow(),
                    path.display()
                );
                Ok(())
            }
        };
        if let Err(e) = result {
            eprintln!("  {} {}: {}", "error:".red(), path.display(), e);
        }
    }

    Ok(())
}

fn install_method_label(install: &InstallMethod) -> String {
    match install {
        InstallMethod::Cargo(_) => "cargo install".to_string(),
        InstallMethod::Binary(_) => "pre-built binary".to_string(),
        InstallMethod::DeveloperBuild(_) => "developer build".to_string(),
    }
}

fn resolve_target_tag(version: Option<&str>) -> Result<String> {
    match version {
        Some(v) => Ok(format!("v{}", v.strip_prefix('v').unwrap_or(v))),
        None => {
            print!("Querying github.com/joemooney/aida for latest release... ");
            std::io::Write::flush(&mut std::io::stdout()).ok();
            let tag = fetch_latest_release_tag()?;
            println!("{}", tag);
            Ok(tag)
        }
    }
}

/// Run `<path> --version` and parse out (version, full_banner). The banner
/// is everything after the program-name prefix and may include a build-time
/// stamp ("0.4.0 (built 2026-05-03T01:30:00Z, sha 866b050)") for binaries
/// built post-EPIC-1-001 — older binaries just have "0.4.0". Returns None
/// if the binary doesn't run or output doesn't look like a version.
fn query_binary_version(path: &std::path::Path) -> Option<(String, String)> {
    let out = std::process::Command::new(path)
        .arg("--version")
        .output_retrying_etxtbsy()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // Strip the leading program name ("aida ", "aida-cli ").
    let banner = ["aida-cli ", "aida "]
        .iter()
        .find_map(|p| s.strip_prefix(*p))
        .map(String::from)
        .unwrap_or(s);
    // Pluck the first whitespace-separated token as the bare version.
    let version = banner
        .split_whitespace()
        .next()
        .filter(|v| {
            v.chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
        })?
        .to_string();
    Some((version, banner))
}

/// When `aida upgrade` runs from a developer build and finds all sibling
/// installs already at the latest released tag, surface the fact that the
/// dev build itself is ahead of that tag — otherwise the user might think
/// "everything's up to date" when really there are unreleased commits
/// sitting in their repo. Pure hint; doesn't trigger any action. When
/// `with_diff` is true, also prints `git log --stat <tag>..HEAD` so the
/// user can vet what `aida dev patch` would ship.
fn print_unreleased_dev_hint(exe: &std::path::Path, target_tag: &str, with_diff: bool) {
    let repo = match find_aida_repo_above(exe) {
        Some(r) => r,
        None => return,
    };
    let latest = match git_describe_latest_tag(&repo) {
        Some(t) => t,
        None => return,
    };
    if latest != target_tag {
        // Latest tag locally doesn't match the latest published release —
        // probably a fetch lag. Don't speculate; just bail quietly.
        return;
    }
    let ahead = git_commits_since_tag(&repo, &latest).unwrap_or(0);
    if ahead == 0 {
        return;
    }
    println!();
    println!(
        "{}: this dev build is {} commit{} ahead of {}.",
        "Note".blue(),
        ahead,
        if ahead == 1 { "" } else { "s" },
        latest
    );

    if with_diff {
        println!();
        println!(
            "{}",
            format!("Unreleased commits ({}..HEAD):", latest).bold()
        );
        println!("{}", "─".repeat(72));
        let log = std::process::Command::new("git")
            .args([
                "log",
                "--stat",
                "--no-decorate",
                "--pretty=format:%C(yellow)%h%Creset %s%n  %C(dim)%an, %ar%Creset",
                &format!("{}..HEAD", latest),
            ])
            .current_dir(&repo)
            .output();
        match log {
            Ok(out) if out.status.success() => {
                print!("{}", String::from_utf8_lossy(&out.stdout));
                if !out.stdout.ends_with(b"\n") {
                    println!();
                }
            }
            _ => {
                println!("  (could not read git log)");
            }
        }
        println!();
    } else {
        println!(
            "      Run {} to see the unreleased commits before shipping.",
            "aida upgrade diff".cyan()
        );
    }

    println!("      To ship those changes AND refresh your sibling installs in one shot:");
    println!("        {}", "aida dev patch".cyan());
    println!("      (or `aida dev release {{minor|major|<version>}}` for a different bump)");
    println!();
    println!(
        "      Or do it manually: `cd {} && ./scripts/release.sh patch`,",
        repo.display()
    );
    println!("      then re-run `aida upgrade`.");
}

/// File mtime as `YYYY-MM-DD` for display next to a binary's version. Useful
/// as a universal "when was this binary placed here" indicator — works even
/// for binaries built before the build-banner stamps existed (pre-EPIC-1-001).
fn file_mtime_short(path: &std::path::Path) -> String {
    let modified = match std::fs::metadata(path).and_then(|m| m.modified()) {
        Ok(m) => m,
        Err(_) => return "(?)".to_string(),
    };
    let secs = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(_) => return "(?)".to_string(),
    };
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|| "(?)".to_string())
}

fn sibling_install_candidates() -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = crate::home_dir() {
        paths.push(home.join(".local/bin/aida"));
        paths.push(home.join(".cargo/bin/aida"));
    }
    paths.push(std::path::PathBuf::from("/usr/local/bin/aida"));
    paths.push(std::path::PathBuf::from("/opt/aida/bin/aida"));
    paths
}

/// Like `detect_install_method` but classifies an arbitrary path rather
/// than the running binary.
fn classify_install_path(path: &std::path::Path) -> InstallMethod {
    let path_str = path.to_string_lossy();
    if path_str.contains("/target/debug/") || path_str.contains("/target/release/") {
        return InstallMethod::DeveloperBuild(path.to_path_buf());
    }
    let cargo_home = std::env::var("CARGO_HOME").ok();
    let cargo_bin = cargo_home
        .map(|h| std::path::PathBuf::from(h).join("bin"))
        .or_else(|| crate::home_dir().map(|h| h.join(".cargo/bin")));
    if let Some(bin) = cargo_bin {
        if path.starts_with(&bin) {
            return InstallMethod::Cargo(path.to_path_buf());
        }
    }
    InstallMethod::Binary(path.to_path_buf())
}

// trace:STORY-3962 | ai:codex
fn notice_old_server(bin: &std::path::Path) {
    let old = bin.join("aida-server");
    if old.symlink_metadata().is_ok() {
        println!("aida-server is no longer part of AIDA; the web pages and server are the separate project aida-web. The old file at {} was left in place.", old.display());
    }
}

/// Re-run `cargo install --git ...` to refresh the binary. Pins to the
/// requested tag so the install matches what the user asked for.
// trace:STORY-2704 | ai:codex
fn upgrade_via_cargo(tag: &str, installed: &std::path::Path) -> Result<()> {
    // Inspect the selected release before Cargo can replace any installed file.
    // Older supported releases contain only the core CLI.
    let manifest = std::process::Command::new("curl")
        .args([
            "-fSL",
            "--connect-timeout",
            "15",
            "--max-time",
            "30",
            "--",
            &format!("https://raw.githubusercontent.com/joemooney/aida/{tag}/Cargo.toml"),
        ])
        .output()
        .context("Failed to fetch release package inventory")?;
    anyhow::ensure!(
        manifest.status.success(),
        "Could not fetch release package inventory for {tag}"
    );
    let manifest = String::from_utf8(manifest.stdout).context("Release manifest is not UTF-8")?;
    let packages = cargo_release_packages(&manifest)?;
    install_cargo_bundle(tag, installed, std::path::Path::new("cargo"), packages)?;
    println!("\n{}: upgraded to {}.", "OK".green(), tag);
    Ok(())
}

// Select from the actual tag's workspace, rather than guessing a version cutoff.
// Missing/invalid inventories refuse before any installation mutation.
// trace:STORY-2704 | ai:codex
fn cargo_release_packages(manifest: &str) -> Result<&'static [&'static str]> {
    let manifest: toml::Value =
        toml::from_str(manifest).context("Invalid release Cargo manifest")?;
    let members = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(toml::Value::as_array)
        .context("Release Cargo manifest has no workspace members")?;
    let members: Vec<&str> = members
        .iter()
        .map(|member| {
            member
                .as_str()
                .context("Release workspace member is not a string")
        })
        .collect::<Result<_>>()?;
    anyhow::ensure!(
        members.contains(&"aida-cli"),
        "Release workspace has no aida-cli package"
    );
    let metadata = manifest["workspace"].get("metadata");
    if metadata.and_then(|m| m.get("aida-tui-bin")) == Some(&toml::Value::Boolean(true)) {
        return Ok(&["aida-cli", "aida-porcelain", "aida-tui"]);
    }
    Ok(if members.contains(&"aida-porcelain") {
        &["aida-cli", "aida-porcelain"]
    } else {
        &["aida-cli"]
    })
}

// Keep Cargo's destination explicit: upgrading a selected installation must
// install its companion beside that binary, even with another Cargo root set.
fn install_cargo_bundle(
    tag: &str,
    installed: &std::path::Path,
    cargo: &std::path::Path,
    packages: &[&str],
) -> Result<()> {
    let bin = installed.parent().context("Cargo binary has no parent")?;
    let root = bin.parent().context("Cargo bin has no install root")?;
    let alias = bin.join("aida-flow");
    let porcelain = packages.contains(&"aida-porcelain");
    if porcelain {
        match std::fs::symlink_metadata(&alias) {
            Ok(_) => anyhow::ensure!(
                std::fs::read_link(&alias).ok().as_deref()
                    == Some(std::path::Path::new("aida-porcelain")),
                "refusing to replace unrelated {}",
                alias.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if packages.contains(&"aida-tui") {
        ensure_own_tui(&bin.join("aida-tui"))?;
    }
    let status = std::process::Command::new(cargo)
        .args([
            "install",
            "--git",
            "https://github.com/joemooney/aida.git",
            "--tag",
            tag,
            "--force",
            "--root",
        ])
        .arg(root)
        .args(packages)
        .status_retrying_etxtbsy()
        .context("Failed to invoke cargo")?;
    anyhow::ensure!(status.success(), "cargo install failed");
    if packages.contains(&"aida-tui") && !bin.join("aida-tui").is_file() {
        anyhow::bail!("Cargo TUI was not installed");
    }
    if porcelain {
        anyhow::ensure!(
            bin.join("aida-porcelain").is_file(),
            "Cargo companion was not installed"
        );
        if std::fs::symlink_metadata(&alias).is_err() {
            std::os::unix::fs::symlink("aida-porcelain", &alias)?;
        }
    }
    notice_old_server(bin);
    Ok(())
}

/// Refuses an existing `aida-tui` unless it is an ELF file that names itself,
/// the rule of the shell installers. The file is read, never run, and opened
/// only once it is known to be a regular file.
// trace:STORY-3962 | ai:claude
pub(crate) fn ensure_own_tui(path: &std::path::Path) -> Result<()> {
    if matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let ours = std::fs::metadata(path).is_ok_and(|m| m.is_file())
        && std::fs::read(path)
            .is_ok_and(|b| b.starts_with(b"\x7fELF") && b.windows(8).any(|w| w == b"aida-tui"));
    anyhow::ensure!(ours, "refusing to replace unrelated {}", path.display());
    Ok(())
}

#[cfg(test)]
mod cargo_bundle_tests {
    use super::*;

    // Starts with a Cargo-only installation, without a companion or alias.
    // trace:STORY-2704 | ai:codex
    #[test]
    fn cargo_upgrade_installs_matching_companion_and_relative_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("aida"), "old core").unwrap();
        let cargo = tmp.path().join("cargo-fixture");
        crate::test_exec::write_executable(
            &cargo,
            r#"#!/bin/sh
[ "$1 $2 $3 $4 $5 $6 $7" = "install --git https://github.com/joemooney/aida.git --tag v1.2.3 --force --root" ] || exit 10
[ "$9" = "aida-cli" ] && [ "${10}" = "aida-porcelain" ] || exit 11
printf 'new core' > "$8/bin/aida"
printf 'matching companion' > "$8/bin/aida-porcelain"
[ "${11}" = "aida-tui" ] || exit 12
touch "$8/bin/aida-tui"
"#,
        );
        let packages = cargo_release_packages(include_str!("../../Cargo.toml")).unwrap();
        assert_eq!(packages, ["aida-cli", "aida-porcelain", "aida-tui"]);
        install_cargo_bundle("v1.2.3", &bin.join("aida"), &cargo, packages).unwrap();
        assert_eq!(
            std::fs::read_to_string(bin.join("aida")).unwrap(),
            "new core"
        );
        assert_eq!(
            std::fs::read_link(bin.join("aida-flow")).unwrap(),
            std::path::Path::new("aida-porcelain")
        );
        assert_eq!(
            std::fs::read_to_string(bin.join("aida-flow")).unwrap(),
            "matching companion"
        );
    }
    // This is the committed v0.15.0 workspace manifest, not a synthetic version
    // boundary. Even an unrelated existing flow command must remain untouched.
    // trace:STORY-2704 | ai:codex
    #[test]
    fn historical_cargo_release_installs_only_core_without_touching_alias() {
        let packages =
            cargo_release_packages(include_str!("../tests/fixtures/upgrade/v0.15.0-Cargo.toml"))
                .unwrap();
        assert_eq!(packages, ["aida-cli"]);
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("aida"), "old core").unwrap();
        std::fs::write(bin.join("aida-flow"), "unrelated command").unwrap();
        std::fs::write(bin.join("aida-tui"), "unrelated tui").unwrap();
        let cargo = tmp.path().join("cargo-fixture");
        crate::test_exec::write_executable(
            &cargo,
            r#"#!/bin/sh
[ "$1 $2 $3 $4 $5 $6 $7" = "install --git https://github.com/joemooney/aida.git --tag v0.15.0 --force --root" ] || exit 10
[ "$#" = 9 ] && [ "$9" = "aida-cli" ] || exit 11
printf 'historical core' > "$8/bin/aida"
"#,
        );
        install_cargo_bundle("v0.15.0", &bin.join("aida"), &cargo, packages).unwrap();
        assert_eq!(
            std::fs::read_to_string(bin.join("aida")).unwrap(),
            "historical core"
        );
        assert_eq!(
            std::fs::read_to_string(bin.join("aida-flow")).unwrap(),
            "unrelated command"
        );
        assert_eq!(
            std::fs::read_to_string(bin.join("aida-tui")).unwrap(),
            "unrelated tui"
        );
        assert!(!bin.join("aida-porcelain").exists());
    }

    // A foreign `aida-tui` stops the upgrade before Cargo runs; an ELF file
    // that names itself is replaced.
    // trace:STORY-3962 | ai:claude
    #[test]
    fn story_3962_cargo_upgrade_replaces_only_its_own_tui() {
        let script = "#!/bin/sh\ntouch \"$0.ran\"\n";
        for existing in ["script", "dangling", "owned"] {
            let tmp = tempfile::tempdir().unwrap();
            let bin = tmp.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            std::fs::write(bin.join("aida"), "old core").unwrap();
            std::fs::write(bin.join("aida-porcelain"), "old companion").unwrap();
            let tui = bin.join("aida-tui");
            match existing {
                "script" => crate::test_exec::write_executable(&tui, script),
                "dangling" => std::os::unix::fs::symlink("missing", &tui).unwrap(),
                _ => std::fs::write(&tui, b"\x7fELF\0old aida-tui\0").unwrap(),
            }
            let mark = tmp.path().join("cargo-ran");
            let cargo = tmp.path().join("cargo-fixture");
            crate::test_exec::write_executable(
                &cargo,
                &format!(
                    "#!/bin/sh\ntouch '{}'\nprintf 'new core' > \"$8/bin/aida\"\n\
                     printf 'new companion' > \"$8/bin/aida-porcelain\"\n\
                     printf 'new tui' > \"$8/bin/aida-tui\"\n",
                    mark.display()
                ),
            );
            let packages = ["aida-cli", "aida-porcelain", "aida-tui"];
            let result = install_cargo_bundle("v1.2.3", &bin.join("aida"), &cargo, &packages);
            if existing == "owned" {
                result.unwrap();
                assert!(mark.exists());
                assert_eq!(std::fs::read_to_string(&tui).unwrap(), "new tui");
                continue;
            }
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("refusing to replace unrelated {}", tui.display()),
                "{existing}"
            );
            assert!(!mark.exists(), "{existing}: cargo ran");
            assert_eq!(
                std::fs::read_to_string(bin.join("aida")).unwrap(),
                "old core"
            );
            assert_eq!(
                std::fs::read_to_string(bin.join("aida-porcelain")).unwrap(),
                "old companion"
            );
            if existing == "script" {
                assert_eq!(std::fs::read_to_string(&tui).unwrap(), script);
                assert!(!bin.join("aida-tui.ran").exists());
            } else {
                assert_eq!(
                    std::fs::read_link(&tui).unwrap(),
                    std::path::Path::new("missing")
                );
            }
        }
    }

    #[test]
    fn invalid_release_inventory_refuses() {
        for manifest in [
            "not toml",
            "[workspace]",
            "[workspace]\nmembers = [42]",
            "[workspace]\nmembers = [\"other\"]",
        ] {
            assert!(cargo_release_packages(manifest).is_err(), "{manifest}");
        }
    }
}

fn check_binary_upgrade_platform(install: &InstallMethod) -> Result<()> {
    if let (InstallMethod::Binary(_), Some(message)) = (install, arm64_linux_release_message()) {
        anyhow::bail!(message);
    }
    Ok(())
}

/// Download the release tarball matching this platform, extract, and install
/// over the existing binary. Uses sudo if the destination is not writable by
/// the current user.
fn upgrade_via_release_tarball(current_exe: &std::path::Path, tag: &str) -> Result<()> {
    let target = release_target().ok_or_else(|| {
        anyhow::anyhow!(arm64_linux_release_message().unwrap_or(
            "Unsupported platform — no release artifact available. Use `cargo install --git` instead.",
        ))
    })?;
    let url = format!(
        "https://github.com/joemooney/aida/releases/download/{}/aida-{}.tar.gz",
        tag, target
    );

    let temp_dir = std::env::temp_dir().join(format!("aida-upgrade-{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir)?;

    println!("\nDownloading {} ...", url);
    let status = std::process::Command::new("curl")
        .args(["-fSL", "-o"])
        .arg(temp_dir.join("aida.tar.gz"))
        .arg(&url)
        .status()
        .context("Failed to invoke curl")?;
    if !status.success() {
        anyhow::bail!(
            "Download failed. Verify {} exists and you have network access.",
            url
        );
    }

    println!("Extracting...");
    let status = std::process::Command::new("tar")
        .args(["xzf"])
        .arg(temp_dir.join("aida.tar.gz"))
        .arg("-C")
        .arg(&temp_dir)
        .status()
        .context("Failed to invoke tar")?;
    if !status.success() {
        anyhow::bail!("tar extraction failed");
    }

    let dest_dir = current_exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Could not determine install directory"))?;
    let needs_sudo = !dest_writable(dest_dir);

    // All files are staged on the destination filesystem before per-file atomic
    // renames, with rollback if a replacement fails. trace:STORY-2704 | ai:codex
    let mut command = if needs_sudo {
        let mut command = std::process::Command::new("sudo");
        command.arg("sh");
        command
    } else {
        std::process::Command::new("sh")
    };
    let status = command
        .arg("-c")
        .arg(include_str!("../../scripts/upgrade-release-bundle.sh"))
        .arg("aida-upgrade")
        .arg(&temp_dir)
        .arg(dest_dir)
        .arg(target)
        .status()
        .context("Failed to install release bundle")?;
    anyhow::ensure!(status.success(), "release bundle installation failed");

    notice_old_server(dest_dir);
    let _ = std::fs::remove_dir_all(&temp_dir);
    println!("\n{}: upgraded to {}.", "OK".green(), tag);
    Ok(())
}

fn dest_writable(dir: &std::path::Path) -> bool {
    let probe = dir.join(format!(".aida-upgrade-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Upgrade aida to the latest release (or a specified version).
/// Detects how aida was installed (cargo / pre-built binary) and uses
/// the matching upgrade strategy. From a developer build with no
/// --target, scans common install locations and offers to upgrade
/// any stale sibling installs.
// trace:TASK-1214 | ai:codex
#[derive(clap::Parser, Debug)]
#[clap(name = "upgrade")]
pub(crate) struct UpgradeArgs {
    /// Install a specific version instead of latest. Format: `v0.4.0`.
    #[clap(long)]
    pub version: Option<String>,

    /// Skip confirmation prompt
    #[clap(long, short = 'y')]
    pub yes: bool,

    /// Upgrade a specific binary path instead of the currently-running one.
    /// Useful from a developer shell to upgrade `~/.local/bin/aida` etc.
    #[clap(long)]
    pub target: Option<String>,

    /// Upgrade action.
    // trace:STORY-1028 | ai:codex
    #[clap(subcommand)]
    pub cmd: Option<crate::cli::UpgradeCommand>,
}

// Handle upgrade before storage resolution — it needs no DB.
// trace:EPIC-1-001 | ai:claude
fn run_upgrade(
    matches: &clap::ArgMatches,
    _ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<()> {
    let args = <UpgradeArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let UpgradeArgs {
        version,
        yes,
        target,
        cmd,
    } = &args;
    let (check, diff) = normalize_upgrade_mode(cmd.as_ref());
    return self::handle_upgrade_command(check, version.as_deref(), *yes, target.as_deref(), diff);
}

// trace:STORY-1728 | ai:claude
pub(crate) static UPGRADE: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "upgrade",
    help_after: "_bg-fetch",
    command: <UpgradeArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run_upgrade),
};
