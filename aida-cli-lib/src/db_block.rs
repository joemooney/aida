//! handle_db_check_collisions, handle_block_command, block auto-allocation (STORY-1488 slice 1)
// trace:STORY-1488 | ai:claude

use crate::{
    add_remote_sync_disabled, config_parse_error_message, hostname, load_node_id,
    read_agreed_counter, read_id_counter_scope, read_id_format_policy, run, BlockCommand,
};

use anyhow::{Context, Result};
use colored::Colorize;

/// Audit the store for pre-existing agreed-id collisions — two requirements
/// claiming the same short id across their (spec_id, agreed_id) pair.
///
/// Background: BUG-82's gate-time guard prevents NEW collisions, but the
/// 5 pre-existing collisions surfaced by PR-12 (TASK-31, TASK-32, TASK-33,
/// TASK-34, BUG-34) persist in the store with no audit surface. This
/// reports each collision with all claimants' (spec_id, agreed_id, title,
/// status) so the operator can decide which to keep and re-gate the rest.
///
/// `--repair` is currently a not-yet-implemented placeholder; resolving
/// a collision typically means picking a winner manually because
/// "automatically re-gate the later claimant" interacts with the
/// pre-allocated block registry (FR-2-005) in ways that need policy
/// decisions, not just code. trace:TASK-80 | ai:claude
pub(crate) fn handle_db_check_collisions(
    backend: &aida_core::CachedGitBackend,
    _store_path: &std::path::Path,
    repair: bool,
) -> Result<()> {
    use aida_core::DatabaseBackend;

    let store = backend.load()?;

    let claims = short_id_claims(&store.requirements);

    // A "collision" is a short_id claimed by 2+ distinct requirements.
    let collisions: Vec<(&String, &Vec<uuid::Uuid>)> = claims
        .iter()
        .filter(|(_, claimants)| claimants.len() > 1)
        .collect();

    if collisions.is_empty() {
        println!(
            "{} No agreed-id collisions found ({} requirements scanned).",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            store.requirements.len()
        );
        return Ok(());
    }

    println!(
        "{} {} collision{} found across {} requirements:",
        crate::glyph(crate::glyphs::Glyph::Cross).red().bold(),
        collisions.len(),
        if collisions.len() == 1 { "" } else { "s" },
        store.requirements.len()
    );
    println!("{}", "─".repeat(72));

    for (short_id, claimants) in &collisions {
        println!();
        println!("  {} {}", "Short ID:".bold(), short_id.yellow().bold());
        for uuid in claimants.iter() {
            let req = store.requirements.iter().find(|r| r.id == *uuid);
            let Some(req) = req else {
                continue;
            };
            let spec = req.spec_id.as_deref().unwrap_or("?");
            let agreed = req
                .agreed_id
                .as_deref()
                .map(|a| format!(", agreed_id={}", a))
                .unwrap_or_default();
            println!(
                "    {} {}{}  —  {}  ({})",
                "Claim:".dimmed(),
                spec.cyan(),
                agreed.dimmed(),
                req.title,
                format!("{}", req.status).dimmed()
            );
        }
    }

    println!();
    println!("{}", "─".repeat(72));
    println!(
        "  {} pick one claimant to keep the contested short id; for the others,",
        "Action:".bold()
    );
    println!("  edit the YAML to clear or rewrite `agreed_id`, then re-run `aida db merge-gate`.");

    if repair {
        println!();
        println!(
            "  {} `--repair` is not yet implemented — automatic re-gating",
            "Note:".yellow().bold()
        );
        println!("  interacts with the pre-allocated block registry (FR-2-005) in ways");
        println!("  that need policy decisions (which claimant wins, which block to draw");
        println!("  from for the loser). For now, resolve manually using the action above.");
    }

    // Non-zero exit so CI / hooks can wire this in. trace:TASK-80 | ai:claude
    std::process::exit(1);
}

/// Each short id claimed in `requirements` (a requirement's `spec_id` and its
/// `agreed_id`), keyed the way the allocation-claims collector keys display
/// IDs (`object_store::canonical_spec_id`, ASCII-uppercased), with its
/// claimant UUIDs. A key with 2+ claimants is a collision: `fr-5` and `FR-5`
/// are one display ID, as `aida db audit-ids` reports them.
// trace:BUG-2017 | ai:claude
pub(crate) fn short_id_claims(
    requirements: &[aida_core::models::Requirement],
) -> std::collections::BTreeMap<String, Vec<uuid::Uuid>> {
    let mut claims: std::collections::BTreeMap<String, Vec<uuid::Uuid>> =
        std::collections::BTreeMap::new();
    for req in requirements {
        let mut seen_for_this_req: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for id in [req.spec_id.as_deref(), req.agreed_id.as_deref()]
            .into_iter()
            .flatten()
        {
            let key = aida_core::object_store::canonical_spec_id(id);
            if seen_for_this_req.insert(key.clone()) {
                claims.entry(key).or_default().push(req.id);
            }
        }
    }
    claims
}

/// One row of `aida db block list` after contiguous same-node/type/owner
/// sub-blocks have been merged. The `Next`/`Remaining` of the row come from
/// the live frontier sub-block (the first non-exhausted one); when every
/// merged sub-block is exhausted the row is `full` (`remaining == 0`).
// trace:TASK-950 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergedBlockRow {
    pub(crate) node_id: String,
    pub(crate) owner: String,
    pub(crate) type_prefix: String,
    pub(crate) range_start: u32,
    pub(crate) range_end: u32,
    /// Next id to dispense, from the live frontier sub-block.
    pub(crate) next: u32,
    /// Remaining ids in the live frontier sub-block; 0 means the whole
    /// merged span is exhausted (rendered as `full`).
    pub(crate) remaining: u32,
}

/// Merge contiguous agreed-id blocks for `aida db block list`.
///
/// Groups by `(node_id, type_prefix, owner)`, sorts each group by
/// `range_start`, and folds runs of blocks where `prev.range_end + 1 ==
/// next.range_start` into a single [`MergedBlockRow`] spanning
/// `first.range_start..=last.range_end`. A gap, or a different
/// node/type/owner, starts a new row.
///
/// The merged row's `next`/`remaining` are taken from the LIVE frontier:
/// the first sub-block in the run that still has ids to dispense
/// (`remaining() > 0`). If every sub-block in the run is exhausted the row
/// reports `remaining == 0` (the caller renders this as `full`) and `next`
/// is carried from the last sub-block.
///
/// Pure: input order within a group does not matter (it is sorted); the
/// returned rows preserve first-seen group order so the listing stays
/// stable across runs.
// trace:TASK-950 | ai:claude
pub(crate) fn merge_contiguous_blocks(blocks: &[aida_core::AgreedIdBlock]) -> Vec<MergedBlockRow> {
    use std::collections::BTreeMap;

    // Preserve first-seen order of groups for a stable listing.
    let mut group_order: Vec<(String, String, String)> = Vec::new();
    let mut groups: BTreeMap<(String, String, String), Vec<&aida_core::AgreedIdBlock>> =
        BTreeMap::new();
    for b in blocks {
        let key = (b.node_id.clone(), b.type_prefix.clone(), b.owner.clone());
        if !groups.contains_key(&key) {
            group_order.push(key.clone());
        }
        groups.entry(key).or_default().push(b);
    }

    let mut rows: Vec<MergedBlockRow> = Vec::new();
    for key in &group_order {
        let mut members = groups.remove(key).unwrap_or_default();
        members.sort_by_key(|b| b.range_start);

        let mut run: Vec<&aida_core::AgreedIdBlock> = Vec::new();
        for b in members {
            match run.last() {
                Some(prev) if prev.range_end + 1 == b.range_start => run.push(b),
                Some(_) => {
                    rows.push(fold_run(&run));
                    run = vec![b];
                }
                None => run.push(b),
            }
        }
        if !run.is_empty() {
            rows.push(fold_run(&run));
        }
    }
    rows
}

/// Fold a contiguous run of sub-blocks into a single [`MergedBlockRow`].
/// `run` must be non-empty and sorted ascending by `range_start`.
// trace:TASK-950 | ai:claude
pub(crate) fn fold_run(run: &[&aida_core::AgreedIdBlock]) -> MergedBlockRow {
    let first = run[0];
    let last = run[run.len() - 1];
    // Live frontier: first sub-block with ids left; else the last (exhausted).
    let frontier = run
        .iter()
        .find(|b| !b.is_exhausted())
        .copied()
        .unwrap_or(last);
    MergedBlockRow {
        node_id: first.node_id.clone(),
        owner: first.owner.clone(),
        type_prefix: first.type_prefix.clone(),
        range_start: first.range_start,
        range_end: last.range_end,
        next: frontier.next,
        remaining: frontier.remaining(),
    }
}

// trace:BUG-3085 | ai:codex
fn block_rollback_message(
    store: &std::path::Path,
    remote: &str,
    branch: &str,
    sha: &str,
) -> String {
    use aida_core::work_binding::shell_quote;
    let store = shell_quote(&store.to_string_lossy());
    let remote = shell_quote(remote);
    let branch = shell_quote(branch);
    format!("The block claim push was refused and its rollback failed. It is unknown whether the block is published because another clone may have published this commit already. Save your edit. Before claiming another block, run `git -C {store} fetch {remote} {branch}` and, if it succeeds, run `git -C {store} merge-base --is-ancestor {sha} FETCH_HEAD`. Exit code 0 means this exact commit is published there. Any other answer does not prove that the block is unpublished: ask before claiming another one.")
}

/// A claim commit `sha` whose push failed or was refused stays in the store:
/// record it, so that `aida add` spends no number from `label` until a remote
/// has the claim. Returns `text`, the error the caller ends with, which says
/// so when the record could not be written.
// trace:BUG-3086 | ai:claude
fn record_unpublished_claim(
    store_path: &std::path::Path,
    label: &str,
    sha: &str,
    mut text: String,
) -> String {
    if let Err(e) = aida_core::allocation_authority::record_refused_claim(store_path, label, sha) {
        text.push_str(&format!(" The refused claim could not be recorded ({e}), so a later `aida add` may spend {label}: do not add before this is solved."));
    }
    text
}

/// A block-claim retry's refresh: transport failures stay best-effort (the
/// push retry decides), but a store-sync refusal (hypothesis evidence or
/// allocation claims) stops the claim before it commits or publishes.
// trace:BUG-2162 | ai:claude
// trace:BUG-2017 | ai:claude
fn pull_unless_refused(store_path: &std::path::Path, remote: &str, branch: &str) -> Result<()> {
    use aida_core::git_ops as git;
    match aida_core::git_ops::pull_rebase(store_path, remote, branch) {
        // Untracked files must not mask an evidence or allocation refusal.
        // trace:BUG-3085 | ai:codex
        Err(e) if git::is_dirty_store_refusal(&e) => Err(git::DirtyStoreRefusal(format!(
            "pending store changes at {}. {e}",
            store_path.display()
        ))
        .into()),
        Err(e) if git::is_sync_refusal(&e) => Err(e),
        _ => Ok(()),
    }
}

