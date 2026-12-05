//! `aida store` command cluster (EPIC-21) — code↔store commit pairing and
//! orphan-store maintenance. `handle_store_command` dispatches the `status`
//! pairing report (`store_status`), the prepare-commit-msg hook installer
//! (`store_install_hook`), the `compact`/`gc`/`--squash` repack path
//! (`store_compact`, `store_compact_squash`), and the identity-redaction
//! preview (`store_scrub_preview`).
//!
//! Extracted verbatim from `main.rs` (SPIKE-78; pure movement, no behavior
//! change). The drift-comparison helpers that `aida status` also drives —
//! `short_sha`, `store_sha_is_ancestor`, `store_drift_verdict`,
//! `paired_store_sha_for_head`, `current_store_head_sha`, and
//! `print_status_store_drift_section` — stay in `main.rs` (STORY-707); this
//! module reaches them via `crate::`.

use aida_core::exec_context::{EnvLookupError, Environment};
use anyhow::{Context, Result};
use colored::Colorize;

// trace:STORY-1728 | ai:claude
#[path = "store_cmd_args.rs"]
pub(crate) mod store_cmd_args;
pub(crate) use store_cmd_args::*;

use crate::{cli, find_project_root, git_config_value, hostname, short_sha, store_sha_is_ancestor};

pub(crate) fn handle_store_command(cmd: &cli::StoreCommand) -> Result<()> {
    match cmd {
        cli::StoreCommand::Status => store_status(),
        cli::StoreCommand::InstallHook { force } => store_install_hook(*force),
        cli::StoreCommand::Compact { squash, yes } => store_compact(*squash, *yes),
        cli::StoreCommand::ScrubPreview => store_scrub_preview(),
    }
}

/// `aida store compact` (alias `aida store gc`). The bare command runs a deep,
/// non-destructive `git gc --aggressive` on the orphan store. `--squash` is the
/// DESTRUCTIVE history-rewrite path — gated behind `--yes`, prints the plan
/// otherwise, and never runs automatically.
// trace:STORY-733 | ai:claude
/// TASK-1122 (part 3): print the identity this machine will WRITE to the shared
/// store and how the configured redaction rewrites it — so a user can verify,
/// before their first push, that no raw corporate identity will land in a
/// public-mirrored store. Read-only.
// trace:TASK-1122 | ai:claude
fn store_scrub_preview() -> Result<()> {
    let project_root = find_project_root()?;
    let raw_host = hostname();
    let raw_email = git_config_value(&project_root, "user.email");
    let (pub_host, pub_email) = aida_core::git_ops::public_identity();
    let (out_host, out_email) =
        aida_core::git_ops::redacted_identity(&raw_host, raw_email.as_deref());

    println!("Store identity preview — what this machine writes to the shared store:");
    println!();
    if pub_host.is_some() || pub_email.is_some() {
        println!(
            "  {} redaction ACTIVE  ([node] public_* in ~/.aida/config.toml)",
            crate::glyph(crate::glyphs::Glyph::Check).green()
        );
    } else {
        println!(
            "  {} redaction off — the raw system identity is written verbatim.",
            crate::glyph(crate::glyphs::Glyph::Warning).yellow()
        );
        println!(
            "     Set [node] public_email / public_hostname in ~/.aida/config.toml to redact."
        );
    }
    println!();
    let arrow = |raw: &str, out: &str| {
        if raw == out {
            format!("{raw}  (unchanged)")
        } else {
            format!("{raw}  →  {out}")
        }
    };
    println!("  hostname:  {}", arrow(&raw_host, &out_host));
    match (raw_email.as_deref(), out_email.as_deref()) {
        (Some(r), Some(o)) => println!("  email:     {}", arrow(r, o)),
        (Some(r), None) => println!("  email:     {r}  (unchanged)"),
        (None, _) => println!("  email:     (git user.email unset)"),
    }
    Ok(())
}

fn store_compact(squash: bool, yes: bool) -> Result<()> {
    let project_root = find_project_root()?;
    // trace:BUG-2686 | ai:codex
    if Environment::capture().var("AIDA_SCHEDULE_CHILD") == Ok("1")
        && !crate::store_local::scheduled_compaction_enabled(&project_root)?
    {
        return Ok(());
    }

    let store_path = project_root.join(".aida-store");
    if !store_path.exists() {
        anyhow::bail!(
            "no .aida-store/ worktree found at {} — run an `aida` store command first to attach it",
            store_path.display()
        );
    }
    store_compact_at(&store_path, squash, yes)
}

