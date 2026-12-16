# TASK-4369 · Read trusted config from the project repository

Base main is `ab6c224a5ead6e473d4d54f263e499832c6b56c4`. The transcript and tables record observations at that base. The design and line budgets below are proposals.

## What still happens

I ran the Git sequence from `aida-cli-lib/src/trusted_config.rs:46`, `aida-cli-lib/src/trusted_config.rs:372`, `aida-cli-lib/src/trusted_config.rs:396` and `aida-cli-lib/src/trusted_config.rs:407` with Git 2.43.0. Two scratch repos, `$p` and `$other`, each had origin/HEAD pointing at origin/main and their own committed `[review]` label.
```sh
read_policy() {
  ref=$(git -C "$p" symbolic-ref refs/remotes/origin/HEAD) &&
  oid=$(git -C "$p" show-ref --verify --hash "$ref") &&
  oid=$(git -C "$p" rev-parse --verify --quiet --end-of-options "$oid^{commit}") &&
  git -C "$p" show "$oid:.aida/config.toml"
}
read_policy
GIT_DIR="$other/.git" read_policy
```
```text
[review]
label = "project"
[review]
label = "other"
```
Both reads exited 0. S1/S2 would stop this selector on their covered routes. The same read sequence is reachable in non-landing consumers and through routes outside the preflight (`aida-cli-lib/src/landing_preflight.rs:50`, `aida-cli-lib/src/landing_preflight.rs:477`).

Git history and source check. The individual tips `0dc7622a1c1` (PR 5562), `fd6433f32e7` (PR 5573) and `44ff51ce85c` (PR 5585, `task-4369-s5b-r3`) all return 1 from `git merge-base --is-ancestor <tip> <base>`. `git show 83976141e96` and current source confirm 5562 **yes**, rebase smoke refusal (`aida-cli-lib/src/pr_rebase.rs:327`), and 5573 **yes**, fast validation and bypass confirmation (`aida-cli-lib/src/project_checks.rs:34`, `aida-cli-lib/src/bypass_confirm.rs:32`), via squash PR 5580. 5585 **no**. Main still has the inherited builder and optional admission read below. Git log on the base also shows 5603 `b644f7fef06`, 5619 `aff3fbc4c07`, 5654 `4b30a45ef6e` and 5674 `cac1b2778fa`.

`plain_git` inherits Git's environment. `consent_git` removes nine selectors and disables replacement, while inheriting injected/global Git config. Its remote probe forces prompting off. The bare calls inherit Git's environment, with seven trace variables overridden by the merge absence probes. Shared landing calls appear here only where they are reachable without a preflight refusal.

| Git command on main | Builder | Consumers still exposed and effect of wrong evidence |
| --- | --- | --- |
| `symbolic-ref refs/remotes/origin/HEAD`, `show-ref --verify --hash`, `rev-parse --verify --quiet …^{commit}` (`aida-cli-lib/src/trusted_config.rs:165`, `aida-cli-lib/src/trusted_config.rs:372`, `aida-cli-lib/src/trusted_config.rs:396`) | plain and consent | All default-tip readers below can anchor to the wrong branch/tip. Direct revision consumers include mode changes and train recheck (`aida-cli-lib/src/land_mode.rs:177`, `aida-cli-lib/src/gate/landing_merge.rs:581`). |
| `remote get-url origin`, `ls-remote --symref origin HEAD` (`aida-cli-lib/src/trusted_config.rs:69`, `aida-cli-lib/src/trusted_config.rs:83`) | consent | Standing consent may accept evidence from the wrong origin or deny valid consent (`aida-cli-lib/src/agent_config.rs:712`). |
| `for-each-ref --format=%(refname)`, `symbolic-ref --quiet` (`aida-cli-lib/src/trusted_config.rs:255`, `aida-cli-lib/src/trusted_config.rs:314`, `aida-cli-lib/src/trusted_config.rs:343`) | bare | Findings sweep can choose the wrong delivery policy (`aida-cli-lib/src/doctor_cmd.rs:561`, `aida-cli-lib/src/gate/kernel_deps.rs:1080`). Final landing/promotion can take the wrong fallback or treat policy as absent (`aida-cli-lib/src/landing_policy.rs:568`). |
| `show <sha>:.aida/config.toml`, `ls-tree --full-tree --name-only <sha> -- .aida/config.toml` (`aida-cli-lib/src/trusted_config.rs:450`) | plain and consent | Merge/dev promotion policy, rebase smoke and fast validation commands, bypass confirmation, vendor posture/consent and findings delivery can be selected from the wrong policy (`aida-cli-lib/src/dev_build.rs:228`, `aida-cli-lib/src/pr_rebase.rs:327`, `aida-cli-lib/src/project_checks.rs:34`, `aida-cli-lib/src/bypass_confirm.rs:32`, `aida-cli-lib/src/session/containment.rs:354`, `aida-cli-lib/src/codex_tool_env.rs:168`, `aida-cli-lib/src/agent_config.rs:725`). |
| `show <sha>:.aida/config.toml`, `ls-tree --name-only <sha> -- .aida/config.toml` (`aida-cli-lib/src/trusted_config.rs:407`, `aida-cli-lib/src/trusted_config.rs:475`) | bare | Hub routing/dispatch, review policy/freshness, solo and landing modes, and fast/slow classification can change (`aida-cli-lib/src/gate/review_publication/admission.rs:67`, `aida-cli-lib/src/gate/kernel_deps.rs:943`, `aida-cli-lib/src/gate/review_freshness.rs:105`, `aida-cli-lib/src/gate/solo_review.rs:80`, `aida-cli-lib/src/gate/unset_mode.rs:255`, `aida-cli-lib/src/gate/landing_lane.rs:214`, `aida-cli-lib/src/landing_policy.rs:562`). |
| Same bare `show` through optional readers | bare | Notification hooks and trust writes, startup monitoring, vendor opt-in, and maintenance/review behavior also depend on this body (`aida-cli-lib/src/notify.rs:375`, `aida-cli-lib/src/notify.rs:471`, `aida-cli-lib/src/notify.rs:597`, `aida-cli-lib/src/claude_trust.rs:102`, `aida-cli-lib/src/ci_startup_monitor.rs:739`, `aida-cli-lib/src/agent_config.rs:627`, `aida-cli-lib/src/docs_sweep.rs:158`, `aida-cli-lib/src/worktree_gc.rs:2891`, `aida-cli-lib/src/integration_review.rs:136`, `aida-cli-lib/src/implementer_self_review.rs:31`, `aida-cli-lib/src/review_blocking.rs:180`). |