/// Stamp the claim just appended to `registry` (and its returned copy)
/// with the pool it was ordered against: the hub's pool in single-hub mode.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
fn stamp_last_claim(
    registry: &mut aida_core::BlockRegistry,
    block: &mut aida_core::AgreedIdBlock,
    authority: &aida_core::allocation_authority::ClaimAuthority,
) {
    if let Some(pool_id) = authority.pool_id(&block.type_prefix) {
        block.pool_id = Some(pool_id.clone());
        if let Some(last) = registry.blocks.last_mut() {
            last.pool_id = Some(pool_id);
        }
    }
}

/// The number a new `type_prefix` claim starts above: the merge-gate
/// counter, and in single-hub mode also every number a spec or block of the
/// type already holds (no root runs the agreed-ID backfill there, so the
/// claim itself must clear it; see `refuse_claim_before_backfill`).
// trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
fn claim_floor(
    store_path: &std::path::Path,
    type_prefix: &str,
    authority: &aida_core::allocation_authority::ClaimAuthority,
) -> Result<u32> {
    use aida_core::allocation_authority::ClaimAuthority;
    let counter = read_agreed_counter(store_path, type_prefix)?;
    // A claim placed above every block must also clear every range the
    // root granted another hub (`aida node hub add`).
    // trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
    let pools = aida_core::allocation_lineage::PoolRegistry::load(store_path)?;
    let counter = counter.max(aida_core::allocation_lineage::granted_ceiling(
        &pools.pools,
        type_prefix,
    ));
    match authority {
        ClaimAuthority::HubCas { .. } => Ok(counter.max(
            crate::doctor_backfill_agreed::hub_claim_floor(store_path, type_prefix)?,
        )),
        ClaimAuthority::Rooted | ClaimAuthority::Delegated { .. } => Ok(counter),
    }
}

/// A delegated claim refused because the pool the root granted the clone's
/// hub has no free IDs left. Nothing was written when it is returned.
// trace:STORY-B6B1278890774EF993D2EBC327862470-329 | ai:claude
#[derive(Debug)]
pub(crate) struct PoolExhausted {
    hub: String,
    typ: String,
    range: (u32, u32),
}

impl std::fmt::Display for PoolExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hub `{}`'s {} pool ({}-{}) is exhausted; the allocation root grants hubs their pools",
            self.hub, self.typ, self.range.0, self.range.1
        )
    }
}

impl std::error::Error for PoolExhausted {}

/// Append a new `type_prefix` claim of `size` IDs for `node_id` to
/// `registry` and return it. A delegated clone (its hub holds a pool the
/// root granted) carves the block from that pool's free space; every other
/// claim starts above every block, granted pool and issued number of the
/// type, stamped with the authority's pool.
// trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
#[allow(clippy::too_many_arguments)]
fn place_claim(
    store_path: &std::path::Path,
    registry: &mut aida_core::BlockRegistry,
    authority: &aida_core::allocation_authority::ClaimAuthority,
    node_id: String,
    owner: String,
    host: String,
    type_prefix: &str,
    size: u32,
) -> Result<aida_core::AgreedIdBlock> {
    use aida_core::allocation_lineage as lineage;
    if let aida_core::allocation_authority::ClaimAuthority::Delegated { hub, .. } = authority {
        let pools = lineage::PoolRegistry::load(store_path)?;
        let typ = type_prefix.to_uppercase();
        let pool = lineage::hub_grant(&pools.pools, hub, &typ).ok_or_else(|| {
            anyhow::anyhow!(
                "the allocation root has granted hub `{hub}` no {typ} pool; on the root clone run `aida node hub add {hub} --url <url>` once the type is in use, then pull the store"
            )
        })?;
        let (start, end) = lineage::carve_block(pool, &pools.pools, &registry.blocks, size)
            .ok_or_else(|| {
                anyhow::Error::new(PoolExhausted {
                    hub: hub.to_string(),
                    typ: typ.clone(),
                    range: (pool.range_start, pool.range_end),
                })
            })?;
        let block = aida_core::AgreedIdBlock {
            node_id,
            owner,
            hostname: host,
            type_prefix: typ,
            range_start: start,
            range_end: end,
            next: start,
            allocated_at: chrono::Utc::now(),
            pool_id: Some(pool.pool_id.clone()),
        };
        registry.blocks.push(block.clone());
        return Ok(block);
    }
    let counter_floor = claim_floor(store_path, type_prefix, authority)?;
    registry.next_range(type_prefix, size, counter_floor)?;
    let mut block = registry.claim_block_with_floor(
        node_id,
        owner,
        host,
        type_prefix.to_string(),
        size,
        counter_floor,
    );
    stamp_last_claim(registry, &mut block, authority);
    Ok(block)
}