// Keep latency-sensitive maintenance best-effort when lane state is busy or
// unavailable. The core repack lock independently serializes Git maintenance.
// trace:BUG-2686 | ai:codex
pub(crate) fn maybe_run_store_maintenance(store_path: &std::path::Path) {
    let Some(project_root) = store_path.parent() else {
        return;
    };
    if crate::standalone_implementer::host_status(project_root)
        .is_ok_and(|status| !status.over_capacity())
    {
        match store_memory_available(false) {
            Ok(true) => aida_core::git_ops::opportunistic_store_gc(store_path),
            Ok(false) => crate::store_sync::SYNC_EVENT_ROOT.with_borrow(|selected| {
                let Some((store, root)) = selected else {
                    return;
                };
                if store == store_path && root.canonicalize().ok() != store.canonicalize().ok() {
                    crate::events::emit_store_gc_low_memory(root);
                }
            }), // trace:TASK-3701 | ai:codex
            Err(_) => {}
        }
    }
}

// trace:BUG-2686 | ai:codex
fn store_repack_guard(project_root: &std::path::Path) -> Result<Option<std::fs::File>> {
    let Some(lock) = aida_core::git_ops::try_store_repack_lock()? else {
        eprintln!("Skipping store repack: another compaction holds the host lock");
        return Ok(None);
    };

    let capacity = crate::standalone_implementer::host_status(project_root)?;
    if capacity.over_capacity() {
        eprintln!("Skipping store repack: host is over its lane cap");
        return Ok(None);
    }
    Ok(store_memory_available(true)?.then_some(lock))
}

fn store_memory_available(report_skip: bool) -> Result<bool> {
    let floor_mib = match Environment::capture().var("AIDA_STORE_GC_MIN_AVAILABLE_MIB") {
        Ok(value) => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|value| (1..=u64::MAX / 1024).contains(value))
            .context("AIDA_STORE_GC_MIN_AVAILABLE_MIB must be a positive MiB count")?,
        Err(EnvLookupError::Missing) => 4096,
        Err(err) => return Err(err.into()),
    };
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    let available_kib =
        mem_available_kib(&meminfo).context("cannot read MemAvailable from /proc/meminfo")?;
    if available_kib < floor_mib * 1024 {
        if report_skip {
            eprintln!(
                "Skipping store repack: {} MiB available, below the {floor_mib} MiB floor",
                available_kib / 1024
            );
        }
        return Ok(false);
    }
    Ok(true)
}

fn mem_available_kib(meminfo: &str) -> Option<u64> {
    let field = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let mut fields = field.split_whitespace();
    let value = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB") && fields.next().is_none()).then_some(value)
}

// Path-explicit entry keeps the maintenance boundary testable without cwd changes.
// trace:TASK-1981 | ai:codex
pub(crate) fn store_compact_at(
    store_path: &std::path::Path,
    squash: bool,
    yes: bool,
) -> Result<()> {
    if squash {
        return store_compact_squash(store_path, yes);
    }
    let project_root = store_path.parent().context("store has no project root")?;
    let Some(_guard) = store_repack_guard(project_root)? else {
        return Ok(());
    };
    // ── Safe path: aggressive repack ──
    // Git serializes repacks itself; no AIDA writer lock during GC.
    // trace:TASK-1981 | ai:codex
    let (before, after) = {
        let before = aida_core::git_ops::count_objects(&store_path);
        if let Some(b) = before {
            println!(
                "{} {} packs, {} loose objects before compaction",
                "Store:".bold(),
                b.packs.to_string().cyan(),
                b.loose.to_string().cyan()
            );
        }
        println!("Running an aggressive repack (deep gc — this can take a moment)...");
        let res = aida_core::git_ops::gc_aggressive(&store_path)?;
        if !res.success {
            anyhow::bail!("git gc --aggressive failed: {}", res.stderr);
        }
        let after = aida_core::git_ops::count_objects(&store_path);
        (before, after)
    };
    match (before, after) {
        (Some(b), Some(a)) => println!(
            "{} {} -> {} packs, {} -> {} loose objects",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            b.packs,
            a.packs,
            b.loose,
            a.loose
        ),
        _ => println!(
            "{} aggressive repack complete",
            crate::glyph(crate::glyphs::Glyph::Check).green()
        ),
    }
    println!(
        "{}",
        "History is unchanged — `aida history` and the orphan log are intact.".dimmed()
    );
    Ok(())
}