Ref-only users also include review base/rules and regen anchors (`aida-cli-lib/src/review_hub.rs:1936`, `aida-cli-lib/src/review_watch.rs:1176`, `aida-cli-lib/src/review_work_items.rs:528`, `aida-cli-lib/src/review_ui.rs:1190`, `aida-cli-lib/src/review_prepare.rs:9497`, `aida-cli-lib/src/regen/score.rs:94`, `aida-cli-lib/src/regen/consensus.rs:263`). The indirect forge fallback still inherits routing through `gh repo view` and Git remote URL/HEAD probes (`aida-cli-lib/src/trusted_config.rs:52`, `aida-cli-lib/src/forge.rs:6957`, `aida-cli-lib/src/forge.rs:7145`). Pass the same scrub through the trusted fallback, including Git subprocesses and origin detection, without changing the general forge callers.

## F1 · Bind policy and fetch to the same repository

Main's preflight compares canonical Git directories, common directories, object paths, top levels and injected index paths. Linked-worktree exceptions require the backlink and matching remote listing. It refuses namespace/alternate overlays and command-scope routing config (`aida-cli-lib/src/landing_preflight.rs:88`, `aida-cli-lib/src/landing_preflight.rs:270`, `aida-cli-lib/src/landing_preflight.rs:309`). `require` checks membership only once armed.

- `land run` checks main (`aida-cli-lib/src/land_run.rs:1338`). Live and preview train checks project and main (`aida-cli-lib/src/pr_train.rs:6305`). Train `--check` checks both under its deadline and fetches its origin tip in that root (`aida-cli-lib/src/pr_train_check.rs:334`, `aida-cli-lib/src/pr_train_check.rs:1140`).
- `burndown run` checks main, project and startup store (`aida-cli-lib/src/burndown_run.rs:376`). Its residual pass pins the verified store (`aida-cli-lib/src/burndown_run.rs:766`). Train/residual post-landing child refresh is S1b-3 work.
- `release check` checks the selected checkout, `release --after-pr` requires the merge root, and regular release/patch including dev aliases requires the selected repo and effective store before the pull (`aida-cli-lib/src/upgrade_release.rs:1521`, `aida-cli-lib/src/upgrade_release.rs:1576`, `aida-cli-lib/src/upgrade_release.rs:1799`).
- The S3 routes lack equivalent proof at `aida-cli-lib/src/landing_preflight.rs:477`, including direct ship, drain and workers sharing the gate. Mode set/reconcile has its own fetch and pinned read (`aida-cli-lib/src/land_mode.rs:170`). The common final gate and train recheck each refresh refs and then load policy (`aida-cli-lib/src/gate/landing_merge.rs:723`, `aida-cli-lib/src/gate/landing_merge.rs:635`). The fetch inherits routing (`aida-cli-lib/src/pr_service.rs:597`).
- At the shared policy-refresh boundary and the mode fetch, require the existing verified root for selectors preflight covers, or refuse by variable name before policy refresh. Refuse mixed reads even on armed routes when preflight does not prove equivalence after scrubbing. This includes injected config read by the fetch but stripped from policy when it can change evidence, and environment-selected config files, object overlays and replacement refs. Reuse the existing probe result and conservatively refuse uncertain equivalence. Apply the same check before any fallible landing policy read that consumes separately fetched evidence (`aida-cli-lib/src/landing_policy.rs:568`, `aida-cli-lib/src/landing_policy.rs:607`). This is a freshness guard, with full before-effects S3 preflight left to TASK-4367.