pub(crate) fn handle_block_command(cmd: &BlockCommand, store_path: &std::path::Path) -> Result<()> {
    use aida_core::BlockRegistry;

    let blocks_path = store_path.join("registry").join("blocks.yaml");
    let node_id = load_node_id(store_path);

    match cmd {
        BlockCommand::Claim { r#type, size } => {
            // trace:BUG-2017 | ai:codex
            // Single-hub mode lets any clone that reaches the hub claim by
            // CAS push; otherwise only the root claims.
            // trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
            let authority = aida_core::allocation_authority::claim_authority(store_path)?;
            let remote = authority.remote().to_string();
            let type_prefix = r#type.to_uppercase();

            // Load or create registry, push-wins loop
            let max_retries = 3;
            for attempt in 0..max_retries {
                // Pull before modifying to reduce races
                let branch = aida_core::git_ops::current_branch(store_path)
                    .unwrap_or_else(|_| "aida-store".to_string());
                // trace:TASK-1930 | ai:agy — A1 lock order: store_write_lock BEFORE
                // blocks.lock, and network pull runs before acquiring blocks.lock.
                let (block, committed_sha) =
                    aida_core::db::with_store_write_lock(store_path, || {
                        if attempt > 0 {
                            pull_unless_refused(store_path, &remote, &branch)?;
                        }
                        // A retired node claims nothing; a bound root claims
                        // only after the agreed-ID backfill, which claims its
                        // blocks above every backfilled number.
                        // trace:STORY-B6B1278890774EF993D2EBC327862470-105 | ai:claude
                        aida_core::allocation_authority::refuse_retired_node(store_path, &node_id)?;
                        crate::doctor_backfill_agreed::refuse_claim_before_backfill(store_path)?;

                        BlockRegistry::with_dispense_lock(&blocks_path, || {
                            let mut registry = BlockRegistry::load(&blocks_path)?;
                            // Honor the agreed-id counter floor so a fresh block can't
                            // start at a number already issued in past merge-gate runs
                            // or retire-legacy-ids migrations (`place_claim`).
                            // trace:FR-1-073 | ai:claude
                            // BUG-715: redact the hostname before it lands in blocks.yaml.
                            let (block_host, _) =
                                aida_core::git_ops::redacted_identity(&hostname(), None);
                            let block = place_claim(
                                store_path,
                                &mut registry,
                                &authority,
                                node_id.clone(),
                                std::env::var("USER").unwrap_or_else(|_| "unknown".into()),
                                block_host,
                                &type_prefix,
                                *size,
                            )?;
                            registry.save_claimed(&blocks_path, &node_id)?;

                            // Commit the new block
                            aida_core::git_ops::add(store_path, &["registry/blocks.yaml"])?;
                            let sha = aida_core::git_ops::commit_own_paths(
                                store_path,
                                &format!(
                                    "chore: claim {}-{}..{} for node {}",
                                    type_prefix, block.range_start, block.range_end, node_id
                                ),
                                &["registry/blocks.yaml"],
                            )?;
                            Ok((block, sha))
                        })
                    })?;

                // Push — retry on rejection
                let pushed = match &committed_sha {
                    Some(sha) => aida_core::git_ops::push_exact(store_path, &remote, sha, &branch),
                    None => Ok(true),
                };
                let label = format!("{}-{}..{}", type_prefix, block.range_start, block.range_end);
                match pushed {
                    Ok(true) => {
                        println!(
                            "{} Claimed {}-{}..{} for node {} ({})",
                            "".green().bold(),
                            type_prefix,
                            block.range_start,
                            block.range_end,
                            node_id,
                            block.owner
                        );
                        return Ok(());
                    }
                    Ok(false) => {
                        let committed_sha =
                            committed_sha.context("missing block commit identity")?;
                        // Push rejected — undo commit, pull, retry. A rollback
                        // that fails leaves the store unclean: stop, never retry.
                        // trace:BUG-2194 | ai:claude
                        aida_core::git_ops::rollback_commit_if_head_matches(
                            store_path,
                            &committed_sha,
                        )
                        .with_context(|| {
                            let text = block_rollback_message(
                                store_path,
                                &remote,
                                &branch,
                                &committed_sha,
                            );
                            // trace:BUG-3086 | ai:claude
                            record_unpublished_claim(store_path, &label, &committed_sha, text)
                        })?;
                        if attempt + 1 == max_retries {
                            anyhow::bail!(
                                "Could not push block claim after {} attempts. Run `aida db sync --pull` and retry.",
                                max_retries
                            );
                        }
                        eprintln!(
                            "{} Push rejected (concurrent claim), retrying ({}/{})...",
                            "!".yellow(),
                            attempt + 1,
                            max_retries
                        );
                    }
                    // A push that failed may still have landed; the record
                    // has no effect once a remote-tracking ref has the claim.
                    // trace:BUG-3086 | ai:claude
                    Err(e) => {
                        let sha = committed_sha.context("missing block commit identity")?;
                        let text = format!("Push failed: {e}");
                        // Git says the store has no such remote: there is
                        // none to wait for, so the claim is spent as before.
                        // trace:BUG-3086 | ai:claude
                        if matches!(
                            aida_core::git_ops::probe_remote(store_path, &remote),
                            Ok(false)
                        ) {
                            anyhow::bail!("{text}");
                        }
                        anyhow::bail!(
                            "{}",
                            record_unpublished_claim(store_path, &label, &sha, text)
                        )
                    }
                }
            }
            anyhow::bail!("Failed to claim block after {} attempts", max_retries);
        }

        BlockCommand::List => {
            let registry = BlockRegistry::load(&blocks_path)?;
            if registry.blocks.is_empty() {
                println!("No blocks claimed yet. Run `aida db block claim` to allocate one.");
                return Ok(());
            }

            // TASK-845: resolve each block's owner to its CANONICAL person on an
            // in-memory copy before merging, so a person's blocks claimed under
            // several owner strings across hosts (case-variants via TASK-951
            // plus the operator-curated alias map) group/show under ONE owner.
            // The stored `blocks.yaml` owner strings are left untouched — this is
            // a display-only normalization (like the queue/team resolution).
            let aliases = aida_core::alias::AliasRegistry::load(store_path);
            let display_blocks: Vec<aida_core::AgreedIdBlock> = registry
                .blocks
                .iter()
                .cloned()
                .map(|mut b| {
                    b.owner = aliases.resolve(&b.owner);
                    b
                })
                .collect();

            // Merge contiguous same-node/type/owner sub-blocks into one row.
            // trace:TASK-950 trace:TASK-845 | ai:claude
            let rows = merge_contiguous_blocks(&display_blocks);

            // Build the plain cell text first so per-column max widths are
            // computed without ANSI color codes throwing off the math; the
            // Remaining color is applied after padding. trace:TASK-950 | ai:claude
            struct Cells {
                node: String,
                ty: String,
                range: String,
                next: String,
                // Plain (uncolored) remaining text used for width; "full"
                // when the merged span is exhausted. trace:TASK-950 | ai:claude
                remaining: String,
                is_full: bool,
                is_low: bool,
                owner: String,
            }
            let cells: Vec<Cells> = rows
                .iter()
                .map(|r| {
                    let is_full = r.remaining == 0;
                    Cells {
                        node: r.node_id.clone(),
                        ty: r.type_prefix.clone(),
                        range: format!("{}-{}..{}", r.type_prefix, r.range_start, r.range_end),
                        next: format!("{}-{}", r.type_prefix, r.next),
                        remaining: if is_full {
                            "full".to_string()
                        } else {
                            r.remaining.to_string()
                        },
                        is_full,
                        is_low: !is_full && r.remaining <= aida_core::AgreedIdBlock::LOW_THRESHOLD,
                        owner: r.owner.clone(),
                    }
                })
                .collect();

            // Per-column max width, including the header label.
            let w_node = cells
                .iter()
                .map(|c| c.node.len())
                .chain(["Node".len()])
                .max()
                .unwrap_or(0);
            let w_type = cells
                .iter()
                .map(|c| c.ty.len())
                .chain(["Type".len()])
                .max()
                .unwrap_or(0);
            let w_range = cells
                .iter()
                .map(|c| c.range.len())
                .chain(["Range".len()])
                .max()
                .unwrap_or(0);
            let w_next = cells
                .iter()
                .map(|c| c.next.len())
                .chain(["Next".len()])
                .max()
                .unwrap_or(0);
            let w_rem = cells
                .iter()
                .map(|c| c.remaining.len())
                .chain(["Remaining".len()])
                .max()
                .unwrap_or(0);

            println!(
                "{:<w_node$}  {:<w_type$}  {:<w_range$}  {:<w_next$}  {:>w_rem$}  Owner",
                "Node", "Type", "Range", "Next", "Remaining",
            );
            let rule_width = w_node + w_type + w_range + w_next + w_rem + "Owner".len() + 2 * 5;
            println!("{}", "─".repeat(rule_width));
            for c in &cells {
                // Pad the plain remaining text to width, THEN color, so the
                // ANSI codes never affect alignment. trace:TASK-950 | ai:claude
                let remaining_padded = format!("{:>w_rem$}", c.remaining);
                let remaining_str = if c.is_full {
                    remaining_padded.red().to_string()
                } else if c.is_low {
                    remaining_padded.yellow().to_string()
                } else {
                    remaining_padded
                };
                println!(
                    "{:<w_node$}  {:<w_type$}  {:<w_range$}  {:<w_next$}  {}  {}",
                    c.node, c.ty, c.range, c.next, remaining_str, c.owner,
                );
            }
        }

        BlockCommand::Status => {
            let registry = BlockRegistry::load(&blocks_path)?;
            let my_blocks: Vec<&aida_core::AgreedIdBlock> = registry
                .blocks
                .iter()
                .filter(|b| b.node_id == node_id)
                .collect();
            // trace:TASK-444 | ai:claude — surface the effective auto-claim
            // knobs (`[block_allocation.<type>] auto_claim_threshold /
            // auto_claim_size`) on each per-type line so users see what
            // their threshold/size actually resolve to, not just the
            // remaining count.
            let project_dir = store_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            let alloc_cfg = read_block_allocation_config(&project_dir)?;
            if my_blocks.is_empty() {
                // trace:TASK-449 | ai:claude — empty-blocks is the case where
                // a user benefits most from knowing what their first claim
                // will look like (and whether `[block_allocation]` is wired
                // up at all). Print the global summary as a continuation.
                println!(
                    "No blocks for node {}. Run `aida db block claim` to allocate one.",
                    node_id
                );
                println!("  {}", global_auto_claim_summary(&alloc_cfg).dimmed());
                return Ok(());
            }
            println!("Blocks for node {}:", node_id);
            println!("{}", "─".repeat(50));

            // BUG-115: group by type prefix and report the aggregate
            // remaining across all the user's non-exhausted blocks for
            // that type. Pre-fix, the warning fired on the lowest-
            // numbered block's remaining even when a higher block with
            // full capacity had already been claimed — nagging the user
            // on every `aida add` despite plenty of headroom.
            // trace:BUG-115 | ai:claude
            use std::collections::BTreeMap;
            let mut by_prefix: BTreeMap<String, Vec<&aida_core::AgreedIdBlock>> = BTreeMap::new();
            for b in &my_blocks {
                by_prefix
                    .entry(b.type_prefix.to_uppercase())
                    .or_default()
                    .push(*b);
            }
            for (prefix, blocks) in &by_prefix {
                let mut active: Vec<&aida_core::AgreedIdBlock> = blocks
                    .iter()
                    .copied()
                    .filter(|b| !b.is_exhausted())
                    .collect();
                active.sort_by_key(|b| b.range_start);

                if active.is_empty() {
                    let last = blocks
                        .iter()
                        .copied()
                        .max_by_key(|b| b.range_end)
                        .expect("non-empty by construction");
                    let range = format!("{}-{}..{}", prefix, last.range_start, last.range_end);
                    println!(
                        "  {} {}: {} (exhausted — run `aida db block claim --type {}`)",
                        "".red(),
                        prefix,
                        range,
                        prefix
                    );
                    println!("       {}", auto_claim_summary(&alloc_cfg, prefix).dimmed());
                    continue;
                }

                let aggregate: u32 = active.iter().map(|b| b.remaining()).sum();
                let ranges = active
                    .iter()
                    .map(|b| format!("{}-{}..{}", prefix, b.range_start, b.range_end))
                    .collect::<Vec<_>>()
                    .join(", ");
                let span = if active.len() == 1 {
                    format!("({})", ranges)
                } else {
                    format!("across {} blocks ({})", active.len(), ranges)
                };

                if aggregate <= aida_core::BlockRegistry::AGGREGATE_LOW_THRESHOLD {
                    println!(
                        "  {} {}: {} remaining {} — {} Low, claim soon",
                        "".yellow(),
                        prefix,
                        aggregate,
                        span,
                        "WARNING:".yellow().bold()
                    );
                } else {
                    println!(
                        "  {} {}: {} remaining {}",
                        "".green(),
                        prefix,
                        aggregate,
                        span
                    );
                }
                println!("       {}", auto_claim_summary(&alloc_cfg, prefix).dimmed());
            }
        }
        // FR-281: cross-check nodes.toml against blocks.yaml.
        // trace:FR-281 | ai:claude
        BlockCommand::Verify => {
            use aida_core::NodeRegistry;
            let nodes_path = store_path.join("registry").join("nodes.toml");
            let blocks_registry = BlockRegistry::load(&blocks_path).unwrap_or_default();
            let nodes_registry = NodeRegistry::load(&nodes_path).unwrap_or_default();

            // Only active (non-exhausted) blocks count as "owning" a range.
            // Tombstoned blocks (post `aida doctor repair-stale-blocks`)
            // intentionally have an unregistered owner — that's the repair
            // outcome, not a problem to flag.
            let block_owners: std::collections::HashSet<String> = blocks_registry
                .blocks
                .iter()
                .filter(|b| !b.is_exhausted())
                .map(|b| b.node_id.clone())
                .collect();
            let registered: std::collections::HashSet<String> =
                nodes_registry.nodes.iter().map(|n| n.id.clone()).collect();
            // A native node a label or the root record registers owns its
            // blocks legitimately without a nodes.toml row.
            // trace:BUG-2378 | ai:claude
            let known = aida_core::allocation_authority::registered_node_ids(store_path)?;

            let blocks_without_node: Vec<&str> = block_owners
                .iter()
                .filter(|id| !known.contains(&id.to_ascii_lowercase()))
                .map(|s| s.as_str())
                .collect();
            // A retired row (the backfill retires the legacy node) owns no
            // block by design, so it never counts as a node missing one.
            // trace:BUG-2378 | ai:claude
            let nodes_without_block: Vec<&str> = nodes_registry
                .nodes
                .iter()
                .filter(|n| n.retired_at.is_none() && !block_owners.contains(&n.id))
                .map(|n| n.id.as_str())
                .collect();

            // Whether to flag nodes_without_block as a problem depends on
            // policy. Under blocks-only it's a hard error; under blocks-
            // then-fallback it's just informational.
            let project_dir = std::env::current_dir().unwrap_or_default();
            let policy = read_id_format_policy(&project_dir);
            let nodes_without_block_is_error = policy.requires_block();

            let mut had_error = false;
            println!("{}", "Block registry consistency check".bold());
            println!("  policy: {}", policy.as_str());
            println!("  registered nodes: {}", registered.len());
            println!("  block-owning nodes: {}", block_owners.len());
            println!();

            if blocks_without_node.is_empty() && nodes_without_block.is_empty() {
                println!(
                    "{} consistent — every block has a registered node, every node has a block.",
                    crate::glyph(crate::glyphs::Glyph::Check).green().bold()
                );
                return Ok(());
            }

            if !blocks_without_node.is_empty() {
                had_error = true;
                println!(
                    "{} {} block-owning node{} not registered (no registry/nodes.toml row, node label or root record):",
                    crate::glyph(crate::glyphs::Glyph::Cross).red().bold(),
                    blocks_without_node.len(),
                    if blocks_without_node.len() == 1 {
                        ""
                    } else {
                        "s"
                    }
                );
                let mut sorted = blocks_without_node.clone();
                sorted.sort();
                for id in &sorted {
                    let blocks_for_id: Vec<String> = blocks_registry
                        .blocks
                        .iter()
                        .filter(|b| &b.node_id.as_str() == id)
                        .map(|b| format!("{}-{}..{}", b.type_prefix, b.range_start, b.range_end))
                        .collect();
                    println!(
                        "    - node `{}` owns {} block(s): {}",
                        id,
                        blocks_for_id.len(),
                        blocks_for_id.join(", ")
                    );
                }
                println!(
                    "  {} run `aida node acquire --id {}` from that clone, OR \
                     `aida node release {}` to free the orphaned blocks.",
                    "Fix:".yellow().bold(),
                    sorted[0],
                    sorted[0]
                );
                println!();
            }

            if !nodes_without_block.is_empty() {
                if nodes_without_block_is_error {
                    had_error = true;
                    println!(
                        "{} {} registered node{} with no claimed block (blocks-only policy):",
                        crate::glyph(crate::glyphs::Glyph::Cross).red().bold(),
                        nodes_without_block.len(),
                        if nodes_without_block.len() == 1 {
                            ""
                        } else {
                            "s"
                        }
                    );
                } else {
                    println!(
                        "{} {} registered node{} with no claimed block (allowed under `{}`):",
                        "·".dimmed(),
                        nodes_without_block.len(),
                        if nodes_without_block.len() == 1 {
                            ""
                        } else {
                            "s"
                        },
                        policy.as_str()
                    );
                }
                let mut sorted = nodes_without_block.clone();
                sorted.sort();
                for id in &sorted {
                    println!("    - node `{}`", id);
                }
                if nodes_without_block_is_error {
                    println!(
                        "  {} run `aida db block claim --type FR --size 100` from each \
                         affected clone (per type) to allocate.",
                        "Fix:".yellow().bold()
                    );
                }
                println!();
            }

            if had_error {
                std::process::exit(1);
            }
        }
    }

    Ok(())
}

