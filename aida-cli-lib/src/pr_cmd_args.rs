//! `aida pr_cmd` clap types, owned by `pr_cmd.rs` and re-exported from
//! `cli.rs`. trace:STORY-1728 | ai:claude

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Pull-request side-effects for the moment a change opens. Mirrors what
/// `aida session end` does as a backup, but fires while context is
/// freshest (right after the PR or MR is created).
// trace:STORY-90 trace:TASK-2251 | ai:claude
#[derive(Subcommand, Debug)]
pub enum PrCommand {
    /// Operator-only emergency squash merge with verified protection restoration.
    // trace:STORY-2732 | ai:codex
    EmergencyLand(crate::pr_emergency_land::EmergencyLandArgs),
    /// Derive PR states, next actions and owners without performing actions.
    // trace:STORY-2688 | ai:codex
    State(crate::pr_state::StateArgs),
    /// Ask the operator's command deputy to train one open PR.
    // trace:STORY-3512 | ai:claude
    TrainRequest(crate::pr_train_request::TrainRequestArgs),
    // trace:BUG-2535 | ai:codex
    /// Internal: bounded post-merge reap and prune phase.
    #[clap(hide = true)]
    PostShipSweep,
    // Sequential post-merge worker, launched only after releasing the merge lease.
    // trace:BUG-2384 | ai:codex
    /// Internal: the post-merge cleanup worker `aida pr ship` launches
    #[clap(hide = true)]
    PostShipCleanup {
        /// PR whose EndLease outcome the worker records in the ship ledger.
        // trace:BUG-2384 | ai:claude
        #[clap(long)]
        pr: Option<u64>,
        /// Lease of the shipped branch to end before the sweep.
        #[clap(long)]
        lease: Option<String>,
        /// Lock file of the ship's (already released) merge lease.
        #[clap(long)]
        merge_lock: Option<PathBuf>,
        /// Also reap exited sessions and prune merged agent worktrees.
        #[clap(long)]
        sweep: bool,
    },
    /// File the reviewer story for the change (PR/MR) open on the current
    /// branch and queue it to the `reviewer` role. Idempotent: when a
    /// `Review PR-<n>:` / `Review MR-<n>:` story already exists for it, reuses
    /// that story, queues it again, and adds any links an interrupted run
    /// left out.
    /// Detects the change through the configured Forge — GitHub via `gh`
    /// (looks up the branch's open PR), GitLab via `glab` (looks up the
    /// branch's open MR) — so that provider's CLI must be on PATH and
    /// authenticated.
    ///
    /// Intended trigger: right after the change opens, while the agent has
    /// the branch, commit range and spec list at hand. The auto-queue logic
    /// does its own forge detection, so the call is self-contained.
    ///
    /// `aida session end` also fires this as a backup, so a change opened
    /// without it (a raw `gh pr create` / `glab mr create`, or
    /// `aida ship --no-merge`) still ends up routed to the reviewer. The
    /// idempotency guard means both firing is fine.
    // trace:STORY-90 trace:BUG-1609 trace:TASK-2251 | ai:claude
    AutoQueueReview {
        /// Branch to look up the PR for. Defaults to the current
        /// branch via `git branch --show-current`.
        #[clap(long, value_name = "BRANCH")]
        branch: Option<String>,
    },

    /// Start the independent review pipeline for an open PR/MR. Runs exactly
    /// `aida queue work <PR-N|MR-N> --auto-complete`: a separate reviewer
    /// session reviews the change, rework goes back to the implementer, and
    /// the pipeline continues through merge only where merge is already
    /// authorized. Ownership, leases, merge holds and supervised/draft
    /// restrictions apply as they do for `queue work`; this command grants
    /// no extra authority.
    ///
    /// A bare number resolves through the project's configured forge: `PR-N`
    /// on GitHub, `MR-N` on GitLab. Pass `PR-N` or `MR-N` to name the forge
    /// explicitly.
    ///
    /// Compare: `aida ship --no-merge` finishes implementation and opens the
    /// PR/MR; `aida pr review` gets it independently reviewed; `aida pr ship`
    /// lands work that is already approved.
    // trace:TASK-1715 | ai:claude
    Review {
        /// The change to review: `N`, `PR-N` or `MR-N`.
        #[clap(value_name = "N|PR-N|MR-N")]
        id: String,
    },