## F2–F4 · Command construction and exact evidence

Extend the existing builder in `aida-cli-lib/src/trusted_config.rs:118` and use it for every row. Reuse the gate's byte-prefix scrub approach and three exceptions from `aida-cli-lib/src/gate/mandate_gates.rs:240`. `kernel_deps` bounds outputs and uses the shared config readers at `aida-cli-lib/src/gate/kernel_deps.rs:548` and `aida-cli-lib/src/gate/kernel_deps.rs:948`. Keep explicit consent-only flags, deadlines and fetch authentication. The alternative of using `clear_routing` alone (`aida-cli-lib/src/review_watch_forge.rs:53`) leaves inherited Git keys outside its finite routing list, including config-file selectors.

- `GIT_ALLOW_PROTOCOL` survives to preserve the caller's transport restriction.
- `GIT_NO_LAZY_FETCH` survives to preserve the caller's restriction on fetching missing objects.
- `GIT_PROTOCOL_FROM_USER` survives to preserve restrictions on user-only protocols.
- Everything else is scrubbed. A PATH-isolated fixture shim sets `GIT_TEST_ASSUME_DIFFERENT_OWNER=1` inside the shim before execing real Git. Injected `safe.directory` is stripped. Revise the environment-only consent expectation at `aida-cli-lib/src/tests/story_home_1053_trusted_agy_consent_tests.rs:277`. Use ordinary Git config for the positive ownership control.
- For F2, refuse `GIT_OBJECT_DIRECTORY` or `GIT_ALTERNATE_OBJECT_DIRECTORIES` by name when set before trusted lookup, even with a stamped Codex resume. In scratch I moved the only objects outside .git. `git -C "$p" show "$oid:.aida/config.toml"` with either variable pointing there printed `[contained.vendors]` / `codex = "aida"` (0). The same command exited 128 with both variables unset. Main's resume finalizer refuses that readable policy. Removing the selectors would send a stamped resume through the unresolved-SHA branch, which allows launch (`aida-cli-lib/src/codex_tool_env.rs:168`, `aida-cli-lib/src/codex_tool_env.rs:191`). Propagate lookup errors before the stamp fallback, including unsafe ownership. Keep the existing repo-less control and the proven-missing-policy case. Exercise the real finalizer via `aida-cli-lib/src/vendors/profile.rs:222` with the project named and a `none` stamp.
- For F3, replace the prefix scan at `aida-cli-lib/src/trusted_config.rs:314` with exact `git symbolic-ref --quiet <full-ref>`, then, on 1, `git show-ref --verify --quiet -- <full-ref>`. Symbolic 0 with a valid target means present even if dangling. Code 1 means direct or missing. The second command's 0 means present and 1 after the clean symbolic 1 means absent. Any other exit, diagnostics, malformed output or timeout is indeterminate. A present ref still has to peel to a commit. Reuse the probe for findings and merge fallback. Check origin/HEAD before falling back so an unreadable or direct origin/HEAD cannot silently change the selection. Keep caller-specific branch order and reuse the exact lookup to peel a present candidate.
- The directory case needs Git 2.15.0, which handles EISDIR/ENOTDIR in the exact symbolic lookup. No `--no-recurse` or `show-ref --exists`. Git 2.43 scratch results were 1/1 for an absent origin/main with a corrupt child and both `refs/heads/<ref>` and `refs/tags/<ref>` present, and 1/0 for origin/master. A corrupt exact ref gave 128/1, a missing exact object 1/128, and a dangling symref 0 on the first probe. The fallback ignores both aliases. [Git resolver](https://github.com/git/git/blob/v2.15.0/refs.c) · [Git symbolic-ref](https://git-scm.com/docs/git-symbolic-ref) · [Git show-ref implementation](https://github.com/git/git/blob/v2.42.0/builtin/show-ref.c).

## Unreadable policy and delivery

- AC3. Hub load treats missing SHA or unreadable body as empty TOML and, with no publisher, returns no hub. Use a fallible local pin and `read_config_at_sha_for_merge`. Report a hub-unknown error for an unresolvable default commit or unreadable config. A proven missing file/key keeps the existing publisher check. The existing reserve error path marks failure and prevents dispatch (`aida-cli-lib/src/gate/review_publication/admission.rs:67`, `aida-cli-lib/src/review_watch.rs:5415`, `aida-cli-lib/src/review_watch.rs:5440`).
- Rebase and project validation already refuse and bypass confirmation already requires confirmation on unknown. Keep those outcomes. Consent, notifications, Claude trust, and vendor opt-in already withhold their opt-in on failed evidence. Preserve strict/all-block review floors (`aida-cli-lib/src/gate/kernel_deps.rs:943`, `aida-cli-lib/src/gate/review_freshness.rs:98`). Pure reporting can show unavailable. The gate lane already selects Slow on unreadable config (`aida-cli-lib/src/gate/landing_lane.rs:214`). Unset mode and solo must stay supervised/off (`aida-cli-lib/src/gate/unset_mode.rs:255`, `aida-cli-lib/src/gate/solo_review.rs:80`).
- When policy is unknown, refuse landing entry/default policy or leave watcher readiness pending (`aida-cli-lib/src/landing_policy.rs:562`, `aida-cli-lib/src/review_watch_ready.rs:578`). Decline integration eligibility or docs sweep (`aida-cli-lib/src/integration_review.rs:135`, `aida-cli-lib/src/docs_sweep.rs:157`). Report unavailable monitoring and retain prior episodes (`aida-cli-lib/src/ci_startup_monitor.rs:733`). Review acceptance opt-in diagnostics and self-review defaults should report unavailable without enabling acceptance execution or disabling an otherwise required check (`aida-cli-lib/src/worktree_gc.rs:2891`, `aida-cli-lib/src/implementer_self_review.rs:31`).
- Without inherited Git variables, the scrub and identity guard are no-ops. Keep the existing root, valid branch preference, remote/local bootstrap rules, command flags and defaults for proven missing keys. AC2's fallback correction and AC3's refusal on unreadable input apply in this environment too.

## Proposed implementation slices

1. Up to 250 changed lines including tests. Replace the exact probe, share the existing strict blob reader for hub admission, and make Codex resume distinguish named unreadable evidence from proven absence. Install the named object-storage refusal with the scrub in slice 2 so slice 1 does not discard evidence.
2. Up to 250 changed lines including tests. Wire the single builder, propagate F2, and bind the mixed policy/fetch paths with the existing preflight result. Drop broad optional-reader API conversion and post-landing sync changes from S5b if the budget is tight. If safe forge fallback wiring exceeds the cap, ask to defer remote-only discovery under inherited Git routing and report policy unavailable there. Keep the no-environment fallback.

Each gate file requires explicit advisor approval before implementation.

- `aida-cli-lib/src/gate/review_publication/admission.rs` — AC3 fallible hub load.
- `aida-cli-lib/src/gate/review_publication/tests/admission_tests.rs` — watcher reservation regression (existing isolated fixture coverage at `aida-cli-lib/src/gate/review_publication/tests/admission_tests.rs:389`).
- `aida-cli-lib/src/gate/landing_merge.rs` — guard before shared policy refresh at `aida-cli-lib/src/gate/landing_merge.rs:723`, with no grant, lease, mandate or transport edits.

Must-fail tests. Per findings 037ef6e2 and e542204b, keep the ownership fixture separate from production inheritance and attach each mutation result and the restored exact-head checks to the implementation PR.

- Restore ambient routing to a trusted subprocess and the two-repository marker test fails, including the missing-origin/HEAD fallback.
- Bypass the policy-refresh guard and an unverified landing fetch can proceed with an inherited foreign repo. Matched S1/S2 roots stay green.
- Treat removed object storage or environment-only safe.directory as no policy and the stamped Codex resume refusal fails.
- Use a prefix or DWIM probe and the corrupt-child/both-aliases origin/master fallback fails. Treat an exact lookup error as absent and the corrupt/dangling/missing-object rows fail.
- Map missing default commit or unreadable config to no hub and the no-publisher watcher fixture fails to record failed admission or dispatches.

Advisor questions. Approve each listed gate file? Accept the named refusals for environment-only object storage and mixed landing reads, and the loss of environment-only safe.directory consent? If the second slice exceeds 250 lines, accept the remote-only discovery reduction above?