/// Common requirement types that get auto-allocated blocks on `aida node
/// acquire` (Phase 3 of EPIC-1-052). Without these, new reqs of these
/// types fall through to the node-aware form (`TASK-1-019`) and require
/// `aida db merge-gate` to promote them — friction the user shouldn't
/// have to think about. Includes the five docs-layer types from FR-1-074
/// so new clones get short ADR-1, PRIN-1, VIS-1, etc., out of the box.
///
/// Derived from the type registry (`RequirementType::auto_allocates_block`,
/// an exhaustive match) rather than a hand-kept prefix list: the old
/// literal list silently missed FAQ, DOC and CR when those types were
/// added, so they always fell back to node-aware ids.
/// trace:FR-1-073 | ai:claude
/// trace:FR-1-074 | ai:claude
// trace:BUG-1921 | ai:claude
pub(crate) fn phase3_auto_alloc_types() -> Vec<&'static str> {
    aida_core::models::RequirementType::auto_allocated_prefixes()
}

/// True when `type_prefix` (case-insensitive) is one of the
/// block-allocated type prefixes. Custom `prefix_override` values never
/// match, so they keep their existing explicit-claim behaviour.
// trace:BUG-1921 | ai:claude
pub(crate) fn is_auto_alloc_prefix(type_prefix: &str) -> bool {
    phase3_auto_alloc_types()
        .iter()
        .any(|p| p.eq_ignore_ascii_case(type_prefix))
}

/// Auto-allocate initial blocks for a freshly-acquired node. Claims one
/// block per common type that doesn't already have one for this node.
/// Returns a vector of allocated range labels (e.g., `["FR-101..200",
/// "BUG-1..100"]`), or an empty vec if every type already had a block
/// (idempotent — safe to re-run).
///
/// Default block size is 100. Each block claim goes through its own CAS
/// push loop so a stray contention on one type doesn't block the others.
/// trace:EPIC-1-052 Phase 3 | ai:claude
/// trace:FR-1-073 | ai:claude
pub(crate) fn auto_allocate_initial_blocks(
    store_path: &std::path::Path,
    node_id: &str,
    hn: &str,
    email: Option<&str>,
) -> Result<Vec<String>> {
    // Read counter_scope from config.toml. When called from `aida init`,
    // the config might not exist yet (init writes it later in the flow);
    // the explicit-scope variant below is the right call there.
    let project_dir = store_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let scope = read_id_counter_scope(&project_dir);
    auto_allocate_initial_blocks_with_scope(store_path, node_id, hn, email, scope)
}

/// Same as `auto_allocate_initial_blocks` but with an explicit scope —
/// for use by `aida init` which decides scope before writing config.toml.
/// trace:FR-271 | ai:claude
pub(crate) fn auto_allocate_initial_blocks_with_scope(
    store_path: &std::path::Path,
    node_id: &str,
    hn: &str,
    email: Option<&str>,
    scope: aida_core::IdCounterScope,
) -> Result<Vec<String>> {
    // trace:BUG-2017 | ai:codex — implicit refill is disabled on WORK.
    if !aida_core::allocation_authority::resolve(store_path)?.authoritative {
        return Ok(Vec::new());
    }

    let mut allocated = Vec::new();
    if scope == aida_core::IdCounterScope::Global {
        // One shared block per node, size 1000. Dispense formats with
        // the caller-requested type prefix at dispense time.
        if let Some(label) = auto_allocate_block_with_size(
            store_path,
            node_id,
            hn,
            email,
            aida_core::IdCounterScope::GLOBAL_TYPE_PREFIX,
            1000,
        )? {
            allocated.push(label);
        }
        return Ok(allocated);
    }

    for type_prefix in phase3_auto_alloc_types() {
        if let Some(label) =
            auto_allocate_block_for_type(store_path, node_id, hn, email, type_prefix)?
        {
            allocated.push(label);
        }
    }
    Ok(allocated)
}

/// Why a block is being claimed — controls the idempotency guard and the
/// commit message in `auto_allocate_block_inner`.
///
/// trace:TASK-281 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockClaimReason {
    /// Initial allocation on `aida node acquire` — idempotent. Returns
    /// None if an active block already exists for this (node, type).
    OnAcquire,
    /// Refill on auto-claim threshold cross — explicitly claims another
    /// block alongside any existing active block.
    OnThresholdCross,
    /// A node's first block for a type, claimed lazily on its first
    /// `aida add` of that type. Idempotent like `OnAcquire`.
    // trace:BUG-1921 | ai:claude
    OnFirstAdd,
    /// Replace exhausted blocks unless another add already did so.
    // trace:STORY-4648 | ai:codex
    OnUsedUp,
}

/// Like `auto_allocate_block_for_type` but with an explicit size — used
/// by the Global counter-scope path which wants a larger shared block.
/// trace:FR-271 | ai:claude
pub(crate) fn auto_allocate_block_with_size(
    store_path: &std::path::Path,
    node_id: &str,
    hn: &str,
    email: Option<&str>,
    type_prefix: &str,
    size: u32,
) -> Result<Option<String>> {
    auto_allocate_block_inner(
        store_path,
        node_id,
        hn,
        email,
        type_prefix,
        size,
        BlockClaimReason::OnAcquire,
        &mut false,
    )
}

/// Allocate a single block for the given (node_id, type_prefix) if one
/// doesn't already exist. Returns Some("<TYPE>-<start>..<end>") on a fresh
/// claim, None if the node already had a block for that type.
/// trace:FR-1-073 | ai:claude
pub(crate) fn auto_allocate_block_for_type(
    store_path: &std::path::Path,
    node_id: &str,
    hn: &str,
    email: Option<&str>,
    type_prefix: &str,
) -> Result<Option<String>> {
    auto_allocate_block_inner(
        store_path,
        node_id,
        hn,
        email,
        type_prefix,
        100,
        BlockClaimReason::OnAcquire,
        &mut false,
    )
}

/// Shared CAS-loop allocator. Size differs by caller: per-type defaults
/// to 100; global scope uses 1000. The label format `<TYPE>-<start>..<end>`
/// is preserved verbatim so existing user-facing output looks unchanged
/// under per-type, and the global label reads as `*-1..1000` (a clear
/// visual signal that this is the shared block).
///
/// `reason = OnAcquire` skips when an active block already exists (the
/// init-time idempotency contract). `reason = OnThresholdCross` always
/// claims a fresh block alongside any existing ones (the TASK-281 auto-
/// claim refill).
///
/// `taken_back` turns true when, after a claim commit was taken back, the
/// pull before the next try was refused over pending store changes:
/// nothing of this claim is left then.
///
/// trace:FR-271 | ai:claude
/// trace:TASK-281 | ai:claude
// trace:BUG-3085 | ai:claude
pub(crate) fn auto_allocate_block_inner(
    store_path: &std::path::Path,
    node_id: &str,
    hn: &str,
    email: Option<&str>,
    type_prefix: &str,
    size: u32,
    reason: BlockClaimReason,
    taken_back: &mut bool,
) -> Result<Option<String>> {
    // trace:BUG-2017 | ai:codex
    // trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
    let authority = aida_core::allocation_authority::claim_authority(store_path)?;
    let remote = authority.remote().to_string();

    use aida_core::BlockRegistry;

    let blocks_path = store_path.join("registry").join("blocks.yaml");
    let owner = email
        .map(|e| e.to_string())
        .unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "unknown".into()));

    // BUG-40: same local-only short-circuit as register_node_full —
    // claim the block on the local orphan branch and let the next
    // `aida push` upload it.
    let deferred = aida_core::git_ops::store_commit_deferred_to_host(store_path);
    // The explicit claim asks the same question. trace:BUG-3086 | ai:claude
    let local_only =
        !aida_core::git_ops::probe_remote(store_path, &remote).unwrap_or(false) || deferred;

    let max_retries = 3;
    for attempt in 0..max_retries {
        let branch = aida_core::git_ops::current_branch(store_path)
            .unwrap_or_else(|_| "aida-store".to_string());
        // trace:TASK-1930 | ai:agy — A1 lock order: store_write_lock -> blocks.lock,
        // with network pull outside blocks.lock and push_exact outside both locks.
        let claimed = aida_core::db::with_store_write_lock(
            store_path,
            || -> Result<Option<(String, Option<String>)>> {
                if attempt > 0 && !local_only {
                    pull_unless_refused(store_path, &remote, &branch).inspect_err(|e| {
                        *taken_back = aida_core::git_ops::is_dirty_store_refusal(e);
                    })?;
                }
                // trace:STORY-B6B1278890774EF993D2EBC327862470-105 | ai:claude
                aida_core::allocation_authority::refuse_retired_node(store_path, node_id)?;
                crate::doctor_backfill_agreed::refuse_claim_before_backfill(store_path)?;

                BlockRegistry::with_dispense_lock(&blocks_path, || {
                    let mut registry = BlockRegistry::load(&blocks_path)?;
                    if matches!(
                        reason,
                        BlockClaimReason::OnFirstAdd | BlockClaimReason::OnUsedUp
                    ) {
                        if registry
                            .find_active_block_or_global(node_id, type_prefix)
                            .is_some()
                            || (reason == BlockClaimReason::OnFirstAdd
                                && registry.blocks.iter().any(|b| {
                                    b.node_id == node_id
                                        && b.type_prefix.eq_ignore_ascii_case(type_prefix)
                                }))
                        {
                            return Ok(None);
                        }
                    } else if reason != BlockClaimReason::OnThresholdCross
                        && registry.find_active_block(node_id, type_prefix).is_some()
                    {
                        return Ok(None);
                    }

                    // BUG-715: redact owner (email) + hostname before they land in blocks.yaml.
                    let raw_owner = owner.to_string();
                    let raw_hn = hn.to_string();
                    let (block_host, block_owner) =
                        aida_core::git_ops::redacted_identity(&raw_hn, Some(raw_owner.as_str()));
                    let block = place_claim(
                        store_path,
                        &mut registry,
                        &authority,
                        node_id.to_string(),
                        block_owner.unwrap_or(raw_owner),
                        block_host,
                        type_prefix,
                        size,
                    )?;
                    registry.save_claimed(&blocks_path, node_id)?;

                    let commit_subject = match reason {
                        BlockClaimReason::OnAcquire => format!(
                            "chore(registry): auto-allocate {}-{}..{} for node {} on acquire",
                            type_prefix, block.range_start, block.range_end, node_id
                        ),
                        BlockClaimReason::OnThresholdCross => format!(
                            "chore(registry): auto-claim {}-{}..{} for node {} on threshold cross",
                            type_prefix, block.range_start, block.range_end, node_id
                        ),
                        BlockClaimReason::OnUsedUp => format!(
                            "chore(registry): claim replacement {}-{}..{} for node {} on exhaustion",
                            type_prefix, block.range_start, block.range_end, node_id
                        ),
                        BlockClaimReason::OnFirstAdd => format!(
                            "chore(registry): claim first {}-{}..{} for node {} on first add",
                            type_prefix, block.range_start, block.range_end, node_id
                        ),
                    };
                    let committed_sha = if deferred {
                        aida_core::git_ops::notice_store_commit_deferred(store_path);
                        None
                    } else {
                        aida_core::git_ops::add(store_path, &["registry/blocks.yaml"])?;
                        aida_core::git_ops::commit_own_paths(
                            store_path,
                            &commit_subject,
                            &["registry/blocks.yaml"],
                        )?
                    };

                    Ok(Some((
                        format!("{}-{}..{}", type_prefix, block.range_start, block.range_end),
                        committed_sha,
                    )))
                })
            },
        )?;

        let Some((label, committed_sha)) = claimed else {
            return Ok(None);
        };

        if local_only {
            return Ok(Some(label));
        }

        let Some(committed_sha) = committed_sha else {
            return Ok(Some(label));
        };
        match aida_core::git_ops::push_exact(store_path, &remote, &committed_sha, &branch) {
            Ok(true) => {
                return Ok(Some(label));
            }
            Ok(false) => {
                // trace:BUG-2194 | ai:claude
                aida_core::git_ops::rollback_commit_if_head_matches(store_path, &committed_sha)
                    .with_context(|| {
                        let text =
                            block_rollback_message(store_path, &remote, &branch, &committed_sha);
                        // The next `aida add` must not spend this block.
                        // trace:BUG-3085 | ai:claude
                        ClaimRollbackRefused(record_unpublished_claim(
                            store_path,
                            &label,
                            &committed_sha,
                            text,
                        ))
                    })?;
                continue;
            }
            // The commit stays; a push that failed may still have landed.
            // trace:BUG-3086 | ai:claude
            Err(e) => anyhow::bail!(
                "{}",
                record_unpublished_claim(
                    store_path,
                    &label,
                    &committed_sha,
                    format!("Push failed: {e}")
                )
            ),
        }
    }
    anyhow::bail!(
        "could not push block claim for {} after {} attempts",
        type_prefix,
        max_retries
    );
}