    /// List every open PR/MR with its spec ID (when one can be found),
    /// CI state and rebase status.
    #[clap(visible_alias = "mr")]
    List {
        /// Emit the list as a JSON array.
        #[clap(long)]
        json: bool,
        /// Only show PRs that map to a spec ID; hide the unmapped ones.
        // trace:BUG-1927 | ai:claude
        #[clap(long)]
        mapped_only: bool,
    },

    /// Rebase a PR onto its base in a temporary worktree, then
    /// force-push-with-lease the rebased branch. Collapses the standard
    /// 6-command "rebase a PR before review" recipe into one call.
    ///
    /// Default mode aborts cleanly on conflicts (cleans up the temp
    /// worktree, prints the manual recipe, exits non-zero). `--check`
    /// reports stale-base + overlap + conflict-prediction without
    /// modifying anything. `--interactive` drops into the temp worktree
    /// on conflict so you can resolve + continue, then AIDA finishes the
    /// push. Cross-fork PRs are refused (force-push to a fork is the
    /// contributor's job).
    ///
    /// Force-push always uses `--force-with-lease`. The smoke check
    /// (default `cargo build --release` for Rust projects) is
    /// configurable via `.aida/config.toml` `[pr-rebase] smoke_check`.
    // trace:TASK-308 | ai:claude
    Rebase {
        /// PR number to rebase.
        #[clap(value_name = "N")]
        n: u64,

        /// Report-only: don't modify anything. Prints stale-base,
        /// overlapping files, and a best-effort conflict prediction.
        #[clap(long)]
        check: bool,

        /// On conflict, leave the temp worktree in place and prompt you
        /// to resolve + `git rebase --continue`, then finish the push.
        #[clap(long, conflicts_with = "check")]
        interactive: bool,

        /// Skip the post-rebase build smoke check.
        #[clap(long)]
        no_smoke: bool,

        /// Rebase onto this explicit base ref instead of the PR's
        /// declared base. Useful for PRs against non-main branches.
        #[clap(long, value_name = "REF")]
        base: Option<String>,

        /// Stack-aware rebase: replay only the commits AFTER this SHA
        /// (the recorded fork-point of the branch this PR was stacked
        /// on), via `git rebase --onto <base> <SHA>`. Use when the
        /// stacked parent was squash-merged and its branch deleted — a
        /// plain rebase would re-apply the parent's pre-squash commits.
        /// Refused when SHA is not an ancestor of the PR head (a stale
        /// stack record).
        // trace:TASK-1080 | ai:claude
        #[clap(long, value_name = "SHA", conflicts_with = "check")]
        onto_parent: Option<String>,
    },

