//! `aida review` — drive human review of a held spec.
// trace:STORY-1728 | ai:claude

use anyhow::Result;

// trace:STORY-1728 | ai:claude
#[path = "review_cmd_args.rs"]
pub(crate) mod review_cmd_args;
pub(crate) use review_cmd_args::*;

/// Review changes with an AI agent. Start with `aida review prepare`.
///
/// `aida review <SPEC>` is the human-review counterpart to `aida queue
/// work`: it locates the spec's review surface (an open draft PR, else
/// the branch + commits, else "built locally, never pushed"), runs a
/// reviewer over the diff against the spec's `## Acceptance` criteria,
/// then presents the verdict and lets you decide — approve, request
/// changes, open the diff, or defer. It never auto-merges.
///
/// The `prompt` / `assemble` subcommands are the review-prompt helpers.
// trace:TASK-3590 | ai:codex
// trace:STORY-67 | ai:claude
// trace:STORY-553 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "review")]
pub(crate) struct ReviewArgs {
    /// Spec to review (a story, task, or bug id). Resolves its review surface,
    /// runs a reviewer over the diff, and prompts you to decide. Omit
    /// when using a `prompt` / `assemble` subcommand.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-015 | ai:claude
    #[clap(value_parser = crate::spec_arg::spec_id)]
    pub spec: Option<String>,

    /// Skip the reviewer-agent analysis: just locate + report the
    /// review surface and the recommended next command. Useful in
    /// non-interactive contexts or when you only want the diff pointer.
    #[clap(long)]
    pub no_agent: bool,

    /// Skip the stale-base warning. By default, when the spec's PR is
    /// behind its base branch, the review prints a warning naming the
    /// gap and the rebase command (the review still proceeds either
    /// way). Pass this flag when a deliberately stale review is
    /// intended — same opt-out the reviewer-role pickup honors.
    // trace:BUG-510 | ai:claude — plain `//` keeps the marker out of `--help`.
    #[clap(long)]
    pub allow_stale_base: bool,

    /// Explicit base branch to target when AC-5 offers to open a
    /// change from a branch with no open PR/MR. Always wins over any
    /// base saved from a previous offer (`.aida/mr-recovery/<spec>.json`)
    /// — use this to correct a stuck recovery, e.g. when a GitLab
    /// project's default branch became the feature branch itself
    /// because remote `main` was never pushed.
    // trace:BUG-1610 | ai:claude
    #[clap(long, value_name = "BRANCH")]
    pub target_branch: Option<String>,

    /// Apply recorded approvals whose FAST runs have finished.
    #[arg(long, hide = true, exclusive = true)]
    promote_approved_heads: bool,

    #[clap(subcommand)]
    pub cmd: Option<crate::cli::ReviewCommand>,
}