/// The refused push of a block claim whose rollback was refused: the claim
/// commit and the edit that blocked the rollback are both still there.
/// Displays as the rollback context did; the cause chain names the file.
// trace:BUG-3085 | ai:claude
#[derive(Debug)]
pub(crate) struct ClaimRollbackRefused(String);

impl std::fmt::Display for ClaimRollbackRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The first active block of `node_id` that `aida add` may spend for
/// `type_prefix` (else the shared `*` block, as
/// `find_active_block_or_global`). Every block passes the same guard; a
/// refused one is passed over and the first refusal kept in `refused`.
// trace:BUG-3098 | ai:claude
pub(crate) fn spendable_block(
    store_path: &std::path::Path,
    registry: &aida_core::BlockRegistry,
    node_id: &str,
    type_prefix: &str,
    refused: &mut Option<String>,
) -> Result<Option<usize>> {
    let active = |typ: &str| -> Vec<usize> {
        let blocks = registry.blocks.iter().enumerate();
        blocks
            .filter(|(_, b)| {
                b.node_id == node_id && b.type_prefix.eq_ignore_ascii_case(typ) && !b.is_exhausted()
            })
            .map(|(i, _)| i)
            .collect()
    };
    let mut candidates = active(type_prefix);
    if candidates.is_empty() {
        candidates = active(aida_core::IdCounterScope::GLOBAL_TYPE_PREFIX);
    }
    for idx in candidates {
        let block = &registry.blocks[idx];
        match aida_core::allocation_authority::unpushed_hub_claim(store_path, block)? {
            None => return Ok(Some(idx)),
            Some(reason) => {
                refused.get_or_insert_with(|| unpublished_block_text(block, &reason));
            }
        }
    }
    Ok(None)
}

/// One reason for a refused block: it names the block, says it is not
/// published yet and gives the command that publishes it.
// trace:BUG-3086 | ai:claude
fn unpublished_block_text(
    block: &aida_core::AgreedIdBlock,
    reason: &aida_core::allocation_lineage::Unusable,
) -> String {
    let label = format!(
        "{}-{}..{}",
        block.type_prefix, block.range_start, block.range_end
    );
    let place = match reason {
        aida_core::allocation_lineage::Unusable::NotOnHub { hub, .. } => {
            format!("its claim is not on hub `{hub}`")
        }
        other => other.to_string(),
    };
    format!("the block {label} is not published yet ({place}); run `aida push` to publish it")
}

/// After a claim was taken back nothing of ours is staged, so what is staged
/// is somebody's edit, and the new item's commit would take it along: stop
/// before anything is filed, file and index untouched.
// trace:BUG-3085 | ai:claude
pub(crate) fn refuse_staged_after_take_back(store_path: &std::path::Path) -> Result<()> {
    let out = aida_core::git_ops::host_git_command(store_path)
        .args(["diff", "--cached", "--name-only"])
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "could not read what is staged in the store: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let staged = String::from_utf8_lossy(&out.stdout);
    let files: Vec<&str> = staged.lines().collect();
    anyhow::ensure!(
        files.is_empty(),
        "Nothing was added: staged changes in the store {} would go out with the new item: {}. \
         Commit or unstage them, then run the command again.",
        store_path.display(),
        files.join(", ")
    );
    Ok(())
}

/// Read the `[block_allocation]` section (and any `[block_allocation.<type>]`
/// subsections) from `.aida/config.toml`. Returns the project's auto-claim
/// defaults when the file or section is absent.
///
/// trace:TASK-281 | ai:claude
pub(crate) fn read_block_allocation_config(
    project_dir: &std::path::Path,
) -> Result<aida_core::BlockAllocationConfig> {
    let config_path = project_dir.join(".aida").join("config.toml");
    let Ok(content) = std::fs::read_to_string(&config_path) else {
        return Ok(aida_core::BlockAllocationConfig::default());
    };
    let value = content.parse::<toml::Value>().map_err(|err| {
        anyhow::anyhow!(
            "{}",
            config_parse_error_message(&config_path, &content, &err)
        )
    })?;
    let Some(section) = value.get("block_allocation").and_then(|v| v.as_table()) else {
        return Ok(aida_core::BlockAllocationConfig::default());
    };

    let mut cfg = aida_core::BlockAllocationConfig::default();
    if let Some(b) = section.get("auto_claim").and_then(|v| v.as_bool()) {
        cfg.auto_claim = b;
    }
    for (key, subval) in section {
        let Some(sub) = subval.as_table() else {
            continue;
        };
        let mut tcfg = aida_core::BlockAllocationTypeConfig::default();
        if let Some(b) = sub.get("auto_claim").and_then(|v| v.as_bool()) {
            tcfg.auto_claim = Some(b);
        }
        if let Some(n) = sub.get("auto_claim_threshold").and_then(|v| v.as_integer()) {
            if n >= 0 {
                tcfg.auto_claim_threshold = Some(n as u32);
            }
        }
        if let Some(n) = sub.get("auto_claim_size").and_then(|v| v.as_integer()) {
            if n > 0 {
                tcfg.auto_claim_size = Some(n as u32);
            }
        }
        cfg.per_type.insert(key.to_ascii_lowercase(), tcfg);
    }
    Ok(cfg)
}

/// Human-readable one-liner describing the effective auto-claim policy
/// for `type_prefix`, used as the continuation line under each per-type
/// row of `aida db block status` (TASK-444). Resolves the effective
/// threshold/size, marks `(configured)` when any per-type override is in
/// effect, and renders the off-cases with the reason (`global opt-out`
/// vs `per-type opt-out`) so a user troubleshooting "why didn't a fresh
/// block claim?" doesn't have to grep `.aida/config.toml` to find out.
///
/// trace:TASK-444 | ai:claude
pub(crate) fn auto_claim_summary(
    cfg: &aida_core::BlockAllocationConfig,
    type_prefix: &str,
) -> String {
    if !cfg.is_enabled_for(type_prefix) {
        if !cfg.auto_claim {
            return "auto-claim: off (global opt-out)".to_string();
        }
        return "auto-claim: off (per-type opt-out)".to_string();
    }
    // trace:TASK-448 | ai:claude
    let has_override = cfg
        .per_type
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(type_prefix))
        .map(|(_, t)| t.auto_claim_threshold.is_some() || t.auto_claim_size.is_some())
        .unwrap_or(false);
    let suffix = if has_override { " (configured)" } else { "" };
    format!(
        "auto-claim: threshold {}, size {}{}",
        cfg.threshold_for(type_prefix),
        cfg.size_for(type_prefix),
        suffix
    )
}

/// Type-agnostic counterpart to `auto_claim_summary`, used by the
/// "no blocks for node N" branch of `aida db block status` (TASK-449).
/// At that point no concrete type prefix is in scope, so the summary
/// reflects the effective defaults: any `[block_allocation.*]` override
/// wins over the built-in `DEFAULT_THRESHOLD` / `DEFAULT_SIZE`, and the
/// `(configured)` tag fires whenever the user has any per-type section
/// in `.aida/config.toml` (signal that `[block_allocation]` is wired up).
///
/// trace:TASK-449 | ai:claude
pub(crate) fn global_auto_claim_summary(cfg: &aida_core::BlockAllocationConfig) -> String {
    if !cfg.auto_claim {
        // TASK-467: a per-type re-enable (e.g. `[block_allocation.bug]
        // auto_claim = true` under a global `auto_claim = false`) means
        // auto-claim still fires for those types. The type-agnostic empty-blocks
        // summary can't name them, but it must not report a flat "off" that
        // hides the per-type wiring — surface that it's re-enabled per-type.
        // trace:TASK-467 | ai:claude
        if cfg.per_type.values().any(|t| t.auto_claim == Some(true)) {
            return "auto-claim: off globally (re-enabled per-type)".to_string();
        }
        return "auto-claim: off (global opt-out)".to_string();
    }
    let configured = !cfg.per_type.is_empty();
    let suffix = if configured { " (configured)" } else { "" };
    format!(
        "auto-claim: threshold {}, size {}{}",
        cfg.threshold_for("*"),
        cfg.size_for("*"),
        suffix,
    )
}

/// A successful auto-claim and the information needed for its notice, or a
/// claim that was taken back.
// trace:STORY-4648 | ai:codex
pub(crate) enum AutoClaimOutcome {
    First(String),
    UsedUp(String),
    Threshold {
        label: String,
        previous_remaining: u32,
        new_remaining: u32,
    },
    /// The claim was taken back and somebody's edit stopped the next try.
    /// The warning is set. The caller spends no block in this call: one that
    /// is in the file now is not ours.
    // trace:BUG-3085 | ai:claude
    TakenBack,
}