/// The DESTRUCTIVE `--squash` path. Without `--yes` it prints exactly what it
/// would do and exits without touching the store. With `--yes` it records a
/// backup ref BEFORE any rewrite, collapses the orphan history to a single
/// snapshot commit, and prints (never runs) the coordinated force-push.
// trace:STORY-733 | ai:claude
fn store_compact_squash(store_path: &std::path::Path, yes: bool) -> Result<()> {
    let head = aida_core::git_ops::host_git_command(store_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let commit_count = aida_core::git_ops::host_git_command(store_path)
        .args(["rev-list", "--count", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "?".to_string());
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let backup_ref = format!("aida-store-pre-squash-{ts}");

    println!(
        "{}  {}",
        crate::glyph(crate::glyphs::Glyph::Warning).red().bold(),
        "DESTRUCTIVE: aida store compact --squash".red().bold()
    );
    println!();
    let bullet = crate::glyph(crate::glyphs::Glyph::Bullet);
    println!("This will REWRITE the orphan `aida-store` branch:");
    println!(
        "  {bullet} collapse {} commits into a single snapshot commit",
        commit_count.yellow()
    );
    println!(
        "  {bullet} record a backup branch {} pointing at the current tip {}",
        backup_ref.cyan(),
        head.as_deref()
            .map(short_sha)
            .unwrap_or_else(|| "(unknown)".to_string())
            .cyan()
    );
    println!("  {bullet} leave every YAML / the cache byte-identical (only history collapses)");
    println!();
    println!("{}", "Consequences:".bold());
    println!(
        "  {bullet} {} loses its full timeline — the pre-squash horizon survives ONLY",
        "aida history events".yellow()
    );
    println!("    at the backup branch; point history tooling there to inspect old events.");
    println!(
        "  {bullet} a coordinated {} is required; every other clone must re-sync",
        "force-push".yellow()
    );
    println!("    (`git fetch` + hard reset of their `.aida-store/`).");
    println!("  {bullet} this command NEVER pushes — you run the force-push after review.");
    println!();

    if !yes {
        println!(
            "{} no changes made. Re-run with {} to perform the rewrite.",
            "Plan only —".dimmed(),
            "--yes".cyan()
        );
        return Ok(());
    }

    // trace:TASK-1981 | ai:agy
    let outcome = aida_core::db::with_store_write_lock(store_path, || -> Result<_> {
        let locked_count = aida_core::git_ops::host_git_command(store_path)
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|| commit_count.clone());
        let message = format!(
            "snapshot: compacted aida-store @ {} (squashed {} commits; backup: {})",
            chrono::Local::now().format("%Y-%m-%d"),
            locked_count,
            backup_ref
        );
        let outcome =
            aida_core::git_ops::squash_orphan_to_snapshot(store_path, &message, &backup_ref)?;

        Ok(outcome)
    })?;
    // History rewriting is serialized above; Git's own GC locks protect the
    // potentially long repack after AIDA's writer lock has been released.
    // trace:TASK-1981 | ai:codex
    if let Some(project_root) = store_path.parent() {
        match store_repack_guard(project_root) {
            Ok(Some(_guard)) => {
                let _ = aida_core::git_ops::gc_aggressive(store_path);
            }
            Ok(None) => {}
            Err(err) => eprintln!("Skipping post-squash store repack: {err:#}"),
        }
    }

    println!(
        "{} squashed to snapshot {}",
        crate::glyph(crate::glyphs::Glyph::Check).green(),
        short_sha(&outcome.snapshot_sha).cyan()
    );
    println!("  backup branch: {}", outcome.backup_ref.cyan());
    println!("  pre-squash tip: {}", short_sha(&outcome.old_head).cyan());
    println!();
    println!("{}", "Next (manual — review first):".bold());
    println!(
        "  {}",
        "git -C .aida-store push --force-with-lease origin aida-store".cyan()
    );
    println!(
        "  {}",
        "Then every other clone must re-sync their .aida-store/ (fetch + hard reset).".dimmed()
    );
    println!(
        "  {}",
        format!(
            "Recovery if needed: git -C .aida-store reset --hard {}",
            outcome.backup_ref
        )
        .dimmed()
    );
    Ok(())
}

/// Print the alignment between this commit's paired store SHA (from the
/// `Aida-Store:` trailer) and the current orphan store HEAD. Reports
/// "aligned" when they match, "drift" with commit count otherwise.
// trace:EPIC-21 | ai:claude
fn store_status() -> Result<()> {
    let project_root = find_project_root()?;
    let store_path = project_root.join(".aida-store");

    // Current code HEAD. BUG-1992: store_cmd is a store-owning module, so
    // even its code-checkout reads use the hardened builder.
    // trace:TASK-1952 | trace:BUG-1992 | ai:claude
    let code_head = aida_core::git_ops::host_git_command(&project_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        });
    let code_head = match code_head {
        Some(s) if !s.is_empty() => s,
        _ => anyhow::bail!("not in a git repo or no commits yet"),
    };

    // Paired store SHA — read the Aida-Store trailer from HEAD's message.
    let head_msg = aida_core::git_ops::host_git_command(&project_root)
        .args(["log", "-1", "--format=%B"])
        .output()?;
    let head_msg = String::from_utf8_lossy(&head_msg.stdout).to_string();
    let trailers = aida_core::git_ops::host_git_command(&project_root)
        .args(["interpret-trailers", "--parse"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    {
        use std::io::Write;
        if let Some(mut stdin) = trailers.stdin.as_ref() {
            let _ = stdin.write_all(head_msg.as_bytes());
        }
    }
    let trailer_output = trailers.wait_with_output()?;
    let trailer_text = String::from_utf8_lossy(&trailer_output.stdout).to_string();
    let paired_store_sha = parse_paired_store_sha(&trailer_text);

    // Current orphan-store HEAD.
    let store_head: Option<String> = if store_path.exists() {
        aida_core::git_ops::host_git_command(&store_path)
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .and_then(|o| {
                if o.status.success() {
                    Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
                } else {
                    None
                }
            })
    } else {
        None
    };

    println!("{}", "Code ↔ store pairing".bold());
    println!("  code HEAD:        {}", short_sha(&code_head).cyan());
    match &paired_store_sha {
        Some(p) => println!("  paired store SHA: {}", short_sha(p).cyan()),
        None => {
            println!(
                "  paired store SHA: {} {}",
                "(none)".dimmed(),
                "— commit was made before the prepare-commit-msg hook was installed".dimmed()
            );
        }
    }
    match &store_head {
        Some(s) => println!("  current store:    {}", short_sha(s).cyan()),
        None => println!(
            "  current store:    {} (no .aida-store/)",
            "(missing)".yellow()
        ),
    }
    println!();

    match (paired_store_sha.as_deref(), store_head.as_deref()) {
        (Some(p), Some(c)) if p == c => {
            println!(
                "{} aligned — code commit was paired with the current store HEAD.",
                crate::glyph(crate::glyphs::Glyph::Check).green()
            );
        }
        (Some(p), Some(c)) => {
            // Compute the commit counts: how many commits is store HEAD
            // ahead of / behind the paired SHA.
            let drift = aida_core::git_ops::host_git_command(&store_path)
                .args([
                    "rev-list",
                    "--left-right",
                    "--count",
                    // trace:BUG-1622 | ai:claude
                    crate::git_arg_guard::END_OF_OPTIONS,
                    &format!("{}...{}", p, c),
                ])
                .output()
                .ok();
            let (behind, ahead) = match drift {
                Some(o) if o.status.success() => {
                    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    let parts: Vec<&str> = s.split_whitespace().collect();
                    let b: i32 = parts.first().and_then(|x| x.parse().ok()).unwrap_or(0);
                    let a: i32 = parts.get(1).and_then(|x| x.parse().ok()).unwrap_or(0);
                    (b, a)
                }
                _ => (-1, -1),
            };
            // The store legitimately advances ahead of the pin on every
            // normal spec write — that is the healthy state, not drift. Only
            // a genuine divergence (paired SHA not an ancestor of the current
            // store HEAD) is worth flagging. trace:BUG-584
            let is_ancestor = store_sha_is_ancestor(&store_path, p, c);
            if behind <= 0 && is_ancestor {
                // Fast-forward: store simply moved forward N commits.
                if ahead > 0 {
                    println!(
                        "{} store ahead — {} normal spec-write commit(s) since this code commit was paired (healthy: the store moves forward as you file specs).",
                        crate::glyph(crate::glyphs::Glyph::Check).green(),
                        ahead
                    );
                } else {
                    // Ancestor with zero ahead-count shouldn't happen (that's
                    // the aligned arm), but stay quiet-and-clean if it does.
                    println!(
                        "{} store ahead — code commit was paired with an ancestor of the current store HEAD (healthy).",
                        crate::glyph(crate::glyphs::Glyph::Check).green(),
                    );
                }
            } else if behind < 0 {
                println!(
                    "{} drift — store diverged since this commit was made (could not count commits, paired SHA may not exist locally).",
                    "·".yellow()
                );
                println!(
                    "  v2 will offer: {}",
                    "aida store checkout HEAD   # rewind .aida-store/ to the paired SHA".dimmed()
                );
            } else {
                println!(
                    "{} drift — store diverged from the paired SHA (possible store-side history rewrite).",
                    "·".yellow()
                );
                println!(
                    "  {} commit(s) on the paired SHA are not on the current store HEAD; {} commit(s) on the current store HEAD are not on the paired SHA.",
                    behind, ahead
                );
                println!(
                    "  v2 will offer: {}",
                    "aida store checkout HEAD   # rewind .aida-store/ to the paired SHA".dimmed()
                );
            }
        }
        (None, _) => {
            println!(
                "{} no Aida-Store trailer on this commit — install the hook with: {}",
                "·".dimmed(),
                "aida store install-hook".cyan()
            );
        }
        (Some(_), None) => {
            println!(
                "{} commit has a paired SHA but no .aida-store/ in the worktree to compare against.",
                "·".yellow()
            );
        }
    }
    Ok(())
}

/// Install the prepare-commit-msg hook from EMBEDDED_TEMPLATES into
/// `.git/hooks/prepare-commit-msg`. Idempotent.
// trace:EPIC-21 | ai:claude
fn store_install_hook(force: bool) -> Result<()> {
    let project_root = find_project_root()?;
    let hooks_dir = project_root.join(".git").join("hooks");
    if !hooks_dir.exists() {
        anyhow::bail!(
            "{} doesn't exist — is this a git repo?",
            hooks_dir.display()
        );
    }
    let target = hooks_dir.join("prepare-commit-msg");
    if target.exists() && !force {
        anyhow::bail!(
            "{} already exists — pass --force to overwrite, or inspect with `cat {}`",
            target.display(),
            target.display()
        );
    }

    let body = aida_core::templates::EMBEDDED_TEMPLATES
        .get("hooks/aida-store-pair.sh")
        .copied()
        .ok_or_else(|| anyhow::anyhow!("aida-store-pair.sh missing from embedded templates"))?;

    std::fs::write(&target, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&target)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&target, perms)?;
    }

    println!(
        "{} installed prepare-commit-msg hook at {}",
        crate::glyph(crate::glyphs::Glyph::Check).green().bold(),
        target.display().to_string().cyan()
    );
    println!();
    println!("Every future code commit will get an `Aida-Store: <sha>` trailer pinning the");
    println!(
        "orphan-store HEAD at commit time. Inspect alignment with: {}",
        "aida store status".cyan()
    );
    Ok(())
}