fn run_review(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    use crate::handle_review_spec;
    use aida_core::Storage;
    let args = <ReviewArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    if args.promote_approved_heads {
        anyhow::ensure!(
            args.cmd.is_none(),
            "promotion cannot be combined with a review command"
        );
        // One line per approved PR on stdout; every failure, including a
        // missing project root, on stderr. trace:BUG-2764 | ai:claude
        let root = crate::find_project_root().inspect_err(|error| {
            eprintln!("promotion pass failed: {error:#}");
        })?;
        crate::review_watch::promote_approved_heads(
            &root,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        )?;
        return Ok(crate::cmdkit::Flow::Return);
    }
    match &ctx.store {
        // A reviewer's draft validation reads only the launch
        // directory it is given: it runs before project discovery, so it
        // works from any directory, inside a project or not.
        // trace:BUG-2707 | ai:claude
        None => match &args.cmd {
            Some(crate::ReviewCommand::SubmitDraft { launch_dir }) => {
                crate::review_draft::handle_submit_draft(launch_dir)?;
                Ok(crate::cmdkit::Flow::Return)
            }
            // Standalone Git repositories without `.aida-store` (`aida init` not run yet)
            // can still run `aida review prepare` directly; when a store exists,
            // fall through to `StoreCtx::Git` / `StoreCtx::Legacy` so linked specs resolve.
            // trace:STORY-3120 | ai:antigravity
            Some(crate::ReviewCommand::Prepare(prepare_args)) => {
                let root = crate::find_project_root()?;
                let has_store = std::fs::symlink_metadata(root.join(".aida-store")).is_ok()
                    || root.join("requirements.db").is_file()
                    || root.join("requirements.yaml").is_file();
                if !has_store {
                    let storage = Storage::new(root.join(".aida-store"));
                    crate::review_prepare::handle_review_prepare(prepare_args, &storage)?;
                    return Ok(crate::cmdkit::Flow::Return);
                }
                Ok(crate::cmdkit::Flow::Continue)
            }
            // Standalone Git repositories without `.aida-store` can also run
            // `aida review propose-fixes`, `aida review ui`, `aida review waivers`, and `aida review sync` directly.
            // trace:STORY-3120 | ai:antigravity
            Some(crate::ReviewCommand::ProposeFixes(propose_args)) => {
                crate::review_prepare::handle_review_propose_fixes(propose_args)?;
                Ok(crate::cmdkit::Flow::Return)
            }
            Some(crate::ReviewCommand::Ui(ui_args)) => {
                crate::review_ui::handle_review_ui(ui_args)?;
                Ok(crate::cmdkit::Flow::Return)
            }
            Some(crate::ReviewCommand::Waivers(waiver_args)) => {
                crate::review_prepare::handle_review_waivers(waiver_args)?;
                Ok(crate::cmdkit::Flow::Return)
            }
            Some(crate::ReviewCommand::Comments(args)) => {
                crate::review_comments::handle(args, std::io::stdout().lock())?;
                Ok(crate::cmdkit::Flow::Return)
            }
            Some(crate::ReviewCommand::Sync(sync_args)) => {
                crate::review_hub::handle_review_sync(sync_args)?;
                Ok(crate::cmdkit::Flow::Return)
            }
            _ => Ok(crate::cmdkit::Flow::Continue),
        },
        Some(crate::cmdkit::StoreCtx::Distributed { .. }) => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Git {
            store_path,
            backend,
        }) => {
            use crate::git_backend_cmd::*;
            let (store_path, backend) = (*store_path, *backend);
            match &args {
                ReviewArgs {
                    spec,
                    no_agent,
                    allow_stale_base,
                    target_branch,
                    cmd,
                    ..
                } => {
                    // trace:STORY-553 | ai:claude — `aida review <SPEC>` drives a
                    // human-decision review of a held spec (the dual of `aida queue
                    // work`). The `prompt` / `assemble` subcommands stay the
                    // review-prompt helpers, read via the same Storage façade.
                    match (spec, cmd) {
                        (Some(spec_id), _) => {
                            handle_review_spec(
                                backend,
                                store_path,
                                spec_id,
                                *no_agent,
                                *allow_stale_base,
                                target_branch.as_deref(),
                            )?;
                        }
                        (None, Some(review_cmd)) => {
                            let storage = Storage::new(store_path);
                            handle_review_command(review_cmd, &storage)?;
                        }
                        (None, None) => {
                            anyhow::bail!("pass a spec id (`aida review <SPEC>`) or a subcommand (`prompt` / `assemble`)");
                        }
                    }
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Legacy {
            storage,
            requirements_path,
        }) => {
            let (storage, requirements_path) = (*storage, *requirements_path);
            match &args {
                ReviewArgs {
                    spec,
                    no_agent,
                    allow_stale_base,
                    target_branch,
                    cmd,
                    ..
                } => {
                    // trace:STORY-553 | ai:claude — `aida review <SPEC>` drives the
                    // human-decision review; `prompt` / `assemble` stay the helper
                    // subcommands. The legacy (SQLite) path supports the prompt
                    // helpers only; the spec-review verb needs the git-canonical
                    // backend's surface resolution, so guide the user there.
                    match (spec, cmd) {
                        (Some(_), _) => anyhow::bail!(
                            "`aida review <SPEC>` requires the default git-canonical \
                         backend; the deprecated --centralized SQLite mode does \
                         not support it."
                        ),
                        (None, Some(review_cmd)) => handle_review_command(review_cmd, &storage)?,
                        (None, None) => {
                            let _ = (no_agent, allow_stale_base, target_branch);
                            anyhow::bail!("pass a spec id (`aida review <SPEC>`) or a subcommand (`prompt` / `assemble`)");
                        }
                    }
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static REVIEW: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "review",
    help_after: "trace",
    command: <ReviewArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_review),
};
// trace:STORY-1728 | ai:claude
pub(crate) fn handle_review_command(
    cmd: &crate::ReviewCommand,
    storage: &crate::Storage,
) -> anyhow::Result<()> {
    use crate::{
        cli, find_project_root, generate_review_prompt, handle_review_claim, handle_review_classes,
        handle_review_list, handle_review_normalize_shas, handle_review_record,
        handle_review_stranded, handle_review_verdict_show, mass_change, rules_sync, ReviewCommand,
    };
    match cmd {
        ReviewCommand::Authorship { pr, specs } => {
            crate::gate::review_publication::publish_checkout_authorship(
                &std::env::current_dir()?,
                *pr,
                specs,
            )
        }
        ReviewCommand::Publish {
            pr,
            specs,
            blocking_findings,
        } => crate::gate::review_publication::publish_local(*pr, specs, blocking_findings),
        ReviewCommand::Nodes { command } => crate::gate::review_publication::nodes(command),
        // trace:TASK-1993 | ai:codex
        ReviewCommand::Watch(args) => crate::review_watch::run(args),
        ReviewCommand::Prompt {
            specs,
            pr,
            forge,
            write,
        } => generate_review_prompt(
            storage,
            specs.as_deref(),
            *pr,
            forge.as_deref(),
            write.as_deref(),
        ),
        ReviewCommand::Assemble { output } => {
            let project_root = find_project_root()?;
            let out_path = rules_sync::assemble_review_md(&project_root, output.as_deref())?;
            println!(
                "{} Assembled root REVIEW.md at {}",
                crate::glyph(crate::glyphs::Glyph::Check),
                out_path.display()
            );
            Ok(())
        }
        // trace:STORY-3076 | ai:antigravity
        ReviewCommand::Prepare(args) => crate::review_prepare::handle_review_prepare(args, storage),
        // trace:STORY-3120 | ai:antigravity
        ReviewCommand::ProposeFixes(args) => {
            crate::review_prepare::handle_review_propose_fixes(args)
        }
        // trace:STORY-3120 | ai:antigravity
        ReviewCommand::Ui(args) => crate::review_ui::handle_review_ui(args),
        // trace:STORY-3120 | ai:antigravity
        ReviewCommand::Waivers(args) => crate::review_prepare::handle_review_waivers(args),
        ReviewCommand::Comments(args) => {
            crate::review_comments::handle(args, std::io::stdout().lock())
        }
        // trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
        ReviewCommand::Sync(args) => crate::review_hub::handle_review_sync(args),
        // trace:BUG-775 | ai:claude
        ReviewCommand::Record {
            no_carry,
            needs,
            spec,
            verdict,
            sha,
            branch,
            summary,
            finding,
            finding_class,
            pr,
        } => handle_review_record(
            spec,
            verdict,
            sha.as_deref(),
            branch.as_deref(),
            summary.as_deref(),
            finding,
            finding_class,
            *pr,
            *no_carry,
            needs,
        ),
        // trace:STORY-1417 | ai:claude
        ReviewCommand::Classes { since, json } => handle_review_classes(since.as_deref(), *json),
        // trace:STORY-1405 | ai:claude
        ReviewCommand::Claim {
            pr,
            sha,
            spec,
            ttl_mins,
            release,
        } => handle_review_claim(*pr, sha.as_deref(), spec.as_deref(), *ttl_mins, *release),
        // trace:BUG-775 | ai:claude
        ReviewCommand::Verdict { spec, json } => handle_review_verdict_show(spec, *json),
        ReviewCommand::List { json } => handle_review_list(*json),
        // trace:BUG-2707 | ai:claude
        ReviewCommand::SubmitDraft { launch_dir } => {
            crate::review_draft::handle_submit_draft(launch_dir)
        }
        // trace:BUG-1516 | ai:claude
        ReviewCommand::NormalizeShas { dry_run } => handle_review_normalize_shas(*dry_run),
        // trace:TASK-1307 | ai:claude
        // trace:TASK-1423 | ai:claude
        ReviewCommand::Stranded { json, fix, age } => handle_review_stranded(*json, *fix, *age),
        // trace:STORY-1415 | ai:claude
        ReviewCommand::Mode { mode } => match mode {
            cli::ReviewModeCommand::MassChange { action, days, json } => {
                mass_change::handle_mass_change_command(action.as_str(), *days, *json)
            }
        },
        // trace:STORY-2913 | ai:claude
        ReviewCommand::BlockingTiers { action } => match action {
            BlockingTiersCommand::Show { json } => crate::review_blocking::handle_show(*json),
            BlockingTiersCommand::Set { classes } => crate::review_blocking::handle_set(classes),
        },
    }
}