/// Check the configured threshold and claim a block of the configured size.
/// Global scope only refills an active shared block. With no active block in
/// per-type scope, the first claim or replacement is best-effort.
///
/// Returns:
/// - `Ok(None)` — disabled, above threshold, ineligible, pool spent or
///   best-effort claim skipped or failed. The add applies its ID policy
///   and prints any claim warning once.
/// - `Ok(Some(outcome))` — print the corresponding claim notice.
/// - `Err(e)` — a threshold-cross refill's push failed after retries. BUG-372 upgraded the
///   `aida add` caller to fail loud instead of dispensing from a potentially
///   stale local block, because continuing there can recreate the cross-clone
///   ID collision that lost specs during the PR-270 pull.
///
/// trace:TASK-281 | ai:claude
pub(crate) fn ensure_block_capacity(
    store_path: &std::path::Path,
    project_dir: &std::path::Path,
    node_id: &str,
    type_prefix: &str,
    warning: &mut Option<String>,
) -> Result<Option<AutoClaimOutcome>> {
    // trace:BUG-2017 | ai:codex — implicit refill is disabled on WORK.
    // A single-hub clone that reaches the hub may claim like the root, and a
    // delegated clone may claim the types its hub holds a pool for.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
    // trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
    if !aida_core::allocation_authority::can_claim_type(store_path, type_prefix) {
        return Ok(None);
    }

    use aida_core::BlockRegistry;

    let cfg = read_block_allocation_config(project_dir)?;
    let scope = read_id_counter_scope(project_dir);

    // Under Global scope the shared `*` block backs every type; check and
    // claim against it. The user's per-type config sections still drive
    // size/threshold when they explicitly configure `[block_allocation."*"]`.
    let effective_prefix = if scope == aida_core::IdCounterScope::Global {
        aida_core::IdCounterScope::GLOBAL_TYPE_PREFIX.to_string()
    } else {
        type_prefix.to_uppercase()
    };

    if !cfg.is_enabled_for(&effective_prefix) {
        return Ok(None);
    }
    // A delegated clone's hub holds per-type pools only, never a `*` pool.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
    if !aida_core::allocation_authority::can_claim_type(store_path, &effective_prefix) {
        return Ok(None);
    }

    let blocks_path = store_path.join("registry").join("blocks.yaml");
    let registry = BlockRegistry::load(&blocks_path).unwrap_or_default();

    // trace:STORY-4648 | ai:codex
    if registry
        .find_active_block_or_global(node_id, &effective_prefix)
        .is_none()
    {
        if scope == aida_core::IdCounterScope::Global {
            return Ok(None);
        }
        return claim_first_block(
            store_path,
            node_id,
            &effective_prefix,
            cfg.size_for(&effective_prefix),
            warning,
        );
    }

    let previous_remaining = registry.aggregate_remaining(node_id, &effective_prefix);
    let threshold = cfg.threshold_for(&effective_prefix);
    if previous_remaining >= threshold {
        return Ok(None);
    }

    // Crossed the threshold — claim a fresh block of the configured size.
    // Use OnThresholdCross so the inner allocator skips its init-time
    // idempotency guard (which would otherwise refuse because we already
    // have an active block — the whole point of this call is to add a
    // second one).
    let size = cfg.size_for(&effective_prefix);
    let email = aida_core::git_ops::git_config_get("user.email").ok();
    let hn = hostname();
    let label = match auto_allocate_block_inner(
        store_path,
        node_id,
        &hn,
        email.as_deref(),
        &effective_prefix,
        size,
        BlockClaimReason::OnThresholdCross,
        &mut false,
    ) {
        Ok(label) => label,
        // The hub's granted pool is spent: there is nothing to refill from,
        // and nothing was written. The held block is still the hub's and
        // keeps dispensing; once it runs out, add issues node-local IDs.
        // trace:STORY-B6B1278890774EF993D2EBC327862470-329 | ai:claude
        Err(e) if e.downcast_ref::<PoolExhausted>().is_some() => return Ok(None),
        Err(e) => return Err(e),
    }
    .ok_or_else(|| anyhow::anyhow!("inner allocator returned None on OnThresholdCross"))?;

    // Re-load to compute new_remaining off the persisted registry —
    // a single source of truth, no in-memory math.
    let registry = BlockRegistry::load(&blocks_path).unwrap_or_default();
    let new_remaining = registry.aggregate_remaining(node_id, &effective_prefix);

    Ok(Some(AutoClaimOutcome::Threshold {
        label,
        previous_remaining,
        new_remaining,
    }))
}

/// Claim a first or replacement block when no active block remains.
/// Skip ineligible types and spent pools. With remote sync off or a failed
/// claim, pass a warning to the caller for its ID policy. Roll back failed
/// writes so an unpushed claim cannot collide with another clone's (BUG-372).
/// The allocator rechecks for an active block under the lock on every attempt.
// trace:BUG-1921 STORY-4648 | ai:codex
pub(crate) fn claim_first_block(
    store_path: &std::path::Path,
    node_id: &str,
    type_prefix: &str,
    size: u32,
    warning: &mut Option<String>,
) -> Result<Option<AutoClaimOutcome>> {
    // trace:BUG-2017 | ai:codex — implicit refill is disabled on WORK.
    // A single-hub clone that reaches the hub may claim like the root, and a
    // delegated clone may claim the types its hub holds a pool for.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
    // trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
    if !aida_core::allocation_authority::can_claim_type(store_path, type_prefix) {
        return Ok(None);
    }

    use aida_core::BlockRegistry;

    if !is_auto_alloc_prefix(type_prefix) {
        return Ok(None);
    }
    let blocks_path = store_path.join("registry").join("blocks.yaml");
    let has_remote = aida_core::allocation_authority::claim_authority(store_path)
        .is_ok_and(|a| aida_core::git_ops::has_remote(store_path, a.remote()));

    // trace:TASK-1930 | ai:agy — A1 lock order: store_write_lock -> blocks.lock,
    // and never hold blocks.lock across network pull/push in auto_allocate_block_inner.
    let reason = aida_core::db::with_store_write_lock(store_path, || {
        BlockRegistry::with_dispense_lock(&blocks_path, || {
            let registry = BlockRegistry::load(&blocks_path).unwrap_or_default();
            if registry
                .find_active_block_or_global(node_id, type_prefix)
                .is_some()
            {
                return Ok(None);
            }
            let used_up = registry
                .blocks
                .iter()
                .any(|b| b.node_id == node_id && b.type_prefix.eq_ignore_ascii_case(type_prefix));
            Ok(Some(if used_up {
                BlockClaimReason::OnUsedUp
            } else {
                BlockClaimReason::OnFirstAdd
            }))
        })
    })?;
    let Some(reason) = reason else {
        return Ok(None);
    };
    if has_remote && add_remote_sync_disabled() {
        *warning = Some(format!(
            "{} No {} id block for this clone and remote sync is off. Run `aida db block claim --type {} --size 100` online \
             for short ids.",
            crate::glyph(crate::glyphs::Glyph::Warning).yellow().bold(),
            type_prefix,
            crate::shell_quote(type_prefix),
        ));
        return Ok(None);
    }

    let pre_head = aida_core::git_ops::head_sha(store_path).ok();
    let email = aida_core::git_ops::git_config_get("user.email").ok();
    let hn = hostname();
    let mut taken_back = false;
    let claimed = auto_allocate_block_inner(
        store_path,
        node_id,
        &hn,
        email.as_deref(),
        type_prefix,
        size,
        reason,
        &mut taken_back,
    );
    let label = match claimed {
        Ok(Some(label)) => label,
        Ok(None) => return Ok(None),
        Err(e) if e.downcast_ref::<PoolExhausted>().is_some() => return Ok(None),
        // Our claim commit and somebody's edit are both still there: stop,
        // clean nothing up. trace:BUG-3085 | ai:claude
        Err(e) if e.downcast_ref::<ClaimRollbackRefused>().is_some() => return Err(e),
        Err(e) => {
            // Taken back already: a clean-up could take a later edit of
            // registry/blocks.yaml. trace:BUG-3085 | ai:claude
            if !taken_back {
                let taken =
                    rollback_unpushed_claim(store_path, pre_head.as_deref(), node_id, type_prefix);
                // A claim that is taken back leaves no record of it.
                // trace:BUG-3086 | ai:claude
                if let Some((label, sha)) = taken {
                    aida_core::allocation_authority::forget_refused_claim(store_path, &label, &sha);
                }
            }
            *warning = Some(format!(
                "{} Could not claim a {} id block ({}). \
                 Run `aida db block claim --type {} --size 100` once online.",
                crate::glyph(crate::glyphs::Glyph::Warning).yellow().bold(),
                type_prefix,
                e.to_string()
                    .lines()
                    .next()
                    .unwrap_or("claim failed")
                    .trim(),
                crate::shell_quote(type_prefix),
            ));
            return Ok(taken_back.then_some(AutoClaimOutcome::TakenBack));
        }
    };
    Ok(Some(if reason == BlockClaimReason::OnUsedUp {
        AutoClaimOutcome::UsedUp(label)
    } else {
        AutoClaimOutcome::First(label)
    }))
}

/// Undo a failed first or replacement block claim so no unpushed claim
/// can be dispensed from (BUG-372). Two steps:
///
/// 1. Drop the claim commit, but only when HEAD is *this* node's lazy
///    claim for `type_prefix` and is not reachable from `origin/<branch>`.
///    A rejected push's retry pulls the remote tip, which can be another
///    clone's claim commit with the same shape; a commit that came from
///    the remote is never reset.
/// 2. Always unstage `registry/blocks.yaml` and restore it from HEAD. The
///    allocator saves the file before `git add`/`git commit`, so a failure
///    there (index lock, signing, a hook) leaves the claim on disk with
///    HEAD unchanged; the restore removes it either way.
///
/// Every other file in the store worktree is left untouched. Returns the
/// label and commit of the claim when step 1 took it out of HEAD's history.
// trace:BUG-1921 | ai:claude
fn rollback_unpushed_claim(
    store_path: &std::path::Path,
    pre_head: Option<&str>,
    node_id: &str,
    type_prefix: &str,
) -> Option<(String, String)> {
    let mut taken = None;
    let blocks_path = store_path.join("registry").join("blocks.yaml");
    // trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
    let claim_remote = aida_core::allocation_authority::claim_authority(store_path)
        .map(|a| a.remote().to_string())
        .unwrap_or_else(|_| "origin".to_string());
    // trace:TASK-1930 | ai:agy — A1 lock order: store_write_lock -> blocks.lock.
    let _ = aida_core::db::with_store_write_lock(store_path, || -> Result<()> {
        aida_core::BlockRegistry::with_dispense_lock(&blocks_path, || -> Result<()> {
            let git = |args: &[&str]| {
                aida_core::git_ops::host_git_command(store_path)
                    .args(args)
                    .output()
            };
            let head = aida_core::git_ops::head_sha(store_path).ok();
            let head_moved = match (head.as_deref(), pre_head) {
                (Some(h), Some(p)) => h.trim() != p.trim(),
                _ => false,
            };
            if head_moved {
                let subject = git(&["log", "-1", "--format=%s"])
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                // The claim's label, `TYPE-first..last`, when HEAD is ours.
                // trace:BUG-3086 | ai:claude
                let our_claim = [("first", "first add"), ("replacement", "exhaustion")]
                    .iter()
                    .find_map(|(kind, when)| {
                        let rest = subject.strip_prefix(&format!("chore(registry): claim {kind} "));
                        let label =
                            rest?.strip_suffix(&format!(" for node {node_id} on {when}"))?;
                        label
                            .starts_with(&format!("{type_prefix}-"))
                            .then_some(label)
                    });
                let branch = aida_core::git_ops::current_branch(store_path)
                    .unwrap_or_else(|_| "aida-store".to_string());
                let from_remote = git(&[
                    "merge-base",
                    "--is-ancestor",
                    "HEAD",
                    &format!("refs/remotes/{}/{}", claim_remote, branch),
                ])
                .map(|o| o.status.success())
                .unwrap_or(false);
                if let (Some(label), false, Some(sha)) = (our_claim, from_remote, head.as_deref()) {
                    let _ = git(&["reset", "--mixed", "-q", "HEAD~1"]);
                    // Taken back only when the claim is not in HEAD's history.
                    // trace:BUG-3086 | ai:claude
                    let gone = git(&["merge-base", "--is-ancestor", sha.trim(), "HEAD"])
                        .is_ok_and(|o| o.status.code() == Some(1));
                    taken = gone.then(|| (label.to_string(), sha.trim().to_string()));
                }
            }
            let _ = git(&["reset", "-q", "HEAD", "--", "registry/blocks.yaml"]);
            let _ = git(&["checkout", "HEAD", "--", "registry/blocks.yaml"]);
            Ok(())
        })
    });
    taken
}