/// The `Aida-Store:` trailer's store SHA, when it is a commit ID. The
/// trailer is free text in a commit message, so anything else is treated as
/// no trailer rather than handed to git.
// trace:BUG-1622 | ai:claude
pub(crate) fn parse_paired_store_sha(trailer_text: &str) -> Option<String> {
    trailer_text
        .lines()
        .find_map(|l| l.strip_prefix("Aida-Store:").map(|s| s.trim().to_string()))
        .filter(|s| crate::git_arg_guard::is_hex_sha(s))
}

/// Inspect and align the orphan-store SHA against code commits.
/// Pairs with the prepare-commit-msg hook (`aida-store-pair.sh`)
/// that pins the store SHA into every code commit's trailer via an
/// `Aida-Store: <sha>` line.
// trace:EPIC-21 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "store")]
pub(crate) struct StoreArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::StoreCommand,
}

// Store commands inspect git state, no AIDA storage needed.
// trace:EPIC-21 | ai:claude
fn run_store(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> anyhow::Result<()> {
    let args = <StoreArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let store_cmd = &args.inner;
    return self::handle_store_command(store_cmd);
}

// trace:STORY-1728 | ai:claude
pub(crate) static STORE: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "store",
    help_after: "doctor",
    command: <StoreArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run_store),
};

#[cfg(test)]
#[path = "tests/task_1981_compact_tests.rs"]
mod task_1981_compact_tests;