    /// Ship a PR: create-if-needed → watch CI → squash-merge → pull →
    /// worktree-aware cleanup. The direct-publish counterpart to
    /// `aida pr review N` / `aida queue work PR-N --auto-complete` (which
    /// drive the full reviewer pipeline) — use this for already-approved work where
    /// no orchestrator review phase is needed (docs PRs, master-signed
    /// architecture work, recovery merges).
    ///
    /// With no `<N>`, the command targets the current branch's open PR
    /// — creating one via `gh pr create` (deriving title/body from the
    /// latest commit) if none exists. `aida pull` runs from the main
    /// worktree even when invoked from a sibling worktree, and the
    /// merge step detects branches checked out in sibling worktrees
    /// before deciding whether `--delete-branch` is safe — both
    /// papercuts surfaced by the 2026-05-22 stopgap-shell experience.
    ///
    /// Composes with the transient-retry layer for the `gh` calls
    /// (sub-second network blips no longer abort the flow).
    // trace:TASK-458 | ai:claude
    // trace:BUG-286 | ai:claude
    // trace:TASK-487 | ai:claude
    #[clap(
        after_help = "Exit codes: 0 merged (or already merged; dry-run previews); 1 other error; 20 CI red; 21 ownership/CI wait timed out; 22 needs rebase/not mergeable; 23 needs review/approval at head; 24 stale CI definition; 25 merge-hold present."
    )]
    Ship {
        /// PR number to ship. When omitted, the command resolves the
        /// PR open on the current branch (or creates one if none
        /// exists).
        #[clap(value_name = "N")]
        n: Option<u64>,

        /// Skip the post-merge `aida pull`. Useful when shipping
        /// from inside a composition that pulls separately.
        #[clap(long)]
        no_pull: bool,

        /// Skip the post-merge worktree cleanup: the `aida session end`
        /// step, the reap of exited sessions, and the merged agent
        /// worktree pruning. The pruning stops at a 60s budget (checked
        /// between worktrees) and leaves the rest to `aida doctor`; the
        /// reap is not bounded. Useful when you want to inspect the
        /// post-merge state before the worktree disappears, or when the
        /// ship must not wait on cleanup.
        #[clap(long)]
        no_cleanup: bool,

        /// Print the resolved sequence without executing any of it.
        #[clap(long)]
        dry_run: bool,

        /// Bound drive ownership plus CI registration/settlement wait in seconds.
        /// Bare --wait uses 300 seconds; omitted leaves CI unbounded and refuses
        /// drive-owned PRs immediately. Drive seats always refuse immediately.
        /// Exit codes: 20 CI red, 21 CI timeout, 22 not mergeable, 23 review,
        /// 24 stale CI definition, 25 merge hold (0 merged/already merged).
        // trace:TASK-1602 trace:TASK-1606 | ai:codex
        #[clap(long, value_name = "SECS", num_args = 0..=1, default_missing_value = "300")]
        wait: Option<u64>,

        /// Delete the merged branch even when branches/PRs are stacked on
        /// it. Without this, ship keeps the branch alive when it detects
        /// stacked children, so deleting it can't auto-close their PRs;
        /// pass this to orphan the children deliberately.
        // trace:BUG-434 | ai:claude — plain `//` keeps the marker out of `--help`.
        #[clap(long)]
        force_delete_branch: bool,

        /// Merge a PR whose base is not the default branch. Without this,
        /// ship refuses such a PR: a stacked PR whose parent already merged
        /// would land on the parent's branch instead of the default.
        // trace:BUG-B6B1278890774EF993D2EBC327862470-042 | ai:claude
        #[clap(long)]
        allow_stacked_base: bool,

        /// Implementer's self-assessed actual complexity at ship time:
        /// `low` / `med` / `high`. Captured to
        /// `.aida/complexity-calibration/<SPEC>.yaml` alongside the
        /// punt count from `.aida/punts.jsonl` — feeds the three-way
        /// calibration view (`aida autonomy calibration mismatches`).
        /// Best-effort, not graded: estimate is a substrate-knowledge
        /// signal, never an approval criterion. Absent ⇒ ship slot
        /// records only the punt count.
        // trace:STORY-439 | ai:claude — plain `//` keeps the marker out of `--help`.
        #[clap(long, value_enum, value_name = "LEVEL")]
        complexity: Option<crate::complexity_calibration::ComplexityLevel>,

        /// Implementer's actual effort spent: 15m, 1h, 4h, 1d, or 1w.
        /// Captured to `.aida/effort-calibration/<SPEC>.yaml` as the
        /// ship/implementation touchpoint. `1d` is 8 work-hours; `1w`
        /// is 40 work-hours.
        // trace:STORY-451 | ai:codex
        #[clap(long, value_enum, value_name = "BUCKET")]
        effort: Option<crate::effort_calibration::EffortBucket>,

        /// Bypass the client-side trailer spec-ID check (Guard 1). Ship even
        /// when a commit's `(SPEC-ID)` trailer does not resolve to a live
        /// spec. Use only when you know the trailer is intentional (e.g. a
        /// cross-repo id the local store can't see).
        // trace:STORY-469 | ai:claude — plain `//` keeps the marker out of `--help`.
        #[clap(long)]
        no_trailer_check: bool,

        /// Retired: ship now refuses any PR whose head is behind its base
        /// branch, CI-definition change or not, and this flag does not
        /// override that. On GitHub, use `aida pr train N`. Otherwise merge
        /// the base into the branch, wait for green, and ship again.
        // trace:BUG-1468 trace:STORY-1690 | ai:claude — plain `//` keeps the marker out of `--help`.
        #[clap(long)]
        override_stale_check: bool,

        /// Ship even when the PR's newest recorded approval does not cover
        /// its current head — the head moved past the approved commit, the
        /// approval names no commit, or the head could not be read. Without
        /// this, ship refuses: re-review the current head instead.
        // trace:TASK-1448 | ai:claude — plain `//` keeps the marker out of `--help`.
        #[clap(long)]
        override_stale_approval: bool,

        /// Ship this PR as a non-completing slice: write no completing
        /// `(SPEC-ID)` trailer into the squash subject from any source
        /// (title trailer or branch name), so the merge completes no spec.
        /// Use for one PR of a multi-PR spec. A PR body line reading
        /// `aida: no-complete` or `Non-completing slice` has the same
        /// effect; and the branch-name fallback is skipped on its own when
        /// the spec carries `closure:pending` or has open slice children.
        // trace:BUG-1919 | ai:claude — plain `//` keeps the marker out of `--help`.
        #[clap(long)]
        no_complete: bool,

        /// Rebase-merge the PR (`gh pr merge --rebase --match-head-commit <SHA>`)
        /// instead of squash-merging, preserving each slice commit on the base
        /// branch. Runs the same approval, authority, CI, and merge-hold gates
        /// as squash. Rebase merges produce no squash subject and complete no
        /// spec unless `--final-slice` is also passed.
        // trace:STORY-1663 | ai:antigravity
        #[clap(long)]
        rebase: bool,

        /// Explicit merge method (`squash` or `rebase`). Equivalent to `--rebase`
        /// when set to `rebase`.
        // trace:STORY-1663 | ai:antigravity
        #[clap(long, value_enum, value_name = "METHOD", conflicts_with = "rebase")]
        merge_method: Option<crate::pr_ship::ShipMergeMethod>,

        /// Complete the PR's resolved spec(s) after a `--rebase` merge lands.
        /// Without this flag, a rebase merge treats the PR as a non-completing
        /// slice and leaves the owning spec's status unchanged.
        // trace:STORY-1663 | ai:antigravity
        #[clap(long, visible_alias = "complete-spec", conflicts_with = "no_complete")]
        final_slice: bool,
    },

    /// Land a batch of approved PRs together through a merge train, so two
    /// PRs that are each green cannot break main together.
    ///
    /// Each PR must pass the same gates `aida pr ship` applies before a
    /// merge: open, not a draft, on the default branch, no merge hold, an
    /// approval recorded at its head (or carried over a clean merge from
    /// main), a clear verdict corpus, no live drive owning it, and no spec
    /// tagged `review:draft-only`. A spec whose execution mode needs
    /// supervision merges only for a human at a terminal who named that PR,
    /// or under an active mandate (always for one found by --all-ready).
    /// Drafts are refused with a reason, since CI does not run Build on
    /// them. The merge train supports GitHub only.
    ///
    /// The train is main plus one squash commit per PR, each written with
    /// the subject `aida pr ship` would use and checked to carry exactly the
    /// PR's approved diff (by patch-id). A PR that conflicts, or whose diff
    /// changes once stacked, is left out with its reason. The train is
    /// opened as a `train/*` PR so the normal CI runs on exactly what main
    /// will receive. When it is green and main has not moved, it is
    /// rebase-merged pinned to its head, and each member PR is closed with a
    /// pointer to its commit on main. When a test fails, it is not rerun: it
    /// is split in halves (two at a time) until each bad PR is isolated and
    /// left out with a comment. Only a train whose CI was cancelled before it
    /// gave a test result is rerun, once.
    ///
    /// On a repository whose CI is tiered, a PR rides only when its exact
    /// head already has a green full-tier CI run; recording an approval
    /// starts that run. `--skip-full-check` admits a PR without one.
    ///
    /// `--dry-run` gates and builds the train and prints the plan without
    /// pushing anything; add `--local-ci <CMD>` to simulate the whole run
    /// with a local command as CI, against a checkout of each train tip.
    ///
    /// `--check N...` (or `--check --all-open`) only answers whether each PR
    /// would ride a train right now: one line per PR with yes or no, and for
    /// a no the first gate that stops it and what clears it. It runs the
    /// same gates and changes nothing: no label, hold or journal is written.
    /// It exits 0 only when every PR is eligible.
    // trace:STORY-1690 | ai:claude
    ///
    /// `--status` says what the train is doing right now and changes
    /// nothing: the train PR, each member with its head, the step and the
    /// time spent in it, a CI summary, and the PID driving it. It exits 0
    /// while a live process drives the train, 40 when there is no train,
    /// and 41 when a journal remains but nothing drives it.
    #[clap(group(ArgGroup::new("train_members").required(true).args(["prs", "all_ready", "abandon", "status", "all_open", "sweep"])))]
    #[clap(group(ArgGroup::new("train_report").multiple(true).args(["status", "check"])))]
    Train {
        /// Show what the train is doing now; read-only.
        // trace:STORY-2823 | ai:claude
        #[clap(long, conflicts_with_all = ["prs", "all_ready", "abandon", "dry_run", "local_ci", "no_pull", "check", "all_open"])]
        status: bool,
        /// With --status or --check: print the report as JSON.
        // trace:STORY-2823 | ai:claude
        #[clap(long, requires = "train_report")]
        json: bool,
        /// Discard a local journal by filename; leave forge PRs and branches unchanged.
        // trace:BUG-2547 | ai:codex
        #[clap(long, value_name = "JOURNAL", conflicts_with_all = ["prs", "all_ready", "dry_run", "local_ci", "no_pull", "check"])]
        abandon: Option<String>,
        /// Retire local journals whose members have all landed or closed;
        /// with --dry-run, only list them.
        // trace:BUG-2789 | ai:claude
        #[clap(long, conflicts_with_all = ["prs", "all_ready", "abandon", "status", "local_ci", "no_pull", "check", "all_open"])]
        sweep: bool,
        /// PR numbers in landing order, or hold N / release N for auto-train admission.
        // trace:TASK-4027 | ai:codex
        #[clap(value_name = "N")]
        prs: Vec<String>,

        /// Train every open PR on the default branch that passes the gates,
        /// oldest first.
        #[clap(long, conflicts_with = "prs")]
        all_ready: bool,

        /// Gate and build the train and print the plan; push nothing.
        #[clap(long)]
        dry_run: bool,

        /// With --dry-run: run CMD in a checkout of each train tip as the
        /// CI, and simulate the full land / bisect run locally.
        #[clap(long, value_name = "CMD", requires = "dry_run")]
        local_ci: Option<String>,

        /// At most this many PRs per train. With --all-ready the rest wait
        /// for the next train; naming more PRs than this is refused.
        #[clap(long, value_name = "N", default_value_t = 10)]
        max: usize,

        /// Skip the `aida pull` after a train lands.
        #[clap(long)]
        no_pull: bool,

        /// Report whether each PR would ride a train right now, and why
        /// not; build and land nothing.
        // trace:STORY-2824 | ai:claude
        #[clap(long, conflicts_with_all = ["all_ready", "dry_run", "local_ci", "no_pull"])]
        check: bool,

        /// With --check: every open PR on the default branch.
        // trace:STORY-2824 | ai:claude
        #[clap(long, requires = "check", conflicts_with = "prs")]
        all_open: bool,

        /// With --check, discovery and member checks share this budget.
        /// Unfinished PR checks are reported as not checked
        // trace:STORY-2824 | ai:claude
        #[clap(long, value_name = "SECS", default_value_t = 45, requires = "check")]
        timeout: u64,
        /// Admit PRs whose head has no green full-tier CI run. Each
        /// admission is written to the activity log.
        // trace:STORY-2809 | ai:claude
        #[clap(long, conflicts_with = "abandon")]
        skip_full_check: bool,
        /// Train the one named PR only while its head is this full commit
        /// SHA; refuse if the head is or becomes anything else.
        // trace:BUG-2952 | ai:claude
        #[clap(long, value_name = "SHA", value_parser = parse_full_sha, requires = "prs",
            conflicts_with_all = ["all_ready", "check", "status", "abandon", "sweep", "all_open"])]
        expect_head: Option<String>,
    },

    /// Ship several PRs that need a human merge, one at a time, in order.
    ///
    /// For each PR, in the order given, it refreshes the branch from main only
    /// when the PR is behind or its green predates a CI-definition change,
    /// waits for CI on that exact head, waits for an independent approval
    /// recorded at that head (it queues the PR for review but never records
    /// a verdict), then
    /// asks you to type the PR number before shipping it with every
    /// `aida pr ship` gate in force. A merge-hold on a confirmed PR is
    /// cleared only when you also type `clear`.
    ///
    /// Any failure stops the batch without shipping: red or missing CI, a
    /// conflict, no approval in time, a refused gate, or an unconfirmed
    /// prompt. Re-run the same command to continue; merged PRs are skipped.
    /// Runs only for a human at an interactive terminal, on GitHub.
    // trace:STORY-1887 | ai:claude
    ShipBatch {
        /// PR numbers, shipped in exactly this order (at most 20, no repeats).
        #[clap(required = true, value_name = "PR")]
        prs: Vec<u64>,
        /// How long to wait for an approval at each PR's head, e.g. `45m`,
        /// `2h` (a bare number is minutes; default 60m).
        #[clap(long, value_name = "DURATION", value_parser = parse_review_timeout_secs)]
        review_timeout: Option<u64>,
        /// Show each PR's state and what the batch would do; change nothing.
        /// It does not fetch: staleness is judged against your local
        /// `origin/*` refs as they are.
        #[clap(long)]
        dry_run: bool,
    },

    /// Deliberately HOLD the PR on the current session — push the branch but
    /// intentionally do not open the PR yet, pending a manual gate (a smoke
    /// test, an out-of-band review, an operator decision).
    ///
    /// Under an `--auto-complete` drain this is a clean finish outcome, NOT a
    /// failure: the orchestrator reads the hold signal this writes and reports
    /// a `Held` outcome (branch pushed, PR held) with the right recovery hint
    /// instead of mis-filing the missing PR as a phase-1 failure. Resolve the
    /// spec + branch from the active session lease; record `{spec, branch,
    /// reason}` for the orchestrator handshake.
    // trace:BUG-250 | ai:claude
    Hold {
        /// Why the PR is held — the gate you're running first. Surfaced in the
        /// drain epilogue.
        // trace:BUG-1294 | ai:claude
        #[clap(long, value_name = "REASON", allow_hyphen_values = true)]
        reason: Option<String>,
    },

    /// Sweep local review-snapshot branches (`pr-N` / `mr-N`, created by
    /// `aida session start --owns PR-N` / `aida pr rebase` when they fetch a
    /// change's head ref for headless review) whose change has reached a
    /// terminal state (merged or closed). Nothing removes these today, so a
    /// long-running project's local branch namespace accumulates one per
    /// review, forever.
    ///
    /// A candidate is deleted only when: the change is merged/closed (an
    /// open change is left alone — the review may still need it), the
    /// branch isn't checked out in any worktree, and the branch's tip still
    /// matches the change's last known head SHA (a branch that gained local
    /// commits since the fetch is left alone rather than guessed at). Every
    /// skip is reported with its reason. Scoped to the exact `pr-<digits>` /
    /// `mr-<digits>` name shape `aida session start --owns PR-N` creates —
    /// never touches an authored spec branch.
    ///
    /// Opt-in: this command is never run automatically. Use `--dry-run` to
    /// preview before deleting.
    // trace:TASK-1312 | ai:claude
    Gc {
        /// Report what would be deleted without deleting anything.
        #[clap(long)]
        dry_run: bool,
    },
}

/// `--review-timeout` for `aida pr ship-batch`, in seconds.
// trace:STORY-1887 | ai:claude
fn parse_review_timeout_secs(raw: &str) -> Result<u64, String> {
    crate::drain_caps::parse_duration(raw)
        .map(|d| d.as_secs())
        .filter(|secs| *secs > 0)
        .ok_or_else(|| format!("`{raw}` is not a duration like `45m` or `2h`"))
}

// trace:BUG-2952 | ai:claude
/// A full 40-character lower-case hex commit SHA.
fn parse_full_sha(s: &str) -> std::result::Result<String, String> {
    if s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(s.to_string())
    } else {
        Err("expected a full 40-character lower-case hex commit SHA".into())
    }
}