#[cfg(test)]
#[path = "tests/block_allocation_reader_tests.rs"]
mod block_allocation_reader_tests;

#[cfg(test)]
#[path = "tests/merge_contiguous_blocks_tests.rs"]
mod merge_contiguous_blocks_tests;

// trace:BUG-2194 | ai:claude
#[cfg(all(test, unix))]
#[path = "tests/bug_2194_rollback_caller_tests.rs"]
mod bug_2194_rollback_caller_tests;

#[cfg(test)]
mod task_1930_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    // trace:TASK-1930 | ai:agy
    fn task_1930_block_claim_and_doctor_writers_obey_a1_and_preserve_concurrent_updates() {
        let dir = tempfile::tempdir().unwrap();
        let project_root = dir.path().join("proj");
        let store_path = project_root.join(".aida-store");
        let origin_path = dir.path().join("origin.git");
        std::fs::create_dir_all(project_root.join(".aida")).unwrap();
        std::fs::write(
            project_root.join(".aida/config.toml"),
            "[id_format]\ncounter_scope = \"per_type\"\n",
        )
        .unwrap();

        assert!(std::process::Command::new("git")
            .args(["init", "--bare", origin_path.to_str().unwrap()])
            .status()
            .unwrap()
            .success());
        aida_core::git_ops::init(&store_path).unwrap();
        aida_core::git_ops::configure_user(&store_path, "Test", "test@example.com").unwrap();
        assert!(std::process::Command::new("git")
            .current_dir(&store_path)
            .args(["remote", "add", "origin", origin_path.to_str().unwrap()])
            .status()
            .unwrap()
            .success());

        // trace:BUG-2017 | ai:codex — this allocation-lock fixture explicitly models HOME.
        let common = aida_core::allocation_authority::common_dir(&store_path).unwrap();
        std::fs::write(
            common.join(aida_core::allocation_authority::CONFIG_FILE),
            "version=1\nauthoritative=true\n",
        )
        .unwrap();
        // Seed node registry (`n1` registered, `n_stale` unregistered) and blocks.yaml.
        let nodes_path = store_path.join("registry").join("nodes.toml");
        let mut nodes = aida_core::NodeRegistry::default();
        nodes.nodes.push(aida_core::node::NodeRegistryEntry {
            id: "n1".into(),
            user_id: 1,
            hostname: "host".into(),
            email: None,
            clone_path: None,
            name: Some("node-1".into()),
            user: Some("tester".into()),
            registered: chrono::Utc::now(),
            retired_at: None,
        });
        nodes.save(&nodes_path).unwrap();
        let node_cfg = aida_core::NodeConfig {
            node_id: "n1".into(),
            user_id: 1,
            hostname: "host".into(),
            email: None,
            name: Some("node-1".into()),
            user: Some("tester".into()),
            registered_at: chrono::Utc::now(),
        };
        node_cfg
            .save(&store_path.join(".aida").join("node.toml"))
            .unwrap();

        let blocks_path = store_path.join("registry").join("blocks.yaml");
        let mut reg = aida_core::BlockRegistry::default();
        reg.blocks.push(aida_core::AgreedIdBlock {
            node_id: "n1".into(),
            owner: "tester".into(),
            hostname: "host".into(),
            type_prefix: "TASK".into(),
            range_start: 1,
            range_end: 100,
            next: 10,
            allocated_at: chrono::Utc::now(),
            pool_id: None,
        });
        reg.blocks.push(aida_core::AgreedIdBlock {
            node_id: "n_stale".into(),
            owner: "ghost".into(),
            hostname: "host".into(),
            type_prefix: "BUG".into(),
            range_start: 101,
            range_end: 200,
            next: 105,
            allocated_at: chrono::Utc::now(),
            pool_id: None,
        });
        reg.save(&blocks_path).unwrap();

        // Seed two requirements where r1 has a dangling relationship to a missing UUID.
        let objects_root = store_path.join("objects");
        let mut r1 = aida_core::Requirement::new("Title 1".into(), "Desc 1".into());
        r1.spec_id = Some("TASK-1".into());
        r1.relationships.push(aida_core::Relationship {
            rel_type: aida_core::RelationshipType::References,
            target_id: uuid::Uuid::new_v4(),
            created_at: None,
            created_by: None,
        });
        aida_core::object_store::write_object(&objects_root, &r1).unwrap();

        aida_core::git_ops::add(&store_path, &["registry", "objects"]).unwrap();
        aida_core::git_ops::commit(&store_path, "seed store").unwrap();
        let branch = aida_core::git_ops::current_branch(&store_path).unwrap();
        assert!(aida_core::git_ops::push(&store_path, "origin", &branch).unwrap());

        // 1. Barrier test: handle_block_command(BlockCommand::Claim) waits on store_write_lock
        // and obeys A1 lock order (store_write_lock -> blocks.lock).
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let store_holder = store_path.clone();
        let holder = std::thread::spawn(move || {
            aida_core::db::with_store_write_lock(&store_holder, || -> Result<()> {
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        });
        locked_rx.recv().unwrap();

        let before_contended = aida_core::db::store_write_lock_contended_for(&store_path);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let store_claim = store_path.clone();
        let claimer = std::thread::spawn(move || {
            handle_block_command(
                &BlockCommand::Claim {
                    r#type: "FR".into(),
                    size: 50,
                },
                &store_claim,
            )
            .unwrap();
            done_tx.send(()).unwrap();
        });

        let wait_start = Instant::now();
        while aida_core::db::store_write_lock_contended_for(&store_path) <= before_contended {
            assert!(
                wait_start.elapsed() < Duration::from_secs(10),
                "timed out waiting for BlockCommand::Claim to contend on store_write_lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            done_rx.try_recv().is_err(),
            "BlockCommand::Claim must block while store_write_lock is held"
        );
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        claimer.join().unwrap();

        // 2. Doctor stale-snapshot preservation: simulate a concurrent `aida add`
        // advancing `n1`'s `next` from 10 -> 11 and editing `r1.title` on disk before
        // the doctor repair functions run.
        aida_core::db::with_store_write_lock(&store_path, || {
            aida_core::BlockRegistry::with_dispense_lock(&blocks_path, || {
                let mut current = aida_core::BlockRegistry::load(&blocks_path)?;
                let (dispensed, _) = current.dispense("n1", "TASK").unwrap();
                assert_eq!(dispensed, "TASK-10");
                current.save(&blocks_path)?;
                Ok(())
            })
        })
        .unwrap();
        let mut r1_concurrent =
            aida_core::object_store::read_object(&objects_root, "TASK-1").unwrap();
        r1_concurrent.title = "Title 1 edited concurrently".into();
        aida_core::object_store::write_object(&objects_root, &r1_concurrent).unwrap();

        // Run doctor_tombstone_stale_blocks_in_store and doctor_repair_dangling_relationships_in_store.
        let tombstoned =
            crate::db_block::doctor_tombstone_stale_blocks_in_store(&store_path, None).unwrap();
        assert_eq!(tombstoned, 1);
        let after_blocks = aida_core::BlockRegistry::load(&blocks_path).unwrap();
        let n1_block = after_blocks
            .blocks
            .iter()
            .find(|b| b.node_id == "n1" && b.type_prefix == "TASK")
            .unwrap();
        assert_eq!(
            n1_block.next, 11,
            "doctor_tombstone_stale_blocks_in_store must preserve concurrent dispense next=11"
        );
        let stale_block = after_blocks
            .blocks
            .iter()
            .find(|b| b.node_id == "n_stale")
            .unwrap();
        assert!(stale_block.is_exhausted());

        let repaired =
            crate::db_block::doctor_repair_dangling_relationships_in_store(&store_path, None)
                .unwrap();
        assert_eq!(repaired, 1);
        let r1_after = aida_core::object_store::read_object(&objects_root, "TASK-1").unwrap();
        assert_eq!(
            r1_after.title, "Title 1 edited concurrently",
            "doctor_repair_dangling_relationships_in_store must preserve concurrent spec edits"
        );
        assert!(r1_after.relationships.is_empty());

        // 3. Run doctor_migrate_counter_scope_in_store after another concurrent block
        // claim raises `highest_end` to 500; migration must allocate above 500 (501..600).
        aida_core::db::with_store_write_lock(&store_path, || {
            aida_core::BlockRegistry::with_dispense_lock(&blocks_path, || {
                let mut current = aida_core::BlockRegistry::load(&blocks_path)?;
                current.claim_block_with_floor(
                    "n2".into(),
                    "other".into(),
                    "host2".into(),
                    "STORY".into(),
                    100,
                    400,
                );
                current.save(&blocks_path)?;
                Ok(())
            })
        })
        .unwrap();
        let (mig_start, mig_end) = crate::db_block::doctor_migrate_counter_scope_in_store(
            &project_root,
            &store_path,
            "n1",
            100,
            None,
        )
        .unwrap();
        assert_eq!(
            (mig_start, mig_end),
            (501, 600),
            "doctor_migrate_counter_scope_in_store must re-read blocks.yaml inside lock and start above fresh highest_end=500"
        );
    }
}

// trace:BUG-2501 | ai:codex
#[cfg(test)]
mod dirty_pull_tests {
    #[test]
    fn dirty_store_refuses_block_pull() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        let remote = dir.path().join("remote.git");
        let git = |args: &[&str]| {
            let out = crate::test_git::git_command()
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        aida_core::git_ops::init(&repo).unwrap();
        aida_core::git_ops::configure_user(&repo, "Test", "test@example.com").unwrap();
        std::fs::write(repo.join("seed"), "seed").unwrap();
        aida_core::git_ops::add(&repo, &["seed"]).unwrap();
        aida_core::git_ops::commit(&repo, "seed").unwrap();
        git(&["init", "--bare", remote.to_str().unwrap()]);
        git(&["remote", "add", "origin", remote.to_str().unwrap()]);
        let branch = aida_core::git_ops::current_branch(&repo).unwrap();
        assert!(aida_core::git_ops::push(&repo, "origin", &branch).unwrap());
        let head = aida_core::git_ops::head_sha(&repo).unwrap();
        std::fs::write(repo.join("seed"), "pending").unwrap();
        let error = super::pull_unless_refused(&repo, "origin", &branch).unwrap_err();
        assert!(
            aida_core::git_ops::is_dirty_store_refusal(&error),
            "{error:#}"
        );
        assert_eq!(aida_core::git_ops::head_sha(&repo).unwrap(), head);
        assert_eq!(
            std::fs::read_to_string(repo.join("seed")).unwrap(),
            "pending"
        );
    }
}

/// Re-load canonical objects under `store_write_lock` and strip any relationship
/// whose `target_id` does not resolve to an existing requirement in the store
/// (and, when `confirmed_edges` is `Some`, belongs to the user-confirmed preview set).
// trace:TASK-1930 trace:TASK-1981 | ai:agy
pub(crate) fn doctor_repair_dangling_relationships_in_store(
    store_path: &std::path::Path,
    confirmed_edges: Option<
        &std::collections::HashSet<(uuid::Uuid, uuid::Uuid, aida_core::RelationshipType)>,
    >,
) -> Result<usize> {
    let objects_root = store_path.join("objects");
    let mut fixed = 0usize;
    let mut stripped_edges = 0usize;
    aida_core::db::with_store_write_lock(store_path, || -> Result<()> {
        let fresh_reqs = aida_core::object_store::load_all_objects(&objects_root)?;
        let fresh_uuids: std::collections::HashSet<uuid::Uuid> =
            fresh_reqs.iter().map(|r| r.id).collect();
        for mut req in fresh_reqs {
            let prior = req.clone(); // trace:STORY-1674 | ai:codex
            let req_id = req.id;
            let before = req.relationships.len();
            req.relationships.retain(|r| {
                if fresh_uuids.contains(&r.target_id) {
                    return true;
                }
                match confirmed_edges {
                    Some(confirmed) => {
                        !confirmed.contains(&(req_id, r.target_id, r.rel_type.clone()))
                    }
                    None => false,
                }
            });
            if req.relationships.len() != before {
                stripped_edges += before - req.relationships.len();
                aida_core::provenance::stamp_write(
                    &mut req,
                    Some(&prior),
                    &aida_core::provenance::WriteContext::capture(),
                )?;
                aida_core::object_store::write_object(&objects_root, &req)?;
                fixed += 1;
            }
        }
        if fixed > 0 {
            let _ = aida_core::git_ops::add(store_path, &["objects"]);
            let _ = aida_core::git_ops::commit(
                store_path,
                &format!(
                    "chore(repair): strip {} dangling relationship target(s)",
                    stripped_edges
                ),
            );
        }
        Ok(())
    })?;
    Ok(fixed)
}

/// Acquire `store_write_lock -> blocks.lock`, re-load `blocks.yaml` and
/// `nodes.toml`, and tombstone any active block whose `node_id` is absent from
/// `nodes.toml` (and, when `confirmed_blocks` is `Some`, belongs to the
/// user-confirmed preview set).
// trace:TASK-1930 trace:TASK-1981 | ai:agy
pub(crate) fn doctor_tombstone_stale_blocks_in_store(
    store_path: &std::path::Path,
    confirmed_blocks: Option<&std::collections::HashSet<(String, String, u32, u32)>>,
) -> Result<usize> {
    use aida_core::{BlockRegistry, NodeRegistry};
    let blocks_path = store_path.join("registry").join("blocks.yaml");
    let nodes_path = store_path.join("registry").join("nodes.toml");
    aida_core::db::with_store_write_lock(store_path, || {
        aida_core::BlockRegistry::with_dispense_lock(&blocks_path, || -> Result<usize> {
            let mut fresh_blocks = BlockRegistry::load(&blocks_path)?;
            let fresh_nodes = NodeRegistry::load(&nodes_path).unwrap_or_default();
            let fresh_registered: std::collections::HashSet<String> =
                fresh_nodes.nodes.iter().map(|n| n.id.clone()).collect();
            let mut tombstoned = 0usize;
            for b in &mut fresh_blocks.blocks {
                if !fresh_registered.contains(&b.node_id)
                    && !b.is_exhausted()
                    && confirmed_blocks.is_none_or(|confirmed| {
                        confirmed.contains(&(
                            b.node_id.clone(),
                            b.type_prefix.clone(),
                            b.range_start,
                            b.range_end,
                        ))
                    })
                {
                    b.next = b.range_end + 1;
                    tombstoned += 1;
                }
            }
            if tombstoned > 0 {
                fresh_blocks.save(&blocks_path)?;
                let _ = aida_core::git_ops::add(store_path, &["registry/blocks.yaml"]);
                let _ = aida_core::git_ops::commit(
                    store_path,
                    &format!(
                        "chore(registry): tombstone {} stale block(s) (no node owner)",
                        tombstoned
                    ),
                );
            }
            Ok(tombstoned)
        })
    })
}

/// Acquire `store_write_lock -> blocks.lock`, re-load `blocks.yaml` and
/// `config.toml`, exhaust `node_id`'s active per-type blocks (intersected with
/// `confirmed_blocks` when `Some`), claim a new `*` global block above the fresh
/// `highest_end`, update `config.toml`, and commit.
// trace:TASK-1930 trace:TASK-1981 | ai:agy
pub(crate) fn doctor_migrate_counter_scope_in_store(
    project_root: &std::path::Path,
    store_path: &std::path::Path,
    node_id: &str,
    new_block_size: u32,
    confirmed_blocks: Option<&std::collections::HashSet<(String, u32, u32)>>,
) -> Result<(u32, u32)> {
    use aida_core::BlockRegistry;
    let blocks_path = store_path.join("registry").join("blocks.yaml");
    let config_path = project_root.join(".aida").join("config.toml");
    aida_core::db::with_store_write_lock(store_path, || {
        aida_core::BlockRegistry::with_dispense_lock(&blocks_path, || -> Result<(u32, u32)> {
            if read_id_counter_scope(project_root) == aida_core::IdCounterScope::Global {
                anyhow::bail!("already on global counter_scope — nothing to migrate");
            }
            let mut fresh_registry = BlockRegistry::load(&blocks_path)?;
            // Migration changes the node's entire allocation policy. Refuse a
            // new unconfirmed active block rather than leave it usable under
            // the new scope. trace:TASK-1981 | ai:codex
            if confirmed_blocks.is_some_and(|confirmed| {
                fresh_registry.blocks.iter().any(|b| {
                    b.node_id == node_id
                        && !b.is_exhausted()
                        && !confirmed.contains(&(b.type_prefix.clone(), b.range_start, b.range_end))
                })
            }) {
                anyhow::bail!("active blocks changed since confirmation; rerun counter migration");
            }

            if !fresh_registry.blocks.iter().any(|b| {
                b.node_id == node_id
                    && !b.is_exhausted()
                    && confirmed_blocks.is_none_or(|confirmed| {
                        confirmed.contains(&(b.type_prefix.clone(), b.range_start, b.range_end))
                    })
            }) {
                anyhow::bail!(
                    "node {} has no active per-type blocks in blocks.yaml — \
                     either already migrated, or this clone hasn't been initialized",
                    node_id
                );
            }
            let fresh_highest_end: u32 = fresh_registry
                .blocks
                .iter()
                .map(|b| b.range_end)
                .max()
                .unwrap_or(0);
            fresh_registry.next_range("*", new_block_size, fresh_highest_end)?;
            for b in fresh_registry.blocks.iter_mut() {
                if b.node_id == node_id
                    && !b.is_exhausted()
                    && confirmed_blocks.is_none_or(|confirmed| {
                        confirmed.contains(&(b.type_prefix.clone(), b.range_start, b.range_end))
                    })
                {
                    b.next = b.range_end + 1;
                }
            }
            let owner = aida_core::git_ops::git_config_get("user.email")
                .ok()
                .or_else(|| std::env::var("USER").ok())
                .unwrap_or_else(|| "unknown".to_string());
            let claimed = fresh_registry.claim_block_with_floor(
                node_id.to_string(),
                owner,
                hostname(),
                aida_core::IdCounterScope::GLOBAL_TYPE_PREFIX.to_string(),
                new_block_size,
                fresh_highest_end,
            );
            let claimed_start = claimed.range_start;
            let claimed_end = claimed.range_end;
            fresh_registry.save(&blocks_path)?;

            // Update config.toml — preserve the file by line-rewriting; if
            // counter_scope already exists (it shouldn't given the early check),
            // overwrite. Otherwise append after the [id_format] section.
            update_config_counter_scope(&config_path, "global")?;

            // Stage + commit the registry change. The lease symlink in the
            // session worktree means `git -C <store_path>` operates on the
            // shared orphan branch.
            let _ = aida_core::git_ops::add(store_path, &["registry/blocks.yaml"]);
            let _ = aida_core::git_ops::commit(
                store_path,
                &format!(
                    "chore(registry): migrate node {} to global counter (*-{}..{})",
                    node_id, claimed_start, claimed_end
                ),
            );
            Ok((claimed_start, claimed_end))
        })
    })
}

/// Update the `[id_format] counter_scope` value in config.toml. Adds the
/// line if missing, replaces it in-place if present. Preserves the rest
/// of the file (comments, other keys, formatting).
pub(crate) fn update_config_counter_scope(
    config_path: &std::path::Path,
    new_value: &str,
) -> Result<()> {
    let content = std::fs::read_to_string(config_path)?;
    let mut lines: Vec<String> = content.lines().map(|s| s.to_string()).collect();
    let mut in_id_format = false;
    let mut last_id_format_line: Option<usize> = None;
    let mut replaced = false;
    for (i, line) in lines.iter_mut().enumerate() {
        let trimmed_owned: String = line.trim().to_string();
        if trimmed_owned.starts_with('[') {
            in_id_format = trimmed_owned == "[id_format]";
            if in_id_format {
                last_id_format_line = Some(i);
            }
            continue;
        }
        if in_id_format && trimmed_owned.starts_with("counter_scope") {
            // trace:BUG-1650 | ai:claude
            *line = format!(
                "counter_scope = {}",
                aida_core::toml_quote::toml_string(new_value)
            );
            replaced = true;
        }
        if in_id_format && !trimmed_owned.is_empty() && !trimmed_owned.starts_with('#') {
            last_id_format_line = Some(i);
        }
    }
    if !replaced {
        // Insert after the last line of the [id_format] section.
        let insert_at = last_id_format_line.map(|i| i + 1);
        let new_line = format!(
            "counter_scope = {}",
            aida_core::toml_quote::toml_string(new_value)
        );
        match insert_at {
            Some(idx) => lines.insert(idx, new_line),
            None => {
                // No [id_format] section found — append both header and value.
                lines.push(String::new());
                lines.push("[id_format]".to_string());
                lines.push(new_line);
            }
        }
    }
    // trace:STORY-1741 | ai:claude
    aida_core::write_config_atomic(config_path, lines.join("\n") + "\n")?;
    Ok(())
}
