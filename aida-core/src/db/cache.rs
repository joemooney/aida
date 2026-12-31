//! SQLite cache projection for the git-canonical store.
//!
//! Per EPIC-1-001 / docs/plans/2026-05-02-git-canonical-storage.md:
//! the git orphan store is the source of truth. This module maintains a
//! rebuildable SQLite read cache used for fast list/filter/search queries.
//! It is never authoritative — drop and rebuild any time.
//!
//! trace:EPIC-1-001 | ai:claude

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;

use super::cache_binding::CacheBinding;
pub use super::cache_lock::{cache_lock_info_path, read_cache_lock_info, CacheLockInfo};
use super::cache_lock::{
    clear_dead_owner_lock_info_at, enrich_cache_lock_error, observe_lock_info_file,
    remove_lock_info_at, touch_own_lock_info_at, write_lock_info_at,
};
use crate::models::{Relationship, RelationshipType, Requirement, RequirementsStore};
use std::collections::{HashMap, HashSet};

static FALLBACK_NOTE_EMITTED: AtomicBool = AtomicBool::new(false);

fn note_cache_fallback(original: &Path, fallback: &Path) {
    if !FALLBACK_NOTE_EMITTED.swap(true, Ordering::Relaxed) {
        // trace:TASK-1739 | ai:antigravity
        super::cache_refresh::emit_cache_note(format!(
            "note: the AIDA cache at {} is not writable; using a private fallback cache at {}",
            original.display(),
            fallback.display()
        ));
    }
}

/// Lightweight projection of a Requirement, sourced from the cache rather
/// than from canonical YAML. Contains just the fields needed for list /
/// filter / search views — heavy fields (history, comments, relationships,
/// custom_fields, etc.) live in the YAML file and require a full record
/// fetch via `GitBackend::get_requirement` if needed.
#[derive(Debug, Clone)]
pub struct RequirementSummary {
    pub id: Uuid,
    pub spec_id: Option<String>,
    pub agreed_id: Option<String>,
    pub title: String,
    pub description: String,
    pub status: String,
    pub priority: String,
    pub owner: String,
    /// Team-member this spec is assigned to; None when unassigned. trace:STORY-639 | ai:claude
    pub assignee: Option<String>,
    pub feature: String,
    pub req_type: String,
    pub tags: Vec<String>,
    pub created_at: String,
    pub modified_at: String,
    pub archived: bool,
    /// ISO RFC3339 timestamp; None when not archived. trace:STORY-441 | ai:claude
    pub archived_at: Option<String>,
    /// Whether the spec carries the deferred view-flag. trace:STORY-584 | ai:claude
    pub deferred: bool,
    /// ISO RFC3339 timestamp; None when not deferred. trace:STORY-584 | ai:claude
    pub deferred_at: Option<String>,
    /// Free-text revisit trigger; None when not set. trace:STORY-584 | ai:claude
    pub deferred_until: Option<String>,
    pub deferred_reason: Option<String>,
    /// Inbound edge count — deterministic local centrality. trace:STORY-632 | ai:claude
    pub in_degree: u32,
    /// Outbound edge count. trace:STORY-632 | ai:claude
    pub out_degree: u32,
    /// Type-weighted combined heft score (inbound + outbound). trace:STORY-632 | ai:claude
    pub heft: u32,
    /// Whether this spec has an incomplete BlockedBy edge (a blocker that hasn't
    /// reached Completed, or a dangling blocker). Projected into the cache so
    /// `aida list --blocked` / the `blocked` JSON field read the cache instead of
    /// a full backend.load() — same rebuildable-projection contract as the
    /// degree fields. trace:TASK-902 | ai:claude
    pub blocked: bool,
    /// Whether this spec carries a still-pending DecisionRequest (an unanswered
    /// `aida questions` gate). Projected into the cache so the `aida status
    /// --full` decision-inbox count reads the cache instead of a full
    /// `backend.load()` over every object. Per-row fact (unlike the graph-derived
    /// `blocked`), so authoritative after any single-row upsert as well as a full
    /// rebuild.
    // trace:TASK-1065 | ai:claude
    pub has_pending_decision: bool,
    /// The advisor's bless-time execution-mode classification (lowercase token:
    /// drain|drive|guided|operator|decide); None = ungroomed.
    // trace:STORY-776 | ai:claude
    pub execution_mode: Option<String>,
    /// The optional first-class numeric weight/score projected from the
    /// canonical YAML `weight` field; None = unset.
    // trace:FR-283 | ai:claude
    pub weight: Option<f64>,
    /// The multi-repo origin dimension ("repo" or "repo/component", ADR-12)
    /// projected from the canonical YAML `origin` field; None = single-repo.
    // trace:STORY-634 | ai:claude
    pub origin: Option<String>,
    /// The real completion timestamp (STORY-86's `completed_at`, stamped by
    /// the Done->Completed auto-bump), projected from the canonical YAML so
    /// `aida list --sort completed` orders on actual completion time instead
    /// of the `modified_at` stand-in. None when not yet completed.
    // trace:TASK-1474 | ai:claude
    pub completed_at: Option<String>,
    pub yaml_path: String,
}

/// STORY-632: deterministic local graph-centrality of a single spec, derived
/// from the relationship graph and materialized in the cache (never in YAML).
///
/// `in_degree` and `out_degree` are tracked SEPARATELY on purpose — they mean
/// different things: high inbound = foundational / load-bearing heft (specs
/// that reference or depend on this one); high outbound = coupling / complexity
/// (this spec reaching out to many others, often just a big epic). v1 is RAW
/// LOCAL degree (direct edges only — not transitive, no PageRank).
///
/// `heft` is a type-weighted combined score: each inbound + outbound edge
/// contributes `edge_weight(rel_type)` (see the static lookup table). A
/// `blocked-by`/`blocks` edge carries more heft than a bare `references`.
/// trace:STORY-632 | ai:claude
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Degrees {
    /// Count of inbound edges (other specs whose relationships target this one).
    pub in_degree: u32,
    /// Count of this spec's own outbound edges.
    pub out_degree: u32,
    /// Type-weighted combined score over inbound + outbound edges.
    pub heft: u32,
}

/// Static `RelationshipType -> weight` lookup for the type-weighted heft score
/// (STORY-632). NOT a field on `Relationship` (the operator resolved the fork on
/// 2026-06-15: type-weighting is a small table, not per-edge state). A
/// blocks/blocked-by edge is the heaviest signal of structural importance; a
/// duplicate carries none. trace:STORY-632 | ai:claude
pub fn edge_weight(rel_type: &RelationshipType) -> u32 {
    match rel_type {
        RelationshipType::BlockedBy | RelationshipType::Blocks => 3,
        RelationshipType::Parent | RelationshipType::Child => 2,
        RelationshipType::Verifies | RelationshipType::VerifiedBy => 1,
        // trace:TASK-1176 | ai:claude — a supersede edge is real lineage
        // (which spec now governs), weighted like a parent/child link.
        RelationshipType::SupersededBy | RelationshipType::Supersedes => 2,
        RelationshipType::References => 1,
        RelationshipType::Duplicate => 0,
        RelationshipType::Custom(_) => 1,
    }
}

/// Compute per-spec in/out degree + type-weighted heft for every requirement in
/// `store`, from the relationship graph. v1 = raw LOCAL degree (direct edges
/// only). Each requirement's outbound edges (`req.relationships`) contribute to
/// its own out_degree, and to the in_degree of each edge's target. Heft sums
/// `edge_weight` over both the inbound and outbound edges incident to a spec.
///
/// Returns a map keyed by requirement UUID. Specs with no edges are absent from
/// the map (callers default to `Degrees::default()` == all-zero).
/// trace:STORY-632 | ai:claude
pub fn compute_degrees(store: &RequirementsStore) -> HashMap<Uuid, Degrees> {
    let mut degrees: HashMap<Uuid, Degrees> = HashMap::new();
    for req in &store.requirements {
        for rel in &req.relationships {
            let w = edge_weight(&rel.rel_type);
            // Outbound edge from `req`.
            let src = degrees.entry(req.id).or_default();
            src.out_degree += 1;
            src.heft += w;
            // Inbound edge to the target.
            let dst = degrees.entry(rel.target_id).or_default();
            dst.in_degree += 1;
            dst.heft += w;
        }
    }
    degrees
}

/// Out-degree-only computation for a single spec's own relationships, used by
/// the single-row write-through path (`upsert_requirement`) which has no view of
/// the wider graph. The inbound axis of an upserted row is preserved from the
/// prior cache row (a neighbor's edge change still requires a full
/// `aida cache rebuild` to re-derive — same rebuildable-projection contract as
/// the rest of the cache). trace:STORY-632 | ai:claude
fn own_outbound(relationships: &[Relationship]) -> (u32, u32) {
    let mut out_degree = 0u32;
    let mut heft = 0u32;
    for rel in relationships {
        out_degree += 1;
        heft += edge_weight(&rel.rel_type);
    }
    (out_degree, heft)
}

/// TASK-902: compute the set of requirement UUIDs that have an incomplete
/// BlockedBy edge, over the WHOLE store. A spec is "blocked" when any of its
/// BlockedBy targets hasn't reached Completed (or is a dangling edge) — exactly
/// `pickability::blocked_by_incomplete`, the same predicate the CLI's
/// `--blocked` overlay used to run inline against a full `backend.load()`.
/// Computing it once over the loaded store and materializing it into the cache
/// lets `aida list --blocked` read the cache like every other filter.
///
/// Like degree/heft, this is authoritative only after a full rebuild: it depends
/// on each blocker's status, so a status flip on a blocker changes its
/// dependents' blocked flag — captured on the next rebuild, same
/// rebuildable-projection contract. trace:TASK-902 | ai:claude
pub fn compute_blocked(store: &RequirementsStore) -> HashSet<Uuid> {
    store
        .requirements
        .iter()
        .filter(|req| crate::pickability::blocked_by_incomplete(req, store))
        .map(|req| req.id)
        .collect()
}

/// Compute each EPIC's derived (read-only rollup) status over the WHOLE store,
/// returned as a map of epic UUID -> the cache's `status` string form (the same
/// `format!("{:?}", status)` projection `insert_one` uses, so the override is
/// byte-compatible with the existing `idx_cache_status` filter).
///
/// Only epics whose rollup yields a status are present; an epic with no children
/// or whose only children are Rejected is absent (the caller keeps the stored
/// status). Like degree/heft/blocked this is a whole-graph fact, authoritative
/// after a full rebuild.
// trace:BUG-626 | ai:claude
pub fn compute_epic_statuses(store: &RequirementsStore) -> HashMap<Uuid, String> {
    // trace:BUG-2481 | ai:codex
    let epics: Vec<_> = store
        .requirements
        .iter()
        .filter(|req| req.req_type == crate::models::RequirementType::Epic)
        .filter(|req| !crate::rollup::is_terminal_epic_status(&req.status))
        .map(|req| req.id)
        .collect();
    crate::graph_walk::child_status_rollups(store, &epics)
        .into_iter()
        .filter_map(|(id, rollup)| {
            crate::rollup::derive_epic_status_from_rollup(&rollup)
                .map(|status| (id, format!("{status:?}")))
        })
        .collect()
}

/// The status the git-canonical store projects for one spec — the stored
/// status, except for an EPIC, whose status is the read-only rollup of its
/// children ([`crate::rollup::derive_epic_status`], which itself honors a
/// terminal force-close). This is the single definition of "what the cache's
/// `status` column SHOULD hold" and is shared by the rebuild projection and the
/// divergence sweep so the two can never disagree about what correct means.
// trace:BUG-771 | ai:claude
pub fn expected_cache_status(store: &RequirementsStore, req: &Requirement) -> String {
    let status = if req.req_type == crate::models::RequirementType::Epic {
        crate::rollup::derive_epic_status(store, req.id).unwrap_or_else(|| req.status.clone())
    } else {
        req.status.clone()
    };
    format!("{status:?}")
}

/// One spec whose CACHED status disagrees with the status the git-canonical
/// store projects for it.
///
/// Status drift is the most dangerous cache lie: it makes closed work look open
/// (an advisor decomposes a Rejected epic) and open work look closed. Unlike
/// HEAD-SHA staleness — which the read path already self-heals — a row that
/// disagrees while the cache and store HEADs MATCH is silent, so it needs an
/// explicit audit surface (`aida cache verify`).
// trace:BUG-771 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusDivergence {
    /// The spec's UUID.
    pub id: Uuid,
    /// The spec id (`EPIC-7`), or the UUID's string form when unset.
    pub spec_id: String,
    /// Whether the spec is an EPIC — an epic's cached status is the derived
    /// rollup, so a divergence there points at the rollup projection rather
    /// than at a plain stale row.
    pub is_epic: bool,
    /// The status currently in the cache's `status` column.
    pub cached: String,
    /// The status the store projects (see [`expected_cache_status`]).
    pub expected: String,
}

/// Sweep EVERY cached row and compare its `status` column against the status
/// the store projects for the same spec. Returns the divergences, sorted by
/// spec id for a stable report; an empty vec means the projection agrees with
/// git for every spec.
///
/// The comparison deliberately covers archived AND deferred rows (both view
/// flags are orthogonal to status, and a mis-projected archived epic is exactly
/// the shape that hid the original drift). Cached rows with no matching store
/// record are skipped — that is an orphan-row class, not a status lie.
///
/// The caller must pass a store loaded WITHOUT the cache-freshness hook
/// (`backend.inner().load()`), otherwise the load rebuilds the cache first and
/// the sweep can only ever report agreement.
// trace:BUG-771 | ai:claude
pub fn status_divergences(
    cache: &Cache,
    store: &RequirementsStore,
) -> Result<Vec<StatusDivergence>> {
    let expected: HashMap<Uuid, (String, bool)> = store
        .requirements
        .iter()
        .map(|req| {
            (
                req.id,
                (
                    expected_cache_status(store, req),
                    req.req_type == crate::models::RequirementType::Epic,
                ),
            )
        })
        .collect();

    let cached = cache.list_summaries(&ListFilter {
        archive: ArchiveFilter::Both,
        defer: DeferFilter::Both,
        ..Default::default()
    })?;

    let mut out: Vec<StatusDivergence> = cached
        .into_iter()
        .filter_map(|row| {
            let (want, is_epic) = expected.get(&row.id)?;
            if &row.status == want {
                return None;
            }
            Some(StatusDivergence {
                id: row.id,
                spec_id: row.spec_id.clone().unwrap_or_else(|| row.id.to_string()),
                is_epic: *is_epic,
                cached: row.status,
                expected: want.clone(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.spec_id.cmp(&b.spec_id));
    Ok(out)
}

/// Three-way filter for the archive axis. STORY-441 introduces archive as
/// a view-level flag distinct from status — `aida list` defaults to
/// `NonArchivedOnly`, `--archived` flips to `ArchivedOnly`, `--all` is
/// `Both`. trace:STORY-441 | ai:claude
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFilter {
    /// Default: archived rows are hidden from the result.
    #[default]
    NonArchivedOnly,
    /// Only archived rows are returned.
    ArchivedOnly,
    /// Archived and non-archived rows are both returned (the
    /// everything-escape-hatch).
    Both,
}

/// Three-way filter for the defer axis. STORY-584 introduces defer as a
/// view-level flag parallel to archive — `aida list` defaults to
/// `NonDeferredOnly`, `--deferred` flips to `DeferredOnly`, `--all` is `Both`.
/// `NonDeferredOnly` additionally honors the legacy `deferred:*` parking tags
/// (a spec carrying any such tag is treated as deferred for view purposes even
/// when the flag is unset), bridging pre-flag tags onto the new tier.
/// trace:STORY-584 | ai:claude
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DeferFilter {
    /// Default: deferred rows (flag set OR carrying a `deferred:*` tag) are
    /// hidden from the result.
    #[default]
    NonDeferredOnly,
    /// Only deferred rows are returned (flag set OR carrying a `deferred:*` tag).
    DeferredOnly,
    /// Deferred and non-deferred rows are both returned (the
    /// everything-escape-hatch).
    Both,
}

/// SQL fragment matching specs that carry a legacy `deferred:*` parking tag.
/// Tags are stored as a JSON array of strings, so a tag like
/// `deferred:stabilization-first` appears in the column as the substring
/// `"deferred:`. trace:STORY-584 | ai:claude
const DEFER_TAG_LIKE: &str = r#"tags_json LIKE '%"deferred:%'"#;

/// Ordering for cache list queries. STORY-632 adds `Heft` so
/// `aida list --sort heft` surfaces the most-connected (load-bearing) specs
/// first. trace:STORY-632 | ai:claude
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    /// Default: freshest-first by modified_at.
    #[default]
    ModifiedDesc,
    /// Most-connected first by the type-weighted heft score (ties broken by
    /// modified_at DESC).
    HeftDesc,
    /// Heaviest first by the user-set numeric weight/score (ties broken by
    /// modified_at DESC; unweighted rows sort last).
    // trace:FR-283 | ai:claude
    WeightDesc,
    /// Natural numeric order by requirement ID (`FAQ-2` before `FAQ-11`;
    /// agreed ID when present; node-aware IDs after agreed IDs of their
    /// type) — see [`crate::id_order::natural_id_cmp`]. Applied in Rust after
    /// the query (SQLite has no natural collation), then `limit` truncates.
    // trace:TASK-1587 | ai:antigravity
    // trace:STORY-1644 | ai:claude
    IdAsc,
    /// Newest-created first by `created_at` DESC.
    // trace:TASK-1464 | ai:claude
    CreatedDesc,
    /// Most-recently-completed first, ordered on the real `completed_at`
    /// timestamp (STORY-86, stamped by the Done->Completed auto-bump) rather
    /// than `modified_at` — so a post-completion edit (a tag or comment) no
    /// longer reorders the list. A `Completed` row that predates STORY-86 (no
    /// stamped `completed_at`) falls back to `modified_at`, same as
    /// `digest.rs`'s D7 rule. Rows with neither (not Completed) sort last
    /// (SQLite orders NULLs last in DESC). Ties broken by `modified_at` DESC.
    // trace:TASK-1464 trace:TASK-1474 | ai:claude
    CompletedDesc,
}

/// Sort list rows in natural numeric ID order — the one ordering `aida list
/// --sort id` uses on every output surface. The key is the agreed ID when
/// present, else the spec ID, else the UUID.
// trace:STORY-1644 | ai:claude
pub fn sort_summaries_natural_id(rows: &mut Vec<RequirementSummary>) {
    let mut keyed: Vec<(String, RequirementSummary)> = std::mem::take(rows)
        .into_iter()
        .map(|r| {
            let uuid = r.id.to_string();
            let key =
                crate::id_order::list_sort_key(r.agreed_id.as_deref(), r.spec_id.as_deref(), &uuid)
                    .to_string();
            (key, r)
        })
        .collect();
    keyed.sort_by(|(a, _), (b, _)| crate::id_order::natural_id_cmp(a, b));
    rows.extend(keyed.into_iter().map(|(_, r)| r));
}

/// Filter passed to cache list queries. All fields are AND'd together;
/// each field's match semantics are documented inline.
#[derive(Debug, Default, Clone)]
pub struct ListFilter {
    /// Case-insensitive equality match on the cache's status string.
    pub status: Option<String>,
    /// Case-insensitive equality match on req_type (matches the Debug
    /// formatting used during projection — e.g. "Functional", "Bug").
    pub req_type: Option<String>,
    /// Case-insensitive equality match on priority (High / Medium / Low).
    /// trace:TASK-1-107 | ai:claude — was silently dropped before; the
    /// CLI accepted --priority but the cache query never received it,
    /// so `aida list --priority low --type task` was equivalent to
    /// `--type task` alone.
    pub priority: Option<String>,
    /// Exact match on owner (handle).
    pub owner: Option<String>,
    /// Exact match on assignee (team-member handle). Powers `aida list --mine`
    /// and `--assigned <user>`. trace:STORY-639 | ai:claude
    pub assignee: Option<String>,
    /// Additional assignee handles that resolve to the SAME canonical person as
    /// `assignee` (TASK-845's person-alias map). When non-empty, the assignee
    /// filter matches `assignee` OR any of these aliases, so `--mine` /
    /// `--assigned <user>` surfaces specs assigned under any of a person's
    /// cross-host owner strings. Empty = the plain single-handle match.
    // trace:TASK-845 | ai:claude
    pub assignee_aliases: Vec<String>,
    /// Exact match on EITHER owner OR assignee (handle). Powers `aida list
    /// --user <name>` / `me` / `user:<name>` — broader than the owner-only or
    /// assignee-only filters. trace:STORY-662 | ai:claude
    pub owner_or_assignee: Option<String>,
    /// Exact match on feature.
    pub feature: Option<String>,
    /// All listed tags must be present on the requirement (AND, not OR).
    /// Empty = no tag filter. Match is exact-string against the JSON array
    /// stored in the cache via LIKE '%"<tag>"%'.
    /// trace:TASK-1-021 | ai:claude
    pub tags: Vec<String>,
    /// Archive axis — see `ArchiveFilter`. Default `NonArchivedOnly` means
    /// archived rows are filtered out. trace:STORY-441 | ai:claude
    pub archive: ArchiveFilter,
    /// Defer axis — see `DeferFilter`. Default `NonDeferredOnly` means deferred
    /// rows (flag set OR `deferred:*`-tagged) are filtered out.
    /// trace:STORY-584 | ai:claude
    pub defer: DeferFilter,
    /// Result ordering. Default `ModifiedDesc`. trace:STORY-632 | ai:claude
    pub sort: SortOrder,
    /// When `Some(true)`, restrict to specs whose cached `blocked` flag is set
    /// (an incomplete BlockedBy edge); `Some(false)` restricts to unblocked.
    /// `None` (default) applies no blocked filter. trace:TASK-902 | ai:claude
    pub blocked: Option<bool>,
    /// Inclusive lower bound on the numeric weight/score. Rows with no weight
    /// set are excluded when a bound is given.
    // trace:FR-283 | ai:claude
    pub min_weight: Option<f64>,
    /// Inclusive upper bound on the numeric weight/score. Rows with no weight
    /// set are excluded when a bound is given.
    // trace:FR-283 | ai:claude
    pub max_weight: Option<f64>,
    /// Optional cap on returned rows (after ordering).
    pub limit: Option<usize>,
}

/// Escape a user-supplied search string for FTS5 MATCH.
///
/// FTS5 treats `-`, `:`, `*`, `^`, `(`, `)`, `"` as syntax. A bare query like
/// `PR-9` parses as `PR:9` (column:value) and errors with `no such column: 9`.
/// Wrapping each whitespace-separated token in double quotes turns it into a
/// phrase match; quoted tokens are joined by space (implicit AND) so multi-word
/// queries still behave as expected.
///
/// Empty input yields empty output (FTS5 treats `MATCH ''` as match-nothing,
/// which is the desired behavior for an empty query).
/// trace:BUG-77 | ai:claude
pub(crate) fn escape_fts5_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Strip space/hyphen/underscore and lowercase. Mirrors the normalization
/// in `Requirement::set_status_from_str` so the user-typed filter value
/// matches the cache's stored Debug form regardless of casing or word-break
/// punctuation. trace:BUG-1-025 | ai:claude
fn normalize_status_filter(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .collect::<String>()
        .to_lowercase()
}

const SCHEMA_SQL: &str = include_str!("cache_schema.sql");
// STORY-441: bumped to "2" when `archived_at` column was added. The cache
// is rebuildable from git so a version mismatch on first read forces a
// transparent rebuild via `CachedGitBackend::ensure_fresh`.
// STORY-476: bumped to "3" when the `external_refs` FTS column was added so
// external issue refs become searchable.
// STORY-584: bumped to "4" when the `deferred` / `deferred_at` / `deferred_until`
// columns were added (view-flag parallel to archived).
// STORY-632: bumped to "5" when the `in_degree` / `out_degree` / `heft`
// centrality columns were added (computed-on-rebuild from the relationship
// graph, never stored in YAML).
// trace:STORY-639 | ai:claude — bumped to 6 for the `assignee` column.
// TASK-902: bumped to "7" when the `blocked` column was added (computed-on-rebuild
// from the BlockedBy graph, never stored in YAML — parallel to in_degree/heft).
// trace:TASK-902 | ai:claude
// TASK-955: bumped to "8" when the `hierarchy_edges` parent->child edge table was
// added (computed-on-rebuild from the relationship graph, never stored in YAML),
// so `aida list --parent <id> --recursive` can walk the transitive subtree with a
// WITH RECURSIVE query instead of a full backend.load().
// trace:TASK-955 | ai:claude
// TASK-1074: bumped to "9" when `hierarchy_edges` switched from the per-endpoint
// convention-B normalization to the shared rank-oriented rule
// (`graph_walk::oriented_hierarchy_edges`), so the `descendant_ids` closure that
// `aida focus` reads agrees with `aida graph tree`. Existing caches rebuild on
// next read to re-orient their edges. trace:TASK-1074 | ai:claude
// TASK-1065: bumped to "10" when the `has_pending_decision` column was added (a
// per-row projection of `decision_request.is_pending()`) so `aida status --full`'s
// decision-inbox count reads the cache instead of a full backend.load(). Existing
// caches rebuild on next read to populate the new column. trace:TASK-1065 | ai:claude
// STORY-776: bumped to "11" when the `execution_mode` column was added (projection
// of the canonical YAML `execution_mode` field — the advisor's bless-time dispatch
// classification) so `aida list --fields ...,mode` reads the cache.
// trace:STORY-776 | ai:claude
// FR-283: bumped to "12" when the `weight` column was added (projection of the
// canonical YAML `weight` field — the optional first-class numeric score) so
// `aida list --sort weight` / `--min-weight` / `--max-weight` read the cache.
// trace:FR-283 | ai:claude
// BUG-764: bumped to "13" when `hierarchy_edges` gained the `author_id` column
// (PK widened to parent+child+author) so single-row upserts can delete/re-derive
// only the edges the written record authored instead of destroying the other
// endpoint's. Existing caches rebuild on next read to re-materialize authored
// edges. trace:BUG-764 | ai:claude
// STORY-634: bumped to "14" when the `origin` column was added (projection of
// the canonical YAML `origin` field — the multi-repo repo/component dimension,
// ADR-12) so `aida list --fields ...,origin` reads the cache.
// trace:STORY-634 | ai:claude
// TASK-1474: bumped to "15" when the `completed_at` column was added
// (projection of the canonical YAML `completed_at` field — STORY-86's
// Done->Completed auto-bump timestamp) so `aida list --sort completed` orders
// on the real completion time instead of the `modified_at` stand-in.
// trace:TASK-1474 | ai:claude
// BUG-HOME-046: bumped to "16" when the indexed `id_key` / `agreed_id_key`
// columns were added (numeric identity: leading zeros are insignificant), so
// id lookups are one indexed equality instead of a LIKE scan.
// trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
// trace:BUG-2597 | ai:codex — closure dates and history-derived completions.
const SCHEMA_VERSION: &str = "17";

const META_KEY_SCHEMA_VERSION: &str = "schema_version";
const META_KEY_SOURCE_HEAD_SHA: &str = "source_head_sha";
const INVALIDATED_SOURCE_HEAD: &str = "invalidated projection";
const META_KEY_BUILT_AT: &str = "built_at";
// trace:TASK-1527 | ai:claude
const META_KEY_LAST_FULL_REBUILD_MS: &str = "last_full_rebuild_ms";
const DEFAULT_CACHE_RETRY_DELAYS_MS: &[u64] = &[100, 200, 400, 800, 1600, 3200, 6400, 12800];

// BUG-681: a SHORT bounded retry ladder used only on advisory, skippable read
// paths (the per-turn `aida awaiting --notice` hook). The default ladder above
// sums to ~25s worst case; under lock contention that blows past Claude Code's
// 5s UserPromptSubmit hook timeout and the hook is killed. When fast-fail mode
// is armed for the current thread, a lock-contended open/read gives up after
// ~150ms so the notice degrades to empty (prints nothing) instead of blocking a
// prompt. Scoped to the notice path ONLY — normal reads/writes keep the full
// resilient ladder. trace:BUG-681
const FAST_FAIL_CACHE_RETRY_DELAYS_MS: &[u64] = &[50, 100];

/// Skipped spec files, relative to `objects/`, from the given connection.
// trace:BUG-3063 | ai:codex
fn skipped_files_on(conn: &Connection) -> Result<Vec<String>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM cache_meta WHERE key = 'skipped_files'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}

// trace:TASK-1526 | ai:codex
fn refresh_head_reached(conn: &Connection, target: &str, store_path: &Path) -> Result<bool> {
    let recorded: Option<String> = conn
        .query_row(
            "SELECT value FROM cache_meta WHERE key = 'source_head_sha'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(head) = recorded else {
        return Ok(false);
    };
    // Without a commit, another refresh cannot prove it read the same objects.
    // trace:BUG-2861 | ai:codex
    if head.is_empty() || target.is_empty() || head == INVALIDATED_SOURCE_HEAD {
        return Ok(false);
    }
    if head == target {
        return Ok(true);
    }
    // A previous future snapshot after a force-push must be rebuilt;
    // "past target" is safe only on the current store lineage.
    let current = crate::git_ops::head_sha(store_path).unwrap_or_default();
    // A different snapshot cannot be newer than the current target on
    // the current lineage. Avoid walking the entire orphan history to
    // prove the usual stale-cache case, while holding SQLite's write lock.
    // trace:BUG-2589 | ai:codex
    if current == target || current.is_empty() {
        return Ok(false);
    }
    #[cfg(test)]
    super::cache_refresh::test_count("refresh_head_ancestry");
    let budget = std::time::Duration::from_secs(2);
    Ok(
        // Uncertain history cannot suppress a refresh or refuse a write.
        // trace:BUG-2599 | ai:codex
        crate::git_ops::is_recent_cache_ancestor(store_path, target, &head, budget)
            .unwrap_or(false)
            && crate::git_ops::is_recent_cache_ancestor(store_path, &head, &current, budget)
                .unwrap_or(false),
    )
}

// One-attempt policy is separate from the legacy advisory 150ms open policy.
// trace:TASK-1526 | ai:codex
thread_local! {
    static READ_REFRESH_ATTEMPT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HOLDING_WRITE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// trace:TASK-1526 | ai:codex
pub(super) fn holding_write() -> bool {
    HOLDING_WRITE.with(|n| n.get() > 0)
}

// trace:TASK-1526 | ai:codex
pub(super) struct ReadRefreshAttempt(bool);
impl ReadRefreshAttempt {
    pub(super) fn new() -> Self {
        Self(READ_REFRESH_ATTEMPT.with(|c| c.replace(true)))
    }
}
impl Drop for ReadRefreshAttempt {
    fn drop(&mut self) {
        READ_REFRESH_ATTEMPT.with(|c| c.set(self.0));
    }
}

// trace:TASK-1526 | ai:codex
struct HoldingWrite;
impl HoldingWrite {
    fn new() -> Self {
        HOLDING_WRITE.with(|n| n.set(n.get() + 1));
        Self
    }
}
impl Drop for HoldingWrite {
    fn drop(&mut self) {
        HOLDING_WRITE.with(|n| n.set(n.get() - 1));
    }
}

// BUG-1956: a reader-side backstop on the SQLite retry ladder. While a
// `ReadLadderBudget` guard is alive on this thread AND the invocation is an
// explicitly budgeted read (see `cache_refresh::read_ladder_allowance`), the
// ladder's sleeps draw on one invocation-wide wait allowance. A reader that
// still has to write (first build, pending migration) then fails with the
// usual lock-holder error inside ADR-53's 5 s ceiling instead of riding the
// full ~25.5 s ladder. Only time spent WAITING counts, so a slow store load
// never spends it; mutations (no explicit read budget) keep the full ladder.
// trace:BUG-1956 | ai:claude
pub(super) const READ_LADDER_CAP: Duration = Duration::from_secs(3);

// The share of ADR-53's 5 s ceiling that a read's ladder waits and its
// authoritative fallback scan may spend together; the rest is left for
// opening, rendering and process start-up.
// trace:TASK-b6b1278890774ef993d2ebc327862470-037 | ai:claude
pub(super) const READ_WAIT_AND_SCAN_CAP: Duration = Duration::from_secs(4);

// The scan a read fallback always gets, however long the waits before it ran.
// trace:TASK-b6b1278890774ef993d2ebc327862470-037 | ai:claude
pub(super) const READ_FALLBACK_MIN_SCAN: Duration = Duration::from_secs(1);

/// How long a read's authoritative fallback scan may run: what the
/// invocation's ladder waits (every refresh and lookup before it, not only
/// this lookup's) left of [`READ_WAIT_AND_SCAN_CAP`], never less than
/// [`READ_FALLBACK_MIN_SCAN`]. A budgeted read's waits stop at
/// [`READ_LADDER_CAP`], so it always scans for at least the difference.
// trace:TASK-b6b1278890774ef993d2ebc327862470-037 | ai:claude
pub(super) fn read_fallback_scan_budget() -> Duration {
    READ_WAIT_AND_SCAN_CAP
        .saturating_sub(super::cache_refresh::ladder_waited())
        .max(READ_FALLBACK_MIN_SCAN)
}

thread_local! {
    // trace:BUG-1956 | ai:claude
    static READ_LADDER_ARMED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Arms the read wait allowance for ladders on this thread until dropped.
// trace:BUG-1956 | ai:claude
pub(super) struct ReadLadderBudget(());
impl ReadLadderBudget {
    pub(super) fn arm() -> Self {
        READ_LADDER_ARMED.with(|n| n.set(n.get() + 1));
        Self(())
    }
}
impl Drop for ReadLadderBudget {
    fn drop(&mut self) {
        READ_LADDER_ARMED.with(|n| n.set(n.get() - 1));
    }
}

/// The armed read allowance left, or `None` when this ladder is uncapped.
// trace:BUG-1956 | ai:claude
fn read_ladder_allowance() -> Option<Duration> {
    if READ_LADDER_ARMED.with(|n| n.get()) == 0 {
        return None;
    }
    super::cache_refresh::read_ladder_allowance(READ_LADDER_CAP)
}

/// The sleep before retry `attempts`, or `None` when the ladder (or the
/// reader's wait allowance) is spent.
// trace:BUG-1956 | ai:claude
fn ladder_delay(delays: &[Duration], attempts: usize) -> Option<Duration> {
    let delay = *delays.get(attempts)?;
    match read_ladder_allowance() {
        None => Some(delay),
        Some(left) => (!left.is_zero()).then(|| delay.min(left)),
    }
}

thread_local! {
    // Armed by the `aida awaiting --notice` path before the cache is opened, so
    // BOTH the connection open and the summary reads honor the short ladder.
    // trace:BUG-681
    static FAST_FAIL_CACHE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Arm/disarm fast-fail cache mode for the CURRENT THREAD, returning the prior
/// value so a caller can restore it. When armed, the cache retry ladder collapses
/// to a short bounded set of delays (~150ms total) so a lock-contended cache
/// open/read fails fast and the caller can degrade gracefully instead of blocking
/// on the full exponential backoff. Scoped to advisory, skippable read paths —
/// currently the per-turn `aida awaiting --notice` hook, which must never block a
/// Claude Code prompt. Does NOT change timing for any normal read/write.
// trace:BUG-681 | ai:claude
pub fn set_fast_fail_cache(on: bool) -> bool {
    FAST_FAIL_CACHE.with(|c| c.replace(on))
}

/// Whether fast-fail cache mode is currently armed on this thread.
// trace:BUG-681 | ai:claude
pub fn fast_fail_cache_enabled() -> bool {
    FAST_FAIL_CACHE.with(|c| c.get())
}

// BUG-1644: `lock_info_path` is the sidecar `Cache::open` resolved once from
// the shared cache location; the open's retry ladder observes that same file.
// trace:BUG-1644 | ai:claude
fn open_connection_with_retry(path: &Path, lock_info_path: &Path) -> Result<Connection> {
    match open_connection_inner(path, lock_info_path) {
        Ok(conn) => Ok(conn),
        // trace:BUG-1752 | ai:codex
        // In a linked worktree the cache may be readable but its parent
        // directory is not writable, so SQLite cannot initialize WAL shared
        // memory through a read-write handle. Fall back to a read-only handle.
        Err(err) if is_cache_unwritable_error(&err) && path.exists() => {
            let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| format!("the AIDA cache at {} is not writable; could not open its readable snapshot: {err}", path.display()))?;
            conn.busy_timeout(Duration::ZERO)?;
            Ok(conn)
        }
        // BUG-683: a corrupt / non-sqlite `.aida/cache.db` is a no-escape
        // dead-end — every cache-backed read fails, and even `aida cache
        // rebuild` re-opens the same corrupt file first and fails. The cache is
        // gitignored and rebuildable-by-design (EPIC-1-001), so a file that
        // exists but isn't a valid sqlite db is never authoritative: delete it
        // (plus any -wal/-shm sidecars) and recreate an empty db, then let the
        // caller's create+migrate path rebuild from git on the next read. This
        // is TRUE auto-heal. Scoped to the CORRUPTION class ONLY — a transient
        // busy/lock error (the BUG-681 fast-fail path) and permissions errors
        // are NOT self-healed here; they keep their existing behavior.
        Err(err) if is_sqlite_corruption_error(&err) => {
            // BUG-1940: quarantine (not delete) under the cache refresh lock, so
            // a concurrent rebuild/refresh never has its fresh cache moved aside.
            // The lock is re-entrant on this thread, so a caller already holding
            // it does not deadlock; another holder makes us report instead.
            // trace:BUG-1940 | ai:claude
            let guard =
                super::cache_refresh::RefreshLock::acquire_within(path, AUTO_HEAL_LOCK_WAIT)
                    .ok()
                    .flatten();
            let Some(_guard) = guard else {
                return Err(tag_cache_corruption(path, err));
            };
            // Re-check under the lock: another process may have replaced it.
            match open_connection_inner(path, lock_info_path) {
                Ok(conn) => return Ok(conn),
                Err(again) if is_sqlite_corruption_error(&again) => {}
                Err(again) => return Err(again),
            }
            quarantine_or_remove_with_note(path);
            // Re-open the now-absent file: sqlite creates a fresh empty db, the
            // WAL pragma succeeds, and Cache::open applies the schema. If the
            // recreate ALSO fails (the file could not be moved), report the
            // corruption with its fix.
            open_connection_inner(path, lock_info_path)
                .map_err(|second| tag_cache_corruption(path, second))
        }
        Err(err) => Err(err),
    }
}

/// Single open attempt (with the lock-retry ladder). Opens the connection,
/// disables rusqlite's built-in busy handler (AIDA owns retry timing), and
/// switches the journal to WAL. Separated from `open_connection_with_retry` so
/// the corruption self-heal (BUG-683) can retry the whole open after deleting a
/// corrupt file.
// trace:STORY-580 | ai:codex
fn open_connection_inner(path: &Path, lock_info_path: &Path) -> Result<Connection> {
    with_cache_retry_observed(lock_info_path, "open cache", false, || {
        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open cache at {:?}", path))?;
        // AIDA owns retry/backoff timing; rusqlite's default busy handler can
        // otherwise block inside a single attempt and hide the lock holder.
        conn.busy_timeout(Duration::from_millis(0))?;
        // trace:STORY-580 | ai:codex
        // trace:BUG-1752 | ai:codex
        // Asking SQLite to set WAL again still attempts a directory write on
        // read-only databases. Read first so an existing WAL snapshot opens.
        let current_mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let journal_mode = if current_mode.eq_ignore_ascii_case("wal") {
            current_mode
        } else {
            conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
                .context("Failed to enable WAL journal mode for cache")?
        };
        if !journal_mode.eq_ignore_ascii_case("wal") {
            anyhow::bail!("cache did not enter WAL journal mode: {journal_mode}");
        }
        persist_wal(&conn);
        Ok(conn)
    })
}

/// BUG-1929: keep `cache.db-wal` / `cache.db-shm` on disk when the last
/// connection closes (`SQLITE_FCNTL_PERSIST_WAL`). A contained session's
/// sandbox can bind only files that already exist, and binds an inode, not a
/// name: SQLite's default delete-on-close would leave the sandbox without the
/// sidecars (the cache drops to read-only) or, worse, pinned to an old WAL
/// inode while the host writes a new one. Best effort: a VFS that does not
/// support the opcode keeps the default behaviour.
// trace:BUG-1929 | ai:claude
fn persist_wal(conn: &Connection) {
    let mut on: std::os::raw::c_int = 1;
    // SAFETY: `conn.handle()` is the live sqlite3 handle owned by `conn` for
    // the duration of this call; the opcode reads and writes one c_int.
    unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            b"main\0".as_ptr().cast(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&mut on as *mut std::os::raw::c_int).cast(),
        );
    }
}

/// True when the error chain carries a sqlite result code from the CORRUPTION
/// class — the file exists but isn't a valid sqlite database. `NotADatabase`
/// (SQLITE_NOTADB, 26) is the "header is not a sqlite header" case that a
/// non-sqlite / truncated file produces; `DatabaseCorrupt` (SQLITE_CORRUPT, 11)
/// is a malformed on-disk image. Deliberately EXCLUDES `DatabaseBusy` /
/// `DatabaseLocked` (transient — the BUG-681 fast-fail path handles those) and
/// permissions / I/O errors (not the cache's to auto-delete).
// trace:BUG-683
fn is_sqlite_corruption_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|sqlite| match sqlite {
                rusqlite::Error::SqliteFailure(code, _) => matches!(
                    code.code,
                    rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt
                ),
                _ => false,
            })
    })
}

// trace:BUG-1752 | ai:codex
pub(super) fn is_cache_unwritable_error(err: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    err.chain().any(|cause| {
        if let Some(sqlite) = cause.downcast_ref::<rusqlite::Error>() {
            return matches!(sqlite, rusqlite::Error::SqliteFailure(code, _)
                if matches!(code.code, rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen));
        }
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            io.kind() == ErrorKind::PermissionDenied || io.raw_os_error() == Some(30)
        })
    })
}

/// Delete a corrupt cache file and its WAL/SHM sidecars so the next open
/// recreates a fresh, empty database. Best-effort: a failed removal falls
/// through and the re-open surfaces the actionable message.
// trace:BUG-683
fn remove_corrupt_cache_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", path.display(), suffix));
        let _ = std::fs::remove_file(sidecar);
    }
}

/// True when the error chain says the cache FILE is damaged, not merely busy:
/// the SQLITE_CORRUPT / SQLITE_NOTADB codes (any extended variant, e.g.
/// SQLITE_CORRUPT_VTAB for a broken FTS index), or an FTS5 table whose
/// constructor fails because its shadow tables are gone or garbled
/// ("vtable constructor failed", reported under the generic SQLITE_ERROR).
/// Lock, busy, read-only and I/O errors are never corruption, so a healthy cache
/// that is merely locked by another process is never quarantined.
// trace:BUG-1940 | ai:claude
pub fn is_cache_corruption_error(err: &anyhow::Error) -> bool {
    if is_sqlite_lock_error(err) {
        return false;
    }
    is_sqlite_corruption_error(err) || is_broken_fts_vtable_error(err)
}

/// SQLITE_ERROR whose message is SQLite's own "vtable constructor failed"
/// (FTS5 shadow tables missing). SQLite reports this under the generic code
/// with no extended code, so its message is the only discriminator.
// trace:BUG-1940 | ai:claude
fn is_broken_fts_vtable_error(err: &anyhow::Error) -> bool {
    // external-prose-classifier: cache::is_broken_fts_vtable_error
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(code, Some(msg)))
                if code.code == rusqlite::ErrorCode::Unknown
                    && msg.starts_with("vtable constructor failed")
        )
    })
}

/// How many quarantined cache sets (`<cache>.corrupt-*{,-wal,-shm}`) to keep
/// beside the cache; older sets are deleted after each quarantine.
// trace:BUG-1940 | ai:claude
pub const QUARANTINE_KEEP: usize = 2;

/// Typed marker for an error that came from the cache database itself (not the
/// history index, token ledger, or any other sqlite file) and is in the
/// corruption class. The CLI keys its one-line `aida cache rebuild` fix on this
/// type; the original error stays reachable as the source.
// trace:BUG-1940 | ai:claude
#[derive(Debug)]
pub struct CacheCorruption {
    pub path: PathBuf,
    source: anyhow::Error,
}

impl std::fmt::Display for CacheCorruption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the local AIDA cache at {} is corrupt",
            self.path.display()
        )
    }
}

impl std::error::Error for CacheCorruption {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // Deref to the original error object (not a boxed wrapper) so
        // `chain().downcast_ref::<rusqlite::Error>()` still finds it.
        let inner: &(dyn std::error::Error + Send + Sync + 'static) = self.source.as_ref();
        Some(inner)
    }
}

/// Wrap `err` in [`CacheCorruption`] when it is a corruption-class error from
/// the cache at `path`; anything else (including an already-tagged error) is
/// returned unchanged.
// trace:BUG-1940 | ai:claude
pub fn tag_cache_corruption(path: &Path, err: anyhow::Error) -> anyhow::Error {
    let tagged = err
        .chain()
        .any(|cause| cause.downcast_ref::<CacheCorruption>().is_some());
    if tagged || !is_cache_corruption_error(&err) {
        return err;
    }
    anyhow::Error::new(CacheCorruption {
        path: path.to_path_buf(),
        source: err,
    })
}

/// The quarantine destination base for `path`: `<path>.corrupt-<UTC>-<pid>`,
/// plus `-<n>` until none of the main/`-wal`/`-shm` names exist, so a rename
/// never overwrites an earlier quarantine.
// trace:BUG-1940 | ai:claude
fn unique_quarantine_base(path: &Path) -> String {
    // Nanosecond stamp: names sort chronologically, so pruning keeps the
    // newest sets even when a pruned name could otherwise be reused.
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
    let stem = format!("{}.corrupt-{stamp}-{}", path.display(), std::process::id());
    let taken = |base: &str| {
        ["", "-wal", "-shm"]
            .iter()
            .any(|suffix| Path::new(&format!("{base}{suffix}")).exists())
    };
    if !taken(&stem) {
        return stem;
    }
    (1u32..)
        .map(|n| format!("{stem}-{n}"))
        .find(|base| !taken(base))
        .expect("an unbounded counter finds a free name")
}

/// Move `path` and its `-wal` / `-shm` sidecars to a unique
/// `<path>.corrupt-<UTC>-<pid>{,-wal,-shm}` set, then prune older sets beyond
/// [`QUARANTINE_KEEP`]. Returns the destinations (main file first). All or
/// nothing: if a sidecar rename fails, the files already moved are renamed
/// back, so a hot WAL is never left beside a missing database. The cache is a
/// rebuildable projection, so moving it aside loses nothing canonical; keeping
/// the bytes leaves evidence for diagnosing the corruption. Callers hold the
/// cache refresh lock.
// trace:BUG-1940 | ai:claude
pub fn quarantine_cache_files(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let base = unique_quarantine_base(path);
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let src = PathBuf::from(format!("{}{}", path.display(), suffix));
        if !src.exists() {
            continue;
        }
        let dst = PathBuf::from(format!("{base}{suffix}"));
        if let Err(err) = std::fs::rename(&src, &dst) {
            for (src, dst) in moved.iter().rev() {
                let _ = std::fs::rename(dst, src);
            }
            return Err(err);
        }
        moved.push((src, dst));
    }
    prune_quarantined_cache_files(path, QUARANTINE_KEEP);
    Ok(moved.into_iter().map(|(_, dst)| dst).collect())
}

/// Delete all but the newest `keep` quarantined sets for `path`. Set names sort
/// chronologically (UTC timestamp prefix). Best-effort.
// trace:BUG-1940 | ai:claude
pub fn prune_quarantined_cache_files(path: &Path, keep: usize) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let prefix = format!("{}.corrupt-", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(&prefix))
        .collect();
    let set_of = |n: &str| {
        n.strip_suffix("-wal")
            .or_else(|| n.strip_suffix("-shm"))
            .unwrap_or(n)
            .to_string()
    };
    let mut sets: Vec<String> = files.iter().map(|n| set_of(n)).collect();
    sets.sort();
    sets.dedup();
    if sets.len() <= keep {
        return;
    }
    let doomed: HashSet<String> = sets[..sets.len() - keep].iter().cloned().collect();
    files.retain(|n| doomed.contains(&set_of(n)));
    for n in files {
        let _ = std::fs::remove_file(dir.join(n));
    }
}

/// Quarantine (falling back to deleting, so the cache can still be recreated)
/// and tell the user where the files went.
// trace:BUG-1940 | ai:claude
fn quarantine_or_remove_with_note(path: &Path) {
    match quarantine_cache_files(path) {
        Ok(moved) if !moved.is_empty() => note_cache_quarantined(path, &moved),
        Ok(_) => {}
        Err(_) => remove_corrupt_cache_files(path),
    }
}

// trace:BUG-1940 | ai:claude
fn note_cache_quarantined(path: &Path, moved: &[PathBuf]) {
    // trace:TASK-1739 | ai:antigravity
    super::cache_refresh::emit_cache_note(format!(
        "note: the AIDA cache at {} was corrupt; moved it aside to {} and started a fresh one",
        path.display(),
        moved
            .first()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    ));
}

/// How long the open-time auto-heal waits for the cache refresh lock before
/// giving up and reporting the corruption instead.
// trace:BUG-1940 | ai:claude
const AUTO_HEAL_LOCK_WAIT: Duration = Duration::from_secs(2);

/// Run a cache write under the lock-info sidecar.
///
/// TASK-1484: the sidecar is claimed before the write (first writer wins, as
/// before). After the write SUCCEEDS, this process has provably acquired the
/// SQLite write lock, so a sidecar still naming a DEAD owner (a crashed or
/// interrupted `aida schedule tick --hook`, say) is orphaned metadata and is
/// removed with a compare-and-delete. A live or undeterminable owner's sidecar
/// is never touched.
// trace:TASK-1484 | ai:claude
//
// BUG-1644: `lock_info_path` is the sidecar resolved ONCE (at `Cache::open`)
// from the shared cache location, and every step (claim, heartbeat, contention
// observation, dead-owner cleanup, release) uses that one path, so a symlink
// changing mid-write cannot leak this process's record at a second location.
// trace:BUG-1644 | ai:claude
fn with_cache_write<T, F>(
    cache_path: &Path,
    lock_info_path: &Path,
    action: &str,
    read_only: bool,
    f: F,
) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    if read_only {
        return Err(anyhow::Error::new(CacheReadOnly {
            path: cache_path.to_path_buf(),
        })
        .context(cache_read_only_guidance(cache_path)));
    }
    let _holding_write = HoldingWrite::new();
    let claimed = write_lock_info_at(lock_info_path, cache_path, action)?;
    let result = with_cache_retry_observed(lock_info_path, action, claimed, f);
    if result.is_ok() {
        clear_dead_owner_lock_info_at(lock_info_path);
    }
    remove_lock_info_at(lock_info_path);
    result
}

#[cfg(test)]
fn with_cache_retry<T, F>(cache_path: &Path, action: &str, f: F) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    with_cache_retry_observed(&cache_lock_info_path(cache_path), action, false, f)
}

/// The bounded retry ladder. When the retries are exhausted, the recorded
/// lock owner is observed once so the terminal error can say whether this was
/// live contention, stale metadata from a dead owner (SQLite held by an
/// unrecorded process), or no recorded owner at all. A dead owner does NOT
/// shortcut the ladder: SQLite is still the arbiter, so the probe stays
/// bounded and identical. When `owns_sidecar`, the sidecar's heartbeat and
/// phase are refreshed on each wait.
// trace:TASK-1484 | ai:claude
fn with_cache_retry_observed<T, F>(
    lock_info_path: &Path,
    action: &str,
    owns_sidecar: bool,
    f: F,
) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    with_cache_retry_until(
        lock_info_path,
        action,
        owns_sidecar,
        crate::io_pressure::fail_fast_lock_deadline(),
        f,
    )
}

/// [`with_cache_retry_observed`] with the fail-fast deadline as a parameter:
/// past `deadline`, a contended attempt whose holder is blocked (saturated
/// disk, or a holder in another PID namespace) ends the ladder with the
/// IO-pressure message instead of sleeping on.
// trace:BUG-HOME-041 | ai:claude
fn with_cache_retry_until<T, F>(
    lock_info_path: &Path,
    action: &str,
    owns_sidecar: bool,
    deadline: Option<std::time::SystemTime>,
    mut f: F,
) -> Result<T>
where
    F: FnMut() -> Result<T>,
{
    let delays = cache_retry_delays();
    let mut attempts = 0usize;
    // trace:BUG-HOME-041 | ai:claude
    let mut notice = crate::io_pressure::LockWaitNotice::new();
    loop {
        #[cfg(test)]
        if holding_write() {
            super::cache_refresh::test_count("write_attempt");
        }
        match f() {
            Ok(value) => return Ok(value),
            Err(err) if is_sqlite_lock_error(&err) => {
                // trace:BUG-HOME-041 | ai:claude
                if let Some(blocked) = crate::io_pressure::give_up_lock_wait(
                    deadline,
                    std::time::SystemTime::now(),
                    || super::cache_lock::blocked_lock_holder(lock_info_path),
                ) {
                    return Err(super::cache_lock::fail_fast_cache_lock_error(
                        action, &blocked, err,
                    ));
                }
                // trace:BUG-1956 | ai:claude
                let Some(delay) = ladder_delay(&delays, attempts) else {
                    let observation = observe_lock_info_file(lock_info_path).ok().flatten();
                    return Err(enrich_cache_lock_error(action, observation.as_ref(), err));
                };
                if owns_sidecar {
                    touch_own_lock_info_at(
                        lock_info_path,
                        &format!("waiting for sqlite lock: {action} (retry {})", attempts + 1),
                    );
                }
                notice.tick("cache write lock", || {
                    observe_lock_info_file(lock_info_path)
                        .ok()
                        .flatten()
                        .and_then(|obs| obs.info.visible_pid())
                });
                #[cfg(test)]
                super::cache_refresh::test_count("retry_sleep");
                std::thread::sleep(delay);
                // trace:BUG-1956 | ai:claude
                if READ_LADDER_ARMED.with(|n| n.get()) > 0 {
                    super::cache_refresh::record_ladder_wait(delay);
                }
                attempts += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

fn cache_retry_delays() -> Vec<Duration> {
    // trace:TASK-1526 | ai:codex
    if READ_REFRESH_ATTEMPT.with(|c| c.get()) {
        return Vec::new();
    }
    // BUG-681: on the advisory notice path, collapse to the short bounded ladder
    // so a lock-contended open/read fails fast (~150ms) rather than blocking on
    // the full ~25s exponential backoff. An explicit AIDA_CACHE_RETRY_COUNT=0
    // still wins (disables retries entirely) for tests that simulate a hard lock.
    if fast_fail_cache_enabled() {
        let disabled = std::env::var("AIDA_CACHE_RETRY_COUNT")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map(|c| c == 0)
            .unwrap_or(false);
        if disabled {
            return Vec::new();
        }
        return FAST_FAIL_CACHE_RETRY_DELAYS_MS
            .iter()
            .map(|&ms| Duration::from_millis(ms))
            .collect();
    }
    let count = std::env::var("AIDA_CACHE_RETRY_COUNT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_CACHE_RETRY_DELAYS_MS.len());
    if count == 0 {
        return Vec::new();
    }
    let env_delays = std::env::var("AIDA_CACHE_RETRY_MS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .filter_map(|part| part.trim().parse::<u64>().ok())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_CACHE_RETRY_DELAYS_MS.to_vec());
    (0..count)
        .map(|idx| {
            let ms = env_delays
                .get(idx)
                .copied()
                .unwrap_or_else(|| *env_delays.last().unwrap_or(&500));
            Duration::from_millis(ms)
        })
        .collect()
}

fn is_sqlite_lock_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|sqlite| match sqlite {
                rusqlite::Error::SqliteFailure(code, _) => matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ),
                _ => false,
            })
    })
}

/// True when `err` is a cache write-lock failure: a raw SQLite busy/locked
/// error, or the owner-enriched error the retry ladder returns once it is
/// exhausted. Strict refresh propagates it without escalation; a tolerant
/// incremental winner can serve a labelled compatible snapshot after one attempt.
// trace:TASK-1515 | ai:claude
pub fn is_cache_lock_error(err: &anyhow::Error) -> bool {
    is_sqlite_lock_error(err)
        || err
            .chain()
            .any(|cause| cause.is::<super::cache_lock::CacheLockExhausted>())
}

/// True when a cache operation hit SQLite schema drift that can be healed by
/// dropping and rebuilding the rebuildable projection from the git store.
// trace:BUG-1097 | ai:codex
pub fn is_cache_schema_drift_error(err: &anyhow::Error) -> bool {
    // external-prose-classifier: cache::is_cache_schema_drift_error
    err.chain().any(|cause| {
        let msg = cause.to_string().to_lowercase();
        msg.contains("no such column")
            || msg.contains("has no column named")
            || msg.contains("no such table")
    })
}

/// The row operations of an incremental refresh, bound to the ONE open write
/// transaction of [`Cache::apply_incremental`]. Nothing done through this
/// handle is visible to other connections until the whole refresh, including
/// its head-SHA stamp, commits.
// trace:TASK-1515 | ai:claude
pub(crate) struct CacheTx<'a> {
    conn: &'a Connection,
}

impl CacheTx<'_> {
    pub(crate) fn upsert_requirement(&self, req: &Requirement) -> Result<()> {
        upsert_requirement_on(self.conn, req)
    }

    pub(crate) fn delete_requirement(&self, id: &Uuid) -> Result<()> {
        delete_requirement_on(self.conn, id)
    }

    pub(crate) fn uuid_for_spec_id(&self, spec_id: &str) -> Result<Option<Uuid>> {
        uuid_for_spec_id_on(self.conn, spec_id)
    }

    pub(crate) fn spec_id_for_uuid(&self, id: &Uuid) -> Result<Option<String>> {
        spec_id_for_uuid_on(self.conn, id)
    }

    pub(crate) fn ancestor_epic_ids(&self, id: &Uuid) -> Result<Vec<Uuid>> {
        ancestor_epic_ids_on(self.conn, id)
    }

    pub(crate) fn recompute_epic_status_from_hierarchy(
        &self,
        epic_id: &Uuid,
        stored_status: &crate::models::RequirementStatus,
    ) -> Result<()> {
        match epic_status_to_stamp(self.conn, epic_id, stored_status) {
            Some(status) => set_epic_status_on(self.conn, epic_id, &status),
            None => Ok(()),
        }
    }
}

// trace:TASK-1526 | ai:codex
#[derive(Debug, thiserror::Error)]
#[error("the cache schema changed; a compatible projection is required")]
pub(crate) struct CacheSchemaChanged;

#[derive(Debug, thiserror::Error)]
#[error("the AIDA cache at {path} is not writable")]
pub(crate) struct CacheReadOnly {
    pub path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("cache projection changed while loading the store")]
pub(super) struct ProjectionChanged;

pub(super) fn cache_read_only_guidance(path: &Path) -> String {
    format!("the AIDA cache at {} is not writable, so it cannot be migrated or rebuilt (reads still work). This usually means a sandboxed agent is running in a linked worktree whose cache is symlinked into the main checkout. Grant write access to the main checkout's .aida directory (codex: --add-dir <main>/.aida) or run the command from the main checkout", path.display())
}

pub(super) fn is_cache_read_only_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<CacheReadOnly>().is_some()
}

pub struct Cache {
    conn: Mutex<Connection>,
    path: PathBuf,
    lock_info_path: PathBuf,
    /// TASK-1515: `open()` found a schema migration was needed while the
    /// existing tables still held rows. The drop is deferred into the next
    /// rebuild's single transaction, so a concurrent reader keeps seeing the
    /// old committed tables until the rebuilt ones commit, never empty tables.
    /// While set, the recorded head SHA is reported as absent (the cache is
    /// stale), so the next freshness check does a full rebuild.
    // trace:TASK-1515 | ai:claude
    migration_pending: AtomicBool,
    usable_snapshot: AtomicBool,
    read_only: bool,
    /// The file identities this handle's connection bound, re-checked during
    /// use so a holder follows a cache another process replaced on disk.
    // trace:BUG-1984 | ai:claude
    pub(super) binding: Mutex<CacheBinding>,
}

// trace:BUG-1752 | ai:codex
// Probe actual filesystem writes once per handle; permission bits do not account for mounts/sandboxes.
fn probe_cache_writable(path: &Path, lock_info_path: &Path) -> bool {
    static NEXT_PROBE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    fn probe_dir(dir: &Path) -> bool {
        use std::io::Write;
        let n = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
        let probe = dir.join(format!(".aida-write-probe-{}-{n}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(mut f) => {
                let result = f.write_all(b"probe").is_ok();
                drop(f);
                let _ = std::fs::remove_file(probe);
                result
            }
            Err(_) => false,
        }
    }
    let lock_dir = lock_info_path.parent().unwrap_or_else(|| Path::new("."));
    let db_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let appendable = |p: &Path| std::fs::OpenOptions::new().append(true).open(p).is_ok();
    if probe_dir(lock_dir) && probe_dir(db_dir) && (!path.exists() || appendable(path)) {
        return true;
    }
    // BUG-1929: a contained session's sandbox makes the database and its WAL
    // sidecars writable as individual files while the directory stays
    // read-only. That is enough for SQLite in WAL mode with persistent
    // sidecars, so it counts as writable.
    // SQLite names the sidecars after the symlink-resolved database path, so
    // check those, not stale ones beside a symlink.
    // trace:BUG-1929 | ai:claude
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let sidecar = |suffix: &str| {
        let mut name = resolved.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    path.exists()
        && appendable(&resolved)
        && appendable(&sidecar("-wal"))
        && appendable(&sidecar("-shm"))
}

// trace:BUG-1752 | ai:codex
fn fallback_cache_candidates(original: &Path) -> Vec<PathBuf> {
    use sha2::{Digest, Sha256};
    let canonical = if let Ok(path) = std::fs::canonicalize(original) {
        path
    } else {
        let Some(parent) = original.parent() else {
            return Vec::new();
        };
        let Ok(parent) = std::fs::canonicalize(parent) else {
            return Vec::new();
        };
        let Some(name) = original.file_name() else {
            return Vec::new();
        };
        parent.join(name)
    };
    let digest = format!(
        "{:x}",
        Sha256::digest(canonical.to_string_lossy().as_bytes())
    );
    let bases = if let Some(dir) = std::env::var_os("AIDA_CACHE_FALLBACK_DIR") {
        vec![PathBuf::from(dir)]
    } else {
        let Some(home) = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| crate::home::home_dir().map(|h| h.join(".cache")))
        else {
            return Vec::new();
        };
        vec![
            {
                let Some(parent) = original.parent() else {
                    return Vec::new();
                };
                parent.join("cache-fallback")
            },
            home.join("aida/unwritable-cache-fallback"),
        ]
    };
    bases.into_iter().map(|base| base.join(&digest)).collect()
}

fn prepare_fallback_cache_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl Cache {
    /// Open or create the cache at `path`. The schema is applied on every open
    /// (idempotent — `CREATE TABLE IF NOT EXISTS`).
    ///
    /// STORY-441: when the on-disk `schema_version` meta key is older than
    /// `SCHEMA_VERSION`, the cache tables are dropped before re-applying the
    /// schema. `CREATE TABLE IF NOT EXISTS` doesn't add new columns to an
    /// existing table; dropping forces a clean rebuild from git on the next
    /// stale-check. The cache is rebuildable by definition, so this is safe.
    ///
    /// TASK-1515: when the old tables still hold rows, the drop is not done
    /// here but inside the next rebuild's single transaction (see
    /// [`Cache::migration_pending`]), so concurrent readers never see empty
    /// tables; empty tables are migrated here in one transaction.
    ///
    /// TASK-1478: the version comparison is ORDERED, not `!=`. A dev build and
    /// an older installed `aida` alternating on one project used to full-rebuild
    /// the cache the other one just wrote, every single open. An on-disk stamp
    /// OLDER than this binary's still migrates (unchanged). An on-disk stamp
    /// NEWER than this binary's is left alone as long as every column THIS
    /// binary reads/writes is present (the BUG-627 `PRAGMA table_info` drift
    /// check, reused) — an older binary only ever touches its own columns, so a
    /// newer-but-additive schema is safe to read/write in place. A newer stamp
    /// that IS missing a needed column still migrates (drift wins over version
    /// order). The stamp itself is never downgraded: after any non-dropping
    /// open the recorded version is the max of what was on disk and this
    /// binary's own version, so an older binary opening a healthy newer cache
    /// can't make the newer binary think ITS cache needs rebuilding next.
    // trace:TASK-1478 | ai:claude
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        // trace:BUG-1940 | ai:claude
        Self::open_at(path.clone(), true).map_err(|err| tag_cache_corruption(&path, err))
    }

    /// A pinned, stale-OK projection for single-spec reads. Never creates,
    /// migrates, heals or refreshes the on-disk cache. Single-spec readers can
    /// opt into an empty in-memory index and still read canonical objects.
    // trace:BUG-2466 | ai:codex
    // trace:BUG-3045 | ai:codex
    pub(crate) fn open_stale_snapshot(path: &Path, allow_empty: bool) -> Result<Self> {
        let opened = (|| -> Result<Connection> {
            let conn =
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            conn.busy_timeout(Duration::ZERO)?;
            conn.execute_batch("BEGIN DEFERRED")?;
            anyhow::ensure!(
                cache_tables_present(&conn) && !schema_structurally_drifted(&conn),
                "cache projection unavailable"
            );
            Ok(conn)
        })();
        let conn = match opened {
            Ok(conn) => conn,
            Err(err) if !allow_empty => return Err(err),
            Err(_) => {
                let conn = Connection::open_in_memory()?;
                conn.execute_batch(SCHEMA_SQL)?;
                conn.execute_batch("BEGIN DEFERRED")?;
                conn
            }
        };
        let version = conn
            .query_row(
                "SELECT value FROM cache_meta WHERE key = ?1",
                params![META_KEY_SCHEMA_VERSION],
                |row| row.get::<_, String>(0),
            )
            .ok();
        let migration_pending = schema_stamp_is_older(version.as_deref());
        Ok(Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
            lock_info_path: cache_lock_info_path(path),
            migration_pending: AtomicBool::new(migration_pending),
            usable_snapshot: AtomicBool::new(true),
            read_only: true,
            binding: Mutex::new(CacheBinding::pinned()),
        })
    }

    fn open_at(path: PathBuf, allow_fallback: bool) -> Result<Self> {
        // TASK-2707: a project cache path moves its `.aida` out of the legacy
        // layout before the open, so nothing ever opens the legacy file.
        // trace:TASK-2707 | ai:claude
        if let Some(aida_dir) = super::cache_location::aida_dir_of_cache_path(&path) {
            super::cache_location::migrate_legacy_cache_layout(aida_dir);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create cache parent dir: {:?}", parent))?;
        }
        // BUG-1644: resolve the shared lock-info sidecar once for this handle.
        // trace:BUG-1644 | ai:claude
        let lock_info_path = cache_lock_info_path(&path);
        let read_only = !probe_cache_writable(&path, &lock_info_path);
        // trace:TASK-1739 | ai:antigravity
        let pre_open_fds = CacheBinding::open_fds_for(&path);
        let conn = match open_connection_with_retry(&path, &lock_info_path) {
            Ok(conn) => conn,
            Err(err) if read_only && allow_fallback => {
                for fallback_dir in fallback_cache_candidates(&path) {
                    if prepare_fallback_cache_dir(&fallback_dir).is_err() {
                        continue;
                    }
                    let fallback = fallback_dir.join("cache.db");
                    if let Ok(cache) = Self::open_at(fallback.clone(), false) {
                        if !cache.read_only {
                            note_cache_fallback(&path, &fallback);
                            return Ok(cache);
                        }
                    }
                }
                return Err(err.context(cache_read_only_guidance(&path)));
            }
            Err(err) => return Err(err),
        };
        // Check the recorded schema version BEFORE applying the schema —
        // if the table doesn't exist yet, the meta read silently returns
        // None which falls through to "no migration needed".
        let on_disk_version: Option<String> = conn
            .query_row(
                "SELECT value FROM cache_meta WHERE key = ?1",
                params![META_KEY_SCHEMA_VERSION],
                |row| row.get::<_, String>(0),
            )
            .ok();
        // BUG-485 / BUG-627: trigger a migration drop on EITHER a stamped-version
        // mismatch OR a structural drift in the ACTUAL on-disk schema. The
        // version stamp alone is not enough: a cache can carry the current
        // `schema_version` yet still have an old `requirements_fts` /
        // `requirements_cache` table (e.g. a column added to the projection while
        // the version bump was missed, or a partially-applied / torn rebuild). In
        // that state the version check never fires again — a one-way trap — and
        // the read/write hard-errors with `table requirements_cache has no column
        // named blocked`. BUG-627 specifically: concurrent worktree-isolated
        // agents on different-SHA binaries sharing one `.aida/cache.db` can leave
        // a column missing while the version meta still says "current". Detecting
        // the missing column structurally (substrate-as-bouncer — verify the real
        // columns, don't trust the meta) makes the cache self-heal: drop +
        // rebuild-from-git on next read, regardless of the version stamp or
        // HEAD-SHA freshness.
        //
        // TASK-1478: `SCHEMA_VERSION` is a plain integer string ("15"), so
        // compare numerically and ORDER the mismatch instead of just `!=`.
        // Only a stamp OLDER than this binary (or an unparsable/bogus stamp,
        // which is indistinguishable from "needs migration") forces the drop
        // here; a NEWER stamp is handled below by the drift check alone.
        let on_disk_version_num: Option<u64> =
            on_disk_version.as_deref().and_then(|v| v.parse().ok());
        let current_version_num = current_schema_version_num();
        let version_older = schema_stamp_is_older(on_disk_version.as_deref());
        // BUG-757 / TASK-1185: a torn/partial migration can leave one expected
        // cache table present while another is entirely absent (for example
        // `requirements_cache` present but `requirements_fts` absent, or only
        // `cache_meta` surviving). The column-drift detectors return false for
        // a missing table (nothing to PRAGMA), so the schema must treat any
        // partial table set as structural drift: drop + reapply + invalidate the
        // head SHA, same as a missing column.
        // trace:BUG-757 trace:TASK-1185 | ai:codex
        let schema_drifted = schema_structurally_drifted(&conn);
        // BUG-664: a PURE READER must not take the cache write-lock on open. The
        // old open unconditionally re-applied the schema AND re-stamped the
        // schema-version meta on every open — both write transactions. With
        // `busy_timeout=0` + the retry ladder, a reader opening a healthy cache
        // while another process held the write-lock for a rebuild blocked +
        // retried for ~25s (the `aida status` telemetry spikes). The schema is
        // all `CREATE … IF NOT EXISTS`, so once the tables exist and the stamped
        // version matches, NOTHING needs writing — gate every write on an actual
        // create/migrate so the steady-state open is read-only. WAL then lets the
        // reader serve the last-good committed snapshot with zero contention.
        let tables_present = cache_tables_present(&conn);
        if read_only && !tables_present && allow_fallback {
            for fallback_dir in fallback_cache_candidates(&path) {
                if prepare_fallback_cache_dir(&fallback_dir).is_err() {
                    continue;
                }
                let fallback = fallback_dir.join("cache.db");
                if let Ok(cache) = Self::open_at(fallback.clone(), false) {
                    if !cache.read_only {
                        note_cache_fallback(&path, &fallback);
                        return Ok(cache);
                    }
                }
            }
        }
        // TASK-1478: a NEWER-but-healthy stamp (version_older false, no drift)
        // does NOT force a migration drop — that's the whole point of the
        // fix. Only "this binary is behind" or "the columns don't match what
        // this binary needs" triggers the drop, regardless of which way the
        // version numbers point.
        let needs_migration_drop = version_older || schema_drifted;
        // TASK-1515: a migration drop used to commit HERE, on its own, and the
        // rebuild that refilled the tables committed later (often in another
        // call). Between the two, every concurrent reader saw committed EMPTY
        // tables: the one window in which the live WAL cache was genuinely
        // unreadable. Now:
        // - the existing tables hold rows: DEFER the drop. Nothing is written
        //   here; the drop, schema apply, refill and stamps all commit in the
        //   next rebuild's single transaction (see `rebuild_with_redo`).
        //   Readers keep the old committed tables until then. The on-disk
        //   stamp/drift is left untouched, so any other process opening the
        //   cache re-detects the same pending migration.
        // - the tables are already empty (or absent): there is nothing a
        //   reader could lose, so migrate now, as ONE transaction (drop,
        //   apply, stamp the version, clear the head SHA).
        // trace:TASK-1515 | ai:claude
        let mut migration_pending = false;
        if needs_migration_drop {
            if read_only || projection_has_rows(&conn) {
                migration_pending = true;
            } else {
                let outcome = with_cache_write(
                    &path,
                    &lock_info_path,
                    "migrate empty cache schema",
                    read_only,
                    || {
                        let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
                        // Re-check under the write lock: another process may
                        // have migrated, or rebuilt rows into the old tables,
                        // since the unlocked probe above.
                        if !schema_migration_needed(&tx) {
                            return Ok(EmptyMigration::NoLongerNeeded);
                        }
                        if projection_has_rows(&tx) {
                            return Ok(EmptyMigration::NowHasRows);
                        }
                        // BUG-764: hierarchy_edges must drop too — `CREATE TABLE
                        // IF NOT EXISTS` can't add the author_id column to a v12
                        // table.
                        tx.execute_batch(DROP_PROJECTION_SQL)
                            .context("Failed to drop cache tables for schema migration")?;
                        tx.execute_batch(SCHEMA_SQL)
                            .context("Failed to apply cache schema")?;
                        set_meta_on(&tx, META_KEY_SCHEMA_VERSION, SCHEMA_VERSION)?;
                        // The head SHA no longer describes the (empty) tables.
                        tx.execute(
                            "DELETE FROM cache_meta WHERE key = ?1",
                            params![META_KEY_SOURCE_HEAD_SHA],
                        )?;
                        bump_projection_generation(&tx)?;
                        tx.commit()?;
                        Ok(EmptyMigration::Migrated)
                    },
                );
                let outcome = match outcome {
                    Ok(value) => value,
                    // The tables may be readable even when lock metadata or a
                    // migration write cannot be created. Keep their committed
                    // contents and stamp unchanged; a later writer retries.
                    Err(err)
                        if read_only
                            || is_cache_read_only_error(&err)
                            || is_cache_unwritable_error(&err) =>
                    {
                        EmptyMigration::NowHasRows
                    }
                    Err(err) => return Err(err),
                };
                migration_pending = outcome == EmptyMigration::NowHasRows;
            }
        } else if !tables_present && read_only {
            migration_pending = true;
        } else if !tables_present {
            with_cache_write(
                &path,
                &lock_info_path,
                "apply cache schema",
                read_only,
                || {
                    conn.execute_batch(SCHEMA_SQL)
                        .context("Failed to apply cache schema")
                },
            )?;
        }
        // trace:BUG-1984 trace:TASK-1739 | ai:claude
        let binding = Mutex::new(CacheBinding::capture_with_excluded(&path, pre_open_fds));
        let cache = Cache {
            conn: Mutex::new(conn),
            lock_info_path,
            path,
            migration_pending: AtomicBool::new(migration_pending),
            usable_snapshot: AtomicBool::new(tables_present),
            read_only,
            binding,
        };
        // Only stamp the schema version when it needs to change — an
        // unconditional `INSERT … ON CONFLICT DO UPDATE` always takes the write
        // lock (BUG-664). A fresh cache (None) needs the stamp; a current cache
        // must not write here. A migration stamps inside its own transaction
        // (the empty-table path above, or the deferred rebuild), never here.
        //
        // TASK-1478: never DOWNGRADE the stamp. On the steady-state open
        // (tables left untouched) the stamp is the max of what was on disk
        // and this binary's version, so an older binary opening a healthy
        // newer cache leaves the newer binary's higher stamp in place instead
        // of clobbering it back down (which would make the newer binary
        // rebuild its own healthy cache on its next open).
        if !needs_migration_drop && !read_only {
            let target_version: String = on_disk_version_num
                .map(|v| v.max(current_version_num))
                .unwrap_or(current_version_num)
                .to_string();
            if on_disk_version.as_deref() != Some(target_version.as_str()) {
                if tables_present {
                    // BUG-1956: the tables are already usable, so the stamp
                    // is bookkeeping (a missing stamp never forces a
                    // migration). One attempt only: a live writer must not
                    // park this open in the ~25 s ladder; a later open
                    // stamps it.
                    // trace:BUG-1956 | ai:claude
                    let attempt = ReadRefreshAttempt::new();
                    let stamped = cache.set_meta(META_KEY_SCHEMA_VERSION, &target_version);
                    drop(attempt);
                    match stamped {
                        Err(err) if !is_cache_lock_error(&err) => return Err(err),
                        _ => {}
                    }
                } else {
                    cache.set_meta(META_KEY_SCHEMA_VERSION, &target_version)?;
                }
            }
        }
        Ok(cache)
    }

    /// Run `PRAGMA integrity_check` on a separate read-only connection.
    /// `Ok(None)` means the file is healthy; `Ok(Some(detail))` means it is
    /// damaged (including a check that itself fails with a corruption-class
    /// error, e.g. an FTS table whose constructor fails). Any other failure —
    /// notably a lock or busy error — is returned as `Err`, never as damage.
    // trace:BUG-1940 | ai:claude
    pub fn integrity_problem(&self) -> Result<Option<String>> {
        // FTS5's integrity hook needs a writable handle (on a read-only one it
        // reports "unable to validate the inverted index ... attempt to write a
        // readonly database" even for a healthy index), so open read-write
        // unless this handle is read-only.
        let flags = if self.read_only {
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
        };
        let check = || -> Result<String> {
            let conn = Connection::open_with_flags(&self.path, flags)?;
            // A short wait rides out a brief writer; a longer lock surfaces
            // as "unable to validate" (unknown) below, never as damage.
            conn.busy_timeout(Duration::from_millis(500))?;
            Ok(conn.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?)
        };
        match check() {
            Ok(result) if result.eq_ignore_ascii_case("ok") => Ok(None),
            // FTS5 reports "unable to validate the inverted index ...: <why>"
            // when its check could not run at all — e.g. "database is locked"
            // while another process writes, or "attempt to write a readonly
            // database". That is "unknown", never damage: a healthy cache that
            // is merely busy must not be quarantined.
            // external-prose-classifier: cache::integrity_problem
            Ok(result) if result.starts_with("unable to validate") => Ok(None),
            Ok(result) => Ok(Some(result)),
            Err(err) if is_cache_corruption_error(&err) => Ok(Some(err.to_string())),
            Err(err) => Err(err),
        }
    }

    /// Recovery step of `aida cache rebuild`; the caller holds the cache
    /// refresh lock. Closes this handle's connection, re-checks integrity by
    /// path (another process may already have replaced the file), moves a
    /// still-damaged file set aside ([`quarantine_cache_files`]), and reopens a
    /// connection at the same path. Closing first matters: an open handle on the
    /// old inode would unlink `<path>-wal` by name when it closed later. Returns
    /// where the files went (empty when the file was healthy) and the finding.
    // trace:BUG-1940 | ai:claude
    pub fn quarantine_and_reopen(&self) -> Result<(Vec<PathBuf>, Option<String>)> {
        if self.read_only {
            anyhow::bail!(
                "the AIDA cache at {} is corrupt but not writable here; move it aside by hand \
                 (mv {p} {p}.corrupt; rm -f {p}-wal {p}-shm) and run `aida cache rebuild`",
                self.path.display(),
                p = self.path.display()
            );
        }
        let mut guard = self.conn.lock().unwrap();
        let old = std::mem::replace(&mut *guard, Connection::open_in_memory()?);
        let _ = old.close();
        let mut result = self
            .integrity_problem()
            .map(|problem| (Vec::new(), problem));
        if let Ok((moved, Some(_))) = &mut result {
            match quarantine_cache_files(&self.path) {
                Ok(paths) => *moved = paths,
                Err(err) => {
                    result = Err(anyhow::Error::from(err).context(format!(
                        "Failed to move the corrupt cache at {} aside",
                        self.path.display()
                    )))
                }
            }
        }
        // Reopen whatever is at the path now, even on error, so this handle
        // never keeps the in-memory placeholder.
        let fresh = Cache::open_at(self.path.clone(), false)?;
        self.adopt_connection(&mut guard, fresh);
        result
    }

    /// Move a freshly opened handle's connection and state into this one.
    // trace:BUG-1984 | ai:claude
    fn adopt_connection(&self, guard: &mut Connection, fresh: Cache) {
        let Cache {
            conn,
            migration_pending,
            usable_snapshot,
            binding,
            ..
        } = fresh;
        *guard = conn.into_inner().unwrap_or_else(|p| p.into_inner());
        self.migration_pending
            .store(migration_pending.into_inner(), Ordering::SeqCst);
        self.usable_snapshot
            .store(usable_snapshot.into_inner(), Ordering::SeqCst);
        *self.binding.lock().unwrap_or_else(|p| p.into_inner()) =
            binding.into_inner().unwrap_or_else(|p| p.into_inner());
    }

    /// This handle's connection. About once a minute it first checks that
    /// the files the connection bound are still the ones their paths name,
    /// and re-opens the cache when another process replaced or deleted them.
    // trace:BUG-1984 | ai:claude
    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        // Never inside a cache write: re-opening may itself need to write.
        let due = !holding_write()
            && self
                .binding
                .lock()
                .is_ok_and(|mut binding| binding.due(std::time::Instant::now()));
        if due {
            // A failed re-open backs off for one check interval; until then
            // reads fail and callers fall back to the canonical store.
            let _ = self.rebind_if_replaced();
        }
        self.conn.lock().unwrap()
    }

    /// Check now (not rate-limited) whether the cache files this handle's
    /// connection bound were deleted or replaced on disk, and if so close the
    /// connection and re-open the cache at its path. Returns why it re-bound,
    /// or `None` when the binding is still current. The cache is derived
    /// data, so following the path is always safe.
    // trace:BUG-1984 | ai:claude
    pub fn rebind_if_replaced(&self) -> Result<Option<String>> {
        let reason = self
            .binding
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stale_reason();
        let Some(reason) = reason else {
            return Ok(None);
        };
        let mut guard = self.conn.lock().unwrap();
        let old = std::mem::replace(&mut *guard, Connection::open_in_memory()?);
        // The stale connection must not checkpoint on close: as the last user
        // of the old files it would fold its WAL into whatever database it
        // holds and delete the WAL and shm by NAME, which now name the files
        // every other process is using.
        let _ = old.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        );
        // Close before re-opening: SQLite shares one shm mapping per database
        // inode within a process, so a new connection opened while the old
        // one lives would join the stale shm.
        let _ = old.close();
        match Cache::open_at(self.path.clone(), false) {
            Ok(fresh) => {
                self.adopt_connection(&mut guard, fresh);
                // trace:TASK-1739 | ai:antigravity
                super::cache_refresh::emit_cache_note(format!(
                    "note: the AIDA cache at {} changed on disk ({reason}); re-opened it",
                    self.path.display()
                ));
                Ok(Some(reason))
            }
            Err(err) => {
                // trace:TASK-1739 | ai:antigravity
                self.binding
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .backoff();
                Err(err.context(format!(
                    "the AIDA cache at {} changed on disk ({reason}) and could not be re-opened",
                    self.path.display()
                )))
            }
        }
    }

    /// Make the next cache use run the binding check.
    #[cfg(test)]
    pub(crate) fn expire_binding_check(&self) {
        self.binding.lock().unwrap().expire();
    }

    // Read-only connection, pinned before reading either metadata or rows.
    // Closing it releases the transaction, including on every error path.
    // trace:TASK-1526 | ai:codex
    pub(crate) fn read_snapshot(&self) -> Result<Self> {
        let conn =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        conn.execute_batch("BEGIN DEFERRED")?;
        // A stale version stamp alone does not make the committed projection
        // unreadable. Preserve it until a writer can perform the migration.
        // Structural drift is handled by the authoritative backend fallback.
        if schema_structurally_drifted(&conn) {
            self.migration_pending.store(true, Ordering::SeqCst);
            return Err(CacheSchemaChanged.into());
        }
        Ok(Self {
            conn: Mutex::new(conn),
            path: self.path.clone(),
            lock_info_path: self.lock_info_path.clone(),
            migration_pending: AtomicBool::new(false),
            usable_snapshot: AtomicBool::new(true),
            read_only: self.read_only,
            binding: Mutex::new(CacheBinding::pinned()), // trace:TASK-1739 | ai:antigravity
        })
    }

    // trace:TASK-1526 | ai:codex
    pub(crate) fn has_usable_snapshot(&self) -> bool {
        self.usable_snapshot.load(Ordering::SeqCst)
    }

    // Another process can finish a pending migration while this handle waits.
    // trace:TASK-1526 | ai:codex
    pub(crate) fn recheck_migration(&self) -> bool {
        if self.migration_pending() && !schema_migration_needed(&self.conn()) {
            self.migration_pending.store(false, Ordering::SeqCst);
        }
        self.migration_pending()
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    // trace:BUG-1929 | ai:claude
    #[cfg(test)]
    pub(crate) fn force_read_only_for_test(&mut self) {
        self.read_only = true;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lock_info_path(&self) -> &Path {
        &self.lock_info_path
    }

    // ------------------------------------------------------------------ meta

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn();
        with_cache_write(
            &self.path,
            &self.lock_info_path,
            "set cache metadata",
            self.read_only,
            || projection_write(&conn, |tx| set_meta_on(tx, key, value)),
        )?;
        Ok(())
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn();
        let r = conn
            .query_row(
                "SELECT value FROM cache_meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .ok();
        Ok(r)
    }

    // trace:BUG-3063 | ai:codex
    pub(super) fn skipped_files(&self) -> Result<Vec<String>> {
        skipped_files_on(&self.conn())
    }

    // A refill acknowledges the token in SQLite with its rows. Leaving the
    // file in place avoids a compare-and-unlink race with a new writer.
    // trace:BUG-2861 | ai:codex
    pub(super) fn dirty_token(path: &Path) -> std::io::Result<Option<String>> {
        use std::io::{ErrorKind, Read};
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match options.open(super::cache_lock::cache_sidecar_path(path, "dirty")) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if !file.metadata()?.is_file() {
            return Err(ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        file.take(4096).read_to_end(&mut bytes)?;
        let mut token = String::from_utf8_lossy(&bytes).into_owned();
        // Distinguish an empty file from the old empty acknowledgement.
        if token.is_empty() || token.starts_with(':') {
            token.insert(0, ':');
        }
        Ok(Some(token))
    }

    pub(super) fn mark_dirty(&self) -> Result<()> {
        use std::io::Write;
        let path = super::cache_lock::cache_sidecar_path(&self.path, "dirty");
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(Uuid::new_v4().to_string().as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&path)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    }

    fn dirty_projection(path: &Path, conn: &Connection) -> bool {
        match Self::dirty_token(path) {
            Ok(None) | Err(_) => false,
            Ok(Some(token)) => {
                let sql = "SELECT value FROM cache_meta WHERE key = 'dirty_token'";
                conn.query_row(sql, [], |r| r.get::<_, String>(0)).ok() != Some(token)
            }
        }
    }

    /// The store HEAD the cached rows were built from. `None` (stale) while a
    /// schema migration is pending: the recorded SHA still describes the old
    /// tables a concurrent reader may be using, but not a projection THIS
    /// binary can serve, so the next freshness check must full-rebuild.
    /// An invalidated projection also returns `None`.
    ///
    /// The pending state lives only in this process (derived at open from an
    /// older on-disk `schema_version` stamp). Code that reads
    /// `cache_meta.source_head_sha` directly, and older binaries, do not see
    /// it: they may take the old-schema rows as fresh, so they must query
    /// only columns every schema version has (today: `id` and `spec_id`).
    // trace:TASK-1515 | ai:claude
    pub fn source_head_sha(&self) -> Result<Option<String>> {
        if self.migration_pending() {
            return Ok(None);
        }
        Ok(Self::recorded_source_head(&self.path, &self.conn()))
    }

    /// Read the projection stamp on a caller-owned SQLite connection.
    pub fn recorded_source_head(path: &Path, conn: &Connection) -> Option<String> {
        let sql = "SELECT value FROM cache_meta WHERE key = 'source_head_sha'";
        let head = conn.query_row(sql, [], |r| r.get::<_, String>(0)).ok()?;
        (head != INVALIDATED_SOURCE_HEAD && !Self::dirty_projection(path, conn)).then_some(head)
    }

    /// True when `open()` deferred a schema migration into the next rebuild
    /// transaction (the old tables still hold rows other readers may use).
    // trace:TASK-1515 | ai:claude
    pub fn migration_pending(&self) -> bool {
        self.migration_pending.load(Ordering::SeqCst)
    }

    pub fn set_source_head_sha(&self, sha: &str) -> Result<()> {
        self.set_meta(META_KEY_SOURCE_HEAD_SHA, sha)
    }

    // A successful rebuild can stamp an empty HEAD. trace:BUG-2861 | ai:codex
    pub(super) fn invalidate_source_head(&self) -> Result<()> {
        self.set_source_head_sha(INVALIDATED_SOURCE_HEAD)
    }

    // trace:TASK-3223 | ai:codex
    pub(crate) fn redo_generation(&self) -> Result<String> {
        Ok(self.get_meta("redo_generation")?.unwrap_or_default())
    }

    pub(super) fn projection_generation(&self) -> Result<u64> {
        projection_generation(&self.conn())
    }

    pub fn built_at(&self) -> Result<Option<String>> {
        self.get_meta(META_KEY_BUILT_AT)
    }

    /// Duration of the last full rebuild, if one has run on this cache file.
    /// Sizes the detached refresh worker's runtime cap (TASK-1527).
    // trace:TASK-1527 | ai:claude
    pub fn last_full_rebuild_ms(&self) -> Result<Option<u64>> {
        Ok(self
            .get_meta(META_KEY_LAST_FULL_REBUILD_MS)?
            .and_then(|s| s.parse().ok()))
    }

    /// Cache is stale when the recorded source HEAD SHA differs from the
    /// store's actual current HEAD. Missing recorded SHA also = stale.
    pub fn is_stale(&self, current_head_sha: &str) -> Result<bool> {
        match self.source_head_sha()? {
            Some(s) => Ok(s != current_head_sha),
            None => Ok(true),
        }
    }

    // ------------------------------------------------------------- maintenance

    /// Wipe all cached rows. Schema and meta survive. Use before a rebuild.
    pub fn truncate(&self) -> Result<()> {
        let conn = self.conn();
        with_cache_write(
            &self.path,
            &self.lock_info_path,
            "truncate cache",
            self.read_only,
            || {
                let conn = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
                // BUG-757: re-apply the idempotent (`IF NOT EXISTS`) schema before
                // the DELETEs so truncate stays a valid recovery verb even when a
                // torn migration left a table missing — the DELETE would otherwise
                // error with `no such table: requirements_fts` before anything
                // could heal.
                // trace:BUG-757 | ai:claude
                conn.execute_batch(SCHEMA_SQL)?;
                conn.execute_batch(
                    "DELETE FROM requirements_cache; DELETE FROM requirements_fts;",
                )?;
                bump_projection_generation(&conn)?;
                conn.commit()?;
                Ok(())
            },
        )?;
        Ok(())
    }

    /// Fold committed WAL frames into the database and truncate the WAL.
    /// Active readers can defer this; callers requiring completion must retry.
    // trace:BUG-2598 | ai:codex
    pub fn checkpoint_truncate(&self) -> Result<()> {
        let conn = self.conn();
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        anyhow::ensure!(
            busy == 0,
            "cache WAL checkpoint is busy; retry when readers finish"
        );
        Ok(())
    }

    // Active snapshots may defer truncation; every later refresh retries it.
    // trace:BUG-2598 | ai:codex
    fn bound_wal(&self) {
        let wal = PathBuf::from(format!("{}-wal", self.path.display()));
        if std::fs::metadata(wal).is_ok_and(|m| m.len() > 16 * 1024 * 1024) {
            let _ = self.checkpoint_truncate();
        }
    }

    /// Rebuild from canonical objects and stamp the source HEAD atomically.
    pub fn rebuild_from_store(
        &self,
        store: &RequirementsStore,
        source_head_sha: &str,
    ) -> Result<usize> {
        self.rebuild_with_redo(store, source_head_sha, "", false, None)
    }

    /// The one rebuild transaction. TASK-1515: the rows, the hierarchy edges,
    /// and the `source_head_sha`, `built_at` and `schema_version` stamps all
    /// commit together (they used to be four transactions), so a concurrent
    /// reader never sees rows from HEAD B labelled with HEAD A. When
    /// `force_drop` is set, or `open()` deferred a migration, the projection
    /// tables are dropped and recreated INSIDE the same transaction: a reader
    /// sees either the old tables or the fully rebuilt ones, never empty ones.
    // trace:TASK-1515 | ai:claude
    pub(crate) fn rebuild_with_redo(
        &self,
        store: &RequirementsStore,
        source_head_sha: &str,
        redo_generation: &str,
        force_drop: bool,
        fence: Option<(u64, Option<&Path>, Option<&str>)>,
    ) -> Result<usize> {
        // The detached refresh worker's runtime cap is sized from the last
        // full rebuild, so each rebuild records its own duration (TASK-1527).
        // trace:TASK-1527 | ai:claude
        let rebuild_started = std::time::Instant::now();
        // STORY-632: degree/heft is a pure function of the WHOLE relationship
        // graph, so compute it once over the full store before the row inserts.
        // trace:STORY-632 | ai:claude
        let degrees = compute_degrees(store);
        // TASK-902: blocked is likewise a whole-graph fact (depends on each
        // BlockedBy target's status), so compute the blocked set once here and
        // project it per row. This is the authoritative recompute on rebuild.
        // trace:TASK-902 | ai:claude
        let blocked = compute_blocked(store);
        // BUG-626: an EPIC's status is a read-only rollup of its children, the
        // same whole-graph fact pattern as `blocked` above — compute it once
        // over the full store here so the projected cache `status` column is the
        // derived value. Only epics whose rollup yields a status are overridden;
        // an epic with no non-rejected children keeps its stored status (the
        // derivation returns None). trace:BUG-626 | ai:claude
        let epic_status = compute_epic_statuses(store);
        // TASK-1074: materialize the ONE shared subtree substrate — every
        // hierarchy edge oriented parent->child by the same rank rule
        // `graph_walk::subtree_ids` walks — so the `descendant_ids` CTE and
        // `aida graph tree` agree on membership. Computed once over the whole
        // store (both endpoints' types available) rather than per-req, so the
        // orientation is authoritative after a rebuild.
        // BUG-764: each edge is recorded with the AUTHORING requirement's id
        // (the record whose relationship produced it), so the per-row upsert
        // can later re-derive exactly its own edges. The membership set stays
        // identical to `graph_walk::oriented_hierarchy_edges` — same rank rule,
        // same union of both endpoints; a reciprocal pair simply lands as one
        // row per author. trace:TASK-1074 trace:BUG-764 | ai:claude
        let rank_of: std::collections::HashMap<Uuid, u8> = store
            .requirements
            .iter()
            .map(|r| (r.id, r.req_type.hierarchy_rank()))
            .collect();
        let mut hierarchy_edges: Vec<(Uuid, Uuid, Uuid)> = Vec::new();
        for req in &store.requirements {
            let src_rank = req.req_type.hierarchy_rank();
            for rel in &req.relationships {
                let tgt_rank = rank_of.get(&rel.target_id).copied().unwrap_or(2);
                if let Some((parent, child)) = crate::graph_walk::orient_hierarchy_edge(
                    req.id,
                    src_rank,
                    &rel.rel_type,
                    rel.target_id,
                    tgt_rank,
                ) {
                    hierarchy_edges.push((parent, child, req.id));
                }
            }
        }
        let count = {
            let conn = self.conn();
            with_cache_write(
                &self.path,
                &self.lock_info_path,
                "rebuild cache",
                self.read_only,
                || {
                    // TASK-1515: IMMEDIATE takes the write lock at BEGIN, so a
                    // contended rebuild fails (and enters the unchanged retry
                    // ladder) before doing any work, never mid-transaction.
                    let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
                    // The pending flag was probed at open, without the lock. If
                    // another process has since completed the migration, skip the
                    // redundant drop (the refill below is the same either way).
                    // trace:TASK-1515 | ai:claude
                    // The flock is an optimization; SQLite serializes this check
                    // with the rows, including on filesystems with incoherent flock.
                    // trace:TASK-1526 | ai:codex
                    if let Some((expected, _, _)) = fence {
                        anyhow::ensure!(projection_generation(&tx)? == expected, ProjectionChanged);
                    }
                    let drop_first = force_drop || schema_migration_needed(&tx);
                    if let Some((_, Some(store_path), _)) = fence.filter(|_| !drop_first) {
                        let recorded_generation: Option<String> = tx
                            .query_row(
                                "SELECT value FROM cache_meta WHERE key = 'redo_generation'",
                                [],
                                |r| r.get(0),
                            )
                            .optional()?;
                        if recorded_generation.as_deref().unwrap_or_default() == redo_generation
                            && !Self::dirty_projection(&self.path, &tx)
                            && refresh_head_reached(&tx, source_head_sha, store_path)?
                            // A committed list naming a repaired file cannot skip.
                            // trace:BUG-3063 | ai:claude
                            && !skipped_files_on(&tx)?.iter().any(|file| {
                                crate::object_store::skipped_changed(&store_path.join("objects"), file)
                            })
                        {
                            return Ok(tx.query_row(
                                "SELECT COUNT(*) FROM requirements_cache",
                                [],
                                |r| r.get(0),
                            )?);
                        }
                    }
                    if drop_first {
                        tx.execute_batch(DROP_PROJECTION_SQL)
                            .context(if force_drop {
                                "Failed to drop cache tables for forced rebuild"
                            } else {
                                "Failed to drop cache tables for schema migration"
                            })?;
                    }
                    // BUG-757: apply the idempotent (`IF NOT EXISTS`) schema before
                    // the DELETEs so `aida cache rebuild` is always a valid
                    // recovery verb — a torn migration that left a table missing
                    // used to make even the rebuild error (`no such table:
                    // requirements_fts`) before it could recreate anything.
                    // trace:BUG-757 | ai:claude
                    tx.execute_batch(SCHEMA_SQL)?;
                    tx.execute_batch(
                    "DELETE FROM requirements_cache; DELETE FROM requirements_fts; DELETE FROM hierarchy_edges;",
                )?;
                    let mut count = 0usize;
                    for req in &store.requirements {
                        let d = degrees.get(&req.id).copied().unwrap_or_default();
                        let status_override = epic_status.get(&req.id).map(String::as_str);
                        insert_one(&tx, req, d, blocked.contains(&req.id), status_override)?;
                        count += 1;
                    }
                    for (parent, child, author) in &hierarchy_edges {
                        tx.execute(
                            "INSERT OR IGNORE INTO hierarchy_edges (parent_id, child_id, author_id)
                         VALUES (?1, ?2, ?3)",
                            params![parent.to_string(), child.to_string(), author.to_string()],
                        )?;
                    }
                    // TASK-1515: stamp freshness in the SAME transaction as the rows.
                    set_meta_on(&tx, META_KEY_SOURCE_HEAD_SHA, source_head_sha)?;
                    // trace:BUG-3063 | ai:codex
                    match store.loaded_objects.as_ref().map(|s| &s.skipped) {
                        Some(files) if !files.is_empty() => {
                            set_meta_on(&tx, "skipped_files", &serde_json::to_string(files)?)?;
                        }
                        _ => {
                            tx.execute("DELETE FROM cache_meta WHERE key = 'skipped_files'", [])?;
                        }
                    }
                    if let Some(dirty) = fence.and_then(|(_, _, dirty)| dirty) {
                        set_meta_on(&tx, "dirty_token", dirty)?;
                    }
                    // The generation labels these exact rows, atomically with HEAD.
                    // trace:TASK-3223 | ai:codex
                    set_meta_on(&tx, "redo_generation", redo_generation)?;
                    set_meta_on(&tx, META_KEY_BUILT_AT, &chrono::Utc::now().to_rfc3339())?;
                    // trace:TASK-1527 | ai:claude
                    set_meta_on(
                        &tx,
                        META_KEY_LAST_FULL_REBUILD_MS,
                        &rebuild_started.elapsed().as_millis().to_string(),
                    )?;
                    // TASK-1478: a full rebuild just regenerated EVERY row via THIS
                    // binary's own `insert_one`, so the projected data now IS exactly
                    // this binary's schema — unlike `Cache::open`'s steady-state path
                    // (which touches no rows), the max-of-two/no-downgrade rule does not
                    // apply here. Stamp unconditionally, even if that LOWERS the
                    // version: an older binary rebuilding a cache a newer binary had
                    // stamped higher must leave behind an OLDER stamp, precisely so the
                    // newer binary's next `open()` sees `version_older = true` and does
                    // its own migration-drop-and-refill — restoring the columns the
                    // older binary's rebuild just left NULL (see the comment on
                    // `insert_one`). Without this, that refill would depend on some
                    // unrelated future version bump instead of firing exactly once,
                    // right after the older binary's rebuild — not on every subsequent
                    // alternating open (a plain open leaves a healthy, non-dropped cache
                    // stamp alone; only an actual rebuild changes it).
                    set_meta_on(&tx, META_KEY_SCHEMA_VERSION, SCHEMA_VERSION)?;
                    bump_projection_generation(&tx)?;
                    tx.commit()?;
                    Ok(count)
                },
            )?
        };
        // The deferred migration (if any) committed with the rebuild.
        self.migration_pending.store(false, Ordering::SeqCst);
        self.usable_snapshot.store(true, Ordering::SeqCst);
        self.bound_wal();
        Ok(count)
    }

    // Only freshness-driven rebuilds skip a projection another process has
    // already committed. Explicit `cache rebuild` remains an unconditional repair.
    // trace:TASK-1526 | ai:codex
    #[cfg(test)]
    pub(crate) fn rebuild_for_refresh(
        &self,
        store: &RequirementsStore,
        head: &str,
        store_path: &Path,
    ) -> Result<usize> {
        let fence = (self.projection_generation()?, Some(store_path), None);
        self.rebuild_with_redo(store, head, "", false, Some(fence))
    }

    /// Force a schema reset before rebuilding from the authoritative store.
    ///
    /// `rebuild_from_store` normally re-applies the schema idempotently and then
    /// truncates rows. That is enough for missing tables, but not for a table
    /// that exists in an older shape: `CREATE TABLE IF NOT EXISTS` will not add
    /// columns, so the later insert/delete can still fail with `no such column`
    /// or `has no column named`. This recovery path is for an already-open cache
    /// that discovers schema drift during a read or write; it drops the
    /// rebuildable projection tables first, then delegates to the normal rebuild.
    // trace:BUG-1097 | ai:codex
    pub fn rebuild_from_store_after_schema_drift(
        &self,
        store: &RequirementsStore,
        source_head_sha: &str,
    ) -> Result<usize> {
        // TASK-1515: the drop now commits with the refill, not before it.
        // trace:TASK-1515 | ai:claude
        self.rebuild_with_redo(store, source_head_sha, "", true, None)
    }

    /// Apply an incremental refresh to `to_head` as ONE write transaction.
    ///
    /// `apply` performs every changed row through the [`CacheTx`] handle and
    /// returns `Ok(true)` when it applied them all; the `source_head_sha`
    /// stamp is then written and everything commits together. `Ok(false)`
    /// (the refresh declined) or `Err` rolls the whole transaction back, so
    /// the cache is left exactly at its previous committed HEAD: a
    /// concurrent reader never sees rows from `to_head` labelled with the old
    /// HEAD, nor half of a refresh. The write runs under `with_cache_write`,
    /// so a lock error re-runs `apply` from the start through the unchanged
    /// retry ladder. Declines immediately while a schema migration is
    /// pending (only a full rebuild may apply it).
    // trace:TASK-1515 | ai:claude
    pub(crate) fn apply_incremental<F>(
        &self,
        to_head: &str,
        store_path: &Path,
        redo_generation: &str,
        mut apply: F,
    ) -> Result<bool>
    where
        F: FnMut(&CacheTx<'_>) -> Result<bool>,
    {
        if self.migration_pending() {
            return Ok(false);
        }
        let conn = self.conn();
        let applied = with_cache_write(
            &self.path,
            &self.lock_info_path,
            "refresh cache incrementally",
            self.read_only,
            || {
                let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
                // Validate the exact generation the caller read, while holding
                // SQLite's write lock. A newer rebuild must not lend its stamp
                // to rows from an older incremental reader.
                // trace:TASK-3223 | ai:codex
                let recorded_generation: Option<String> = tx
                    .query_row(
                        "SELECT value FROM cache_meta WHERE key = 'redo_generation'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if recorded_generation.as_deref().unwrap_or_default() != redo_generation
                    || super::redo::cache_generation(store_path)? != redo_generation
                {
                    return Ok(false);
                }
                // trace:TASK-1526 | ai:codex
                if Self::dirty_projection(&self.path, &tx) {
                    return Ok(false);
                }
                if refresh_head_reached(&tx, to_head, store_path)? {
                    return Ok(true);
                }
                let applied = apply(&CacheTx { conn: &tx })?;
                if !applied {
                    // Dropping `tx` rolls back every row change.
                    return Ok(false);
                }
                set_meta_on(&tx, META_KEY_SOURCE_HEAD_SHA, to_head)?;
                bump_projection_generation(&tx)?;
                tx.commit()?;
                Ok(true)
            },
        )?;
        drop(conn);
        self.bound_wal();
        Ok(applied)
    }

    /// Single-row upsert called after a write-through git mutation succeeds.
    ///
    /// STORY-632: the edited row's out_degree + heft are recomputed from its own
    /// relationships (cheap, no graph view needed). The inbound axis is
    /// PRESERVED from the prior cache row — a single-row write can't re-derive a
    /// neighbor's in_degree, so an edge add/remove leaves the *other* endpoint's
    /// inbound count stale until the next full `aida cache rebuild`. This matches
    /// the rebuildable-projection contract: centrality is authoritative after a
    /// rebuild; per-write upserts keep the touched row's own outbound axis fresh.
    /// trace:STORY-632 | ai:claude
    ///
    /// TASK-902: the `blocked` flag is the same shape — the edited row's OWN
    /// blocked state is recomputed from its BlockedBy targets' statuses as
    /// recorded in the cache (cheap, one indexed lookup per blocker), so the
    /// touched row stays fresh. A status flip on a blocker that should flip its
    /// *dependents'* blocked flags is NOT propagated here (a single-row write has
    /// no view of who depends on it) — that's recovered on the next full rebuild,
    /// the same contract as the inbound-degree axis. trace:TASK-902 | ai:claude
    pub fn upsert_requirement(&self, req: &Requirement) -> Result<()> {
        let conn = self.conn();
        with_cache_write(
            &self.path,
            &self.lock_info_path,
            "upsert cached requirement",
            self.read_only,
            || {
                // One commit for the row, its FTS entry and hierarchy edges.
                // A failed projection leaves the previous row available to
                // stale readers until it can be refreshed. trace:BUG-2861 | ai:codex
                let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
                upsert_requirement_on(&tx, req)?;
                bump_projection_generation(&tx)?;
                tx.commit()?;
                Ok(())
            },
        )?;
        Ok(())
    }

    /// Recompute and re-stamp a single EPIC's derived status column from its
    /// descendants' cached statuses, resolved through the materialized
    /// `hierarchy_edges` table (transitive, both-endpoint edges — the same
    /// membership the full rebuild derives from). Updates ONLY the `status`
    /// column of the epic's existing cache row; a no-op if the epic has no
    /// cache row yet. This is the child-status-flip propagation the single-row
    /// upsert can't do on its own (it has no view of the epic's other
    /// children).
    ///
    /// BUG-764: replaces the caller-supplied direct-children rollup, which was
    /// resolved from the epic's OWN outbound edges — empty in the common
    /// child-authored-edge shape, so a child completing (e.g. via the `aida
    /// pull` auto-bump) re-derived the epic from zero children instead of the
    /// real subtree.
    ///
    /// BUG-768: `stored_status` is the epic's status AS RECORDED IN THE STORE,
    /// supplied by the caller because this row's cached `status` column is
    /// itself a derived override and so can't be read back as the human's
    /// intent. A terminal stored status (a `--force` close) is honored: the
    /// derivation is skipped and the row keeps the force-closed value instead
    /// of being reopened to `InProgress` on the next child write / pull.
    // trace:BUG-626 trace:BUG-764 trace:BUG-768 | ai:claude
    pub fn recompute_epic_status_from_hierarchy(
        &self,
        epic_id: &Uuid,
        stored_status: &crate::models::RequirementStatus,
    ) -> Result<()> {
        let conn = self.conn();
        let Some(status_str) = epic_status_to_stamp(&conn, epic_id, stored_status) else {
            return Ok(());
        };
        with_cache_write(
            &self.path,
            &self.lock_info_path,
            "recompute epic status",
            self.read_only,
            || projection_write(&conn, |tx| set_epic_status_on(tx, epic_id, &status_str)),
        )?;
        Ok(())
    }

    /// The ancestor EPICs of `id` (any depth), resolved by walking the
    /// materialized `hierarchy_edges` table UPWARD from `id` and keeping the
    /// ancestors whose cached `req_type` is Epic. `id` itself is excluded.
    /// Backs the write-path epic-rollup refresh: a status flip on a child (or
    /// grandchild) names exactly the epics whose derived status may have
    /// shifted, whichever endpoint recorded the hierarchy edge.
    // trace:BUG-764 | ai:claude
    pub fn ancestor_epic_ids(&self, id: &Uuid) -> Result<Vec<Uuid>> {
        let conn = self.conn();
        ancestor_epic_ids_on(&conn, id)
    }

    /// Single-row delete called after a write-through git delete succeeds.
    pub fn delete_requirement(&self, id: &Uuid) -> Result<()> {
        let conn = self.conn();
        with_cache_write(
            &self.path,
            &self.lock_info_path,
            "delete cached requirement",
            self.read_only,
            || projection_write(&conn, |tx| delete_requirement_on(tx, id)),
        )
    }

    // ----------------------------------------------------------------- query

    /// Return a filtered list of summaries. Uses indexed columns for filter
    /// pushdown and orders by modified_at DESC so callers see freshest
    /// requirements first.
    pub fn list_summaries(&self, filter: &ListFilter) -> Result<Vec<RequirementSummary>> {
        let mut sql = String::from(
            "SELECT id, spec_id, agreed_id, title, description, status, priority,
                    owner, feature, req_type, tags_json, created_at, modified_at,
                    archived, archived_at, deferred, deferred_at, deferred_until,
                    deferred_reason,
                    in_degree, out_degree, heft, yaml_path, assignee, blocked,
                    has_pending_decision, execution_mode, weight, origin, completed_at
             FROM requirements_cache WHERE 1=1",
        );
        let mut args: Vec<String> = Vec::new();

        // STORY-441: three-way archive filter, replaces the previous
        // `include_archived` bool. trace:STORY-441 | ai:claude
        match filter.archive {
            ArchiveFilter::NonArchivedOnly => sql.push_str(" AND archived = 0"),
            ArchiveFilter::ArchivedOnly => sql.push_str(" AND archived = 1"),
            ArchiveFilter::Both => {} // no archive clause
        }

        // STORY-584: three-way defer filter, parallel to the archive axis.
        // "Deferred" = the `deferred` flag is set OR the spec carries a legacy
        // `deferred:*` parking tag (honor-both migration). trace:STORY-584 | ai:claude
        match filter.defer {
            DeferFilter::NonDeferredOnly => {
                sql.push_str(&format!(" AND deferred = 0 AND NOT ({DEFER_TAG_LIKE})"));
            }
            DeferFilter::DeferredOnly => {
                sql.push_str(&format!(" AND (deferred = 1 OR {DEFER_TAG_LIKE})"));
            }
            DeferFilter::Both => {} // no defer clause
        }
        if let Some(s) = &filter.status {
            // The cache stores RequirementStatus's Debug form (e.g.
            // "InProgress" — no space/hyphen). Users type "in-progress",
            // "In Progress", "InProgress", etc. Strip space/hyphen/underscore
            // from both sides and lowercase so every variant matches.
            // trace:BUG-1-025 | ai:claude
            //
            // TASK-0415: a comma-separated status spec is a logical OR within
            // the status axis (`draft,approved` → Draft OR Approved). Each
            // token is normalized and the set is OR'd in a single grouped
            // clause so it still composes with the other filters via AND.
            // A single value (no comma) reduces to the original equality.
            // trace:TASK-0415
            let normalized: Vec<String> = s
                .split(',')
                .map(normalize_status_filter)
                .filter(|t| !t.is_empty())
                .collect();
            if !normalized.is_empty() {
                let clause =
                    "LOWER(REPLACE(REPLACE(REPLACE(status, ' ', ''), '-', ''), '_', '')) = ?";
                let ored = vec![clause; normalized.len()].join(" OR ");
                sql.push_str(&format!(" AND ({})", ored));
                args.extend(normalized);
            }
        }
        // A comma-separated type spec is a logical OR within the type axis
        // (`faq,decision` → Faq OR Decision), mirroring the status axis above.
        // trace:STORY-1642 | ai:claude
        if let Some(t) = &filter.req_type {
            let types: Vec<String> = t
                .split(',')
                .map(|w| w.trim().to_string())
                .filter(|w| !w.is_empty())
                .collect();
            if !types.is_empty() {
                let ored = vec!["LOWER(req_type) = LOWER(?)"; types.len()].join(" OR ");
                sql.push_str(&format!(" AND ({})", ored));
                args.extend(types);
            }
        }
        // trace:TASK-1-107 | ai:claude — priority filter that was
        // missing before.
        if let Some(p) = &filter.priority {
            sql.push_str(" AND LOWER(priority) = LOWER(?)");
            args.push(p.clone());
        }
        // trace:TASK-951 | ai:claude — owner/assignee matching is case-insensitive
        // (`LOWER(...) = LOWER(?)`) so `Joe` matches a spec owned by `joe`. The
        // stored value keeps its original casing; only the COMPARISON folds.
        if let Some(o) = &filter.owner {
            sql.push_str(" AND LOWER(owner) = LOWER(?)");
            args.push(o.clone());
        }
        // trace:STORY-639 trace:TASK-951 trace:TASK-845 | ai:claude — the assignee
        // match folds case (TASK-951) and ORs in the person's other aliases
        // (TASK-845) so `--mine` / `--assigned` surfaces specs assigned under any
        // of one human's cross-host owner strings.
        if let Some(a) = &filter.assignee {
            if filter.assignee_aliases.is_empty() {
                sql.push_str(" AND LOWER(assignee) = LOWER(?)");
                args.push(a.clone());
            } else {
                let mut handles = vec![a.clone()];
                handles.extend(filter.assignee_aliases.iter().cloned());
                let placeholders = handles
                    .iter()
                    .map(|_| "LOWER(?)")
                    .collect::<Vec<_>>()
                    .join(", ");
                sql.push_str(&format!(" AND LOWER(assignee) IN ({placeholders})"));
                args.extend(handles);
            }
        }
        // trace:STORY-662 trace:TASK-951 | ai:claude — `--user <name>` / `me` /
        // `user:<name>` matches owner OR assignee, so a person sees specs they own
        // OR are on; the match folds case (TASK-951).
        if let Some(u) = &filter.owner_or_assignee {
            sql.push_str(" AND (LOWER(owner) = LOWER(?) OR LOWER(assignee) = LOWER(?))");
            args.push(u.clone());
            args.push(u.clone());
        }
        if let Some(f) = &filter.feature {
            sql.push_str(" AND feature = ?");
            args.push(f.clone());
        }
        // TASK-902: blocked axis pushed down to the indexed cache column so
        // `aida list --blocked` filters without a full backend.load().
        // trace:TASK-902 | ai:claude
        if let Some(b) = filter.blocked {
            sql.push_str(if b {
                " AND blocked = 1"
            } else {
                " AND blocked = 0"
            });
        }
        // FR-283: numeric weight bounds pushed down to the cache column. A NULL
        // (unset) weight fails both comparisons, so bounded queries return only
        // explicitly-weighted rows. trace:FR-283 | ai:claude
        if let Some(min) = filter.min_weight {
            sql.push_str(" AND weight >= CAST(? AS REAL)");
            args.push(min.to_string());
        }
        if let Some(max) = filter.max_weight {
            sql.push_str(" AND weight <= CAST(? AS REAL)");
            args.push(max.to_string());
        }
        // trace:TASK-1-021 | ai:claude
        // tags_json is a JSON array text column; bracket each tag with quotes
        // to avoid `foo` matching `foobar` mid-string.
        //
        // TASK-527: a trailing `*` (`aida:queue:*`) is a prefix-glob — match any
        // tag whose JSON-quoted value starts with the literal prefix, plus the
        // bare prefix without its trailing `:` (so `aida:queue:*` also matches an
        // exact `aida:queue`). The opening `"` anchors the prefix to a JSON
        // string boundary so it can't match mid-value. trace:TASK-527 | ai:claude
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        for tag in &filter.tags {
            if let Some(prefix) = tag.strip_suffix('*') {
                let bare = prefix.strip_suffix(':').unwrap_or(prefix);
                sql.push_str(" AND (tags_json LIKE ? OR tags_json LIKE ?)");
                args.push(format!("%\"{}%", esc(prefix))); // "aida:queue:...
                args.push(format!("%\"{}\"%", esc(bare))); // exact "aida:queue"
            } else {
                sql.push_str(" AND tags_json LIKE ?");
                args.push(format!("%\"{}\"%", esc(tag)));
            }
        }

        match filter.sort {
            SortOrder::ModifiedDesc => sql.push_str(" ORDER BY modified_at DESC"),
            // trace:STORY-632 | ai:claude
            SortOrder::HeftDesc => sql.push_str(" ORDER BY heft DESC, modified_at DESC"),
            // trace:FR-283 | ai:claude — NULL (unset) weights sort last in DESC.
            SortOrder::WeightDesc => sql.push_str(" ORDER BY weight DESC, modified_at DESC"),
            // trace:TASK-1464 | ai:claude
            SortOrder::CreatedDesc => sql.push_str(" ORDER BY created_at DESC"),
            // trace:TASK-1587 | ai:antigravity
            // trace:STORY-1644 | ai:claude — natural order is applied in Rust
            // below; the SQL order is only a stable starting point.
            SortOrder::IdAsc => sql.push_str(" ORDER BY COALESCE(agreed_id, spec_id, id) ASC"),
            // trace:TASK-1474 | ai:claude — order on the real `completed_at`
            // timestamp (STORY-86); a Completed row that predates STORY-86
            // (completed_at never stamped) falls back to modified_at, same as
            // digest.rs's D7 rule, so an old completed spec doesn't drop to
            // the bottom just because the cache predates the field. Rows with
            // neither (not Completed) are NULL and sort last in DESC order.
            // Ties broken by modified_at DESC.
            SortOrder::CompletedDesc => sql.push_str(
                " ORDER BY COALESCE(completed_at, CASE WHEN status = 'Completed' THEN modified_at ELSE NULL END) DESC, modified_at DESC",
            ),
        }
        // STORY-1644: a natural ID sort must see every row before the limit
        // cuts, so the LIMIT moves into Rust for that order.
        let natural_id = matches!(filter.sort, SortOrder::IdAsc);
        if let Some(n) = filter.limit.filter(|_| !natural_id) {
            sql.push_str(&format!(" LIMIT {}", n));
        }

        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> =
            args.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let mut rows = stmt
            .query_map(param_refs.as_slice(), row_to_summary)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if natural_id {
            // trace:STORY-1644 | ai:claude
            sort_summaries_natural_id(&mut rows);
            if let Some(n) = filter.limit {
                rows.truncate(n);
            }
        }
        Ok(rows)
    }

    /// FTS5 full-text search over spec_id, agreed_id, title, description.
    /// Uses MATCH semantics — pass an FTS5 query expression (a bare word
    /// works for prefix-tolerant token matching). `archive` follows the
    /// same axis as `list_summaries` — STORY-441.
    pub fn search(
        &self,
        query: &str,
        limit: usize,
        archive: ArchiveFilter,
        defer: DeferFilter,
    ) -> Result<Vec<RequirementSummary>> {
        let escaped = escape_fts5_query(query);
        // Empty query (or whitespace-only) → FTS5 rejects an empty MATCH
        // expression. Return no rows instead of erroring. trace:BUG-77 | ai:claude
        if escaped.is_empty() {
            return Ok(Vec::new());
        }
        let archive_clause = match archive {
            ArchiveFilter::NonArchivedOnly => " AND c.archived = 0",
            ArchiveFilter::ArchivedOnly => " AND c.archived = 1",
            ArchiveFilter::Both => "",
        };
        // STORY-584: defer axis, parallel to archive. Honors the `deferred`
        // flag and legacy `deferred:*` tags. trace:STORY-584 | ai:claude
        let defer_clause = match defer {
            DeferFilter::NonDeferredOnly => {
                format!(" AND c.deferred = 0 AND NOT (c.{DEFER_TAG_LIKE})")
            }
            DeferFilter::DeferredOnly => format!(" AND (c.deferred = 1 OR c.{DEFER_TAG_LIKE})"),
            DeferFilter::Both => String::new(),
        };
        let conn = self.conn();
        // FTS5 requires the MATCH clause to use the bare table name, not an
        // alias — hence no `f` alias on requirements_fts.
        let sql = format!(
            "SELECT c.id, c.spec_id, c.agreed_id, c.title, c.description,
                          c.status, c.priority, c.owner, c.feature, c.req_type,
                          c.tags_json, c.created_at, c.modified_at, c.archived,
                          c.archived_at, c.deferred, c.deferred_at, c.deferred_until,
                          c.deferred_reason,
                          c.in_degree, c.out_degree, c.heft, c.yaml_path, c.assignee,
                          c.blocked, c.has_pending_decision, c.execution_mode, c.weight,
                          c.origin, c.completed_at
                   FROM requirements_fts
                   JOIN requirements_cache c ON c.id = requirements_fts.id
                   WHERE requirements_fts MATCH ?{archive_clause}{defer_clause}
                   ORDER BY rank
                   LIMIT ?"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![escaped, limit as i64], row_to_summary)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ----------------------------------------------------------------- stats

    pub fn requirement_count(&self) -> Result<usize> {
        let conn = self.conn();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM requirements_cache", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    /// TASK-1065: count non-archived specs with a still-pending DecisionRequest,
    /// read straight from the `has_pending_decision` cache column. This is the
    /// cache-backed replacement for the `aida status --full` decision-inbox
    /// count, which previously counted over a full `backend.load()`. Matches the
    /// old predicate exactly: `!archived && decision_request.is_pending()`.
    // trace:TASK-1065 | ai:claude
    pub fn pending_decision_count(&self) -> Result<usize> {
        let conn = self.conn();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM requirements_cache WHERE has_pending_decision = 1 AND archived = 0",
            [],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// STORY-632: read the cached in/out degree + heft for a single spec by
    /// UUID. Returns `Degrees::default()` (all-zero) when the spec isn't in the
    /// cache yet. trace:STORY-632 | ai:claude
    pub fn degrees_for_id(&self, id: &Uuid) -> Result<Degrees> {
        let conn = self.conn();
        let d = conn
            .query_row(
                "SELECT in_degree, out_degree, heft FROM requirements_cache WHERE id = ?1",
                params![id.to_string()],
                |row| {
                    Ok(Degrees {
                        in_degree: row.get::<_, i64>(0)?.max(0) as u32,
                        out_degree: row.get::<_, i64>(1)?.max(0) as u32,
                        heft: row.get::<_, i64>(2)?.max(0) as u32,
                    })
                },
            )
            .ok()
            .unwrap_or_default();
        Ok(d)
    }

    /// Resolve a UUID to its stable `spec_id` via the cache, so a uuid-keyed
    /// lookup on the write path can load the ONE matching YAML object instead of
    /// full-scanning every object file (`find_by_uuid` is O(n) over ~2.5k
    /// YAMLs). The uuid→spec_id mapping is invariant (spec_ids are stable and
    /// never reused), so a row built by an older rebuild is still correct;
    /// callers fall back to the authoritative full scan on a cache miss. Returns
    /// `Ok(None)` when the uuid isn't in the cache (stale/never-ingested).
    // trace:BUG-634 | ai:claude
    pub fn spec_id_for_uuid(&self, id: &Uuid) -> Result<Option<String>> {
        let conn = self.conn();
        spec_id_for_uuid_on(&conn, id)
    }

    // trace:BUG-3063 | ai:codex
    pub(super) fn reconcile_candidates(&self) -> Result<Vec<(Option<String>, Uuid)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT spec_id, id FROM requirements_cache WHERE status NOT IN
             ('Draft','Approved','Planned','Done','Completed','Rejected','Superseded','NeedsAttention')",
        )?;
        let mut rows = stmt.query([])?;
        let mut candidates = Vec::new();
        while let Some(row) = rows.next()? {
            candidates.push((row.get(0)?, Uuid::parse_str(row.get_ref(1)?.as_str()?)?));
        }
        Ok(candidates)
    }

    /// Cache-backed spec-id collision scan: every `(id key, uuid, title)` row
    /// whose `spec_id` NUMERIC identity (the indexed `id_key` column, so
    /// `TASK-0042` and `TASK-42` are one id) is claimed by more than one
    /// distinct uuid. The first field is the shared id key. Empty when the
    /// store is collision-free.
    ///
    /// Replaces the O(n) full-store `GitBackend::load()` scan on the `aida add`
    /// hot path (BUG-701) with a single indexed SQL group-by: the cache already
    /// holds every spec_id, so the duplicate check is sub-millisecond regardless
    /// of store size. Same semantics as the old `find_spec_id_collisions` (a
    /// collision = one spec_id, ≥2 distinct uuids). Callers must ensure the
    /// cache is fresh (see `CachedGitBackend::spec_id_collisions`) before
    /// trusting an empty result.
    // trace:BUG-701 | ai:claude
    pub fn spec_id_collisions(&self) -> Result<Vec<(String, Uuid, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            // trace:TASK-B6B1278890774EF993D2EBC327862470-149 | ai:claude —
            // group by numeric identity (`id_key`); a row cached before the
            // column existed falls back to its upper-cased text.
            "SELECT COALESCE(id_key, UPPER(spec_id)) AS sid, id, title \
             FROM requirements_cache \
             WHERE spec_id IS NOT NULL AND spec_id != '' \
               AND COALESCE(id_key, UPPER(spec_id)) IN ( \
                   SELECT COALESCE(id_key, UPPER(spec_id)) FROM requirements_cache \
                   WHERE spec_id IS NOT NULL AND spec_id != '' \
                   GROUP BY COALESCE(id_key, UPPER(spec_id)) \
                   HAVING COUNT(DISTINCT id) > 1 \
               ) \
             ORDER BY sid, id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(sid, id, title)| Uuid::parse_str(&id).ok().map(|u| (sid, u, title)))
            .collect())
    }

    /// Every cached row that `id` resolves to — native `spec_id` OR merge-gate
    /// `agreed_id`, case-insensitive. More than one row means the id is
    /// ambiguous (the merge-gate handed out an agreed_id another object holds
    /// natively). One indexed-by-scan query, no full-store load, so the
    /// resolution paths can afford the ambiguity check on every lookup.
    // trace:BUG-1535 | ai:claude
    pub fn id_rows_for(&self, id: &str) -> Result<Vec<crate::id_collisions::IdRow>> {
        // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — numeric
        // identity through the indexed key columns: `TASK-0042` finds a row
        // stored as `TASK-42`. A non-ID handle keys as its upper-cased text,
        // so this stays a case-insensitive match for those too. The literal
        // arm keeps a row written by an older binary (which leaves the key
        // columns NULL in a shared newer-schema cache) resolvable.
        let key = crate::id_identity::id_key(id);
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, spec_id, agreed_id, title, status FROM requirements_cache \
             WHERE id_key = ?1 OR agreed_id_key = ?1 \
                OR (id_key IS NULL AND spec_id = ?2 COLLATE NOCASE) \
                OR (agreed_id_key IS NULL AND agreed_id = ?2 COLLATE NOCASE)",
        )?;
        let rows = stmt
            .query_map(params![key, id.trim()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(uuid, spec_id, agreed_id, title, status)| {
                Uuid::parse_str(&uuid)
                    .ok()
                    .map(|uuid| crate::id_collisions::IdRow {
                        uuid,
                        spec_id,
                        agreed_id,
                        title,
                        status,
                    })
            })
            .collect())
    }

    /// Every cached row's id projection, for the store-wide collision scan.
    // trace:BUG-1535 | ai:claude
    pub fn id_rows_all(&self) -> Result<Vec<crate::id_collisions::IdRow>> {
        self.query_id_rows(
            "SELECT id, spec_id, agreed_id, title, status FROM requirements_cache",
            None,
        )
    }

    fn query_id_rows(
        &self,
        sql: &str,
        id: Option<&str>,
    ) -> Result<Vec<crate::id_collisions::IdRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = match &id {
            Some(id) => vec![id as &dyn rusqlite::ToSql],
            None => Vec::new(),
        };
        let rows = stmt
            .query_map(params.as_slice(), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(uuid, spec_id, agreed_id, title, status)| {
                Uuid::parse_str(&uuid)
                    .ok()
                    .map(|uuid| crate::id_collisions::IdRow {
                        uuid,
                        spec_id,
                        agreed_id,
                        title,
                        status,
                    })
            })
            .collect())
    }

    /// Resolve a stable spec_id back to its UUID using the cached row. Used by
    /// the incremental cache update to turn a DELETED object file's spec_id
    /// (parsed from its path) into the UUID `delete_requirement` keys on.
    /// `Ok(None)` when no cache row carries that spec_id — the row is already
    /// absent, so the delete is a no-op. Comparison is case-insensitive to match
    /// `canonical_spec_id` (stored spec_ids are upper-cased).
    // trace:BUG-636
    pub fn uuid_for_spec_id(&self, spec_id: &str) -> Result<Option<Uuid>> {
        let conn = self.conn();
        uuid_for_spec_id_on(&conn, spec_id)
    }

    /// The FULL transitive descendant id-set of `root` — the root itself plus
    /// every spec reachable by following parent->child edges, of any depth —
    /// read from the materialized `hierarchy_edges` table with a single
    /// `WITH RECURSIVE` query (no `backend.load()`, so `aida list --recursive`
    /// stays cache-fast). The included root lets the caller apply the existing
    /// list filters to the whole subtree closure. The CTE's UNION (not UNION ALL)
    /// dedups, so a diamond / cycle in the edge set terminates rather than
    /// looping.
    // trace:TASK-955 | ai:claude
    pub fn descendant_ids(&self, root: &Uuid) -> Result<HashSet<Uuid>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "WITH RECURSIVE subtree(id) AS (
                 SELECT ?1
                 UNION
                 SELECT e.child_id
                   FROM hierarchy_edges e
                   JOIN subtree s ON e.parent_id = s.id
             )
             SELECT id FROM subtree",
        )?;
        let rows = stmt
            .query_map(params![root.to_string()], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        let ids = rows
            .into_iter()
            .filter_map(|s| Uuid::parse_str(&s).ok())
            .collect();
        Ok(ids)
    }

    /// Every parent of every spec, by child UUID and in ID order. A parent in
    /// `native` is named by its native ID, as a list row with that UUID is.
    // trace:STORY-3962 | ai:codex
    pub fn parent_ids(&self, native: &HashSet<Uuid>) -> Result<HashMap<Uuid, Vec<String>>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT e.child_id, e.parent_id, p.agreed_id, p.spec_id
               FROM hierarchy_edges e
               JOIN requirements_cache p ON p.id = e.parent_id",
        )?;
        let mut rows = stmt.query([])?;
        let mut parents: HashMap<Uuid, Vec<String>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let uuid =
                |column| -> Result<_> { Ok(Uuid::parse_str(&row.get::<_, String>(column)?)) };
            let (Ok(child), Ok(parent)) = (uuid(0)?, uuid(1)?) else {
                continue;
            };
            let (agreed, spec): (Option<String>, Option<String>) = (row.get(2)?, row.get(3)?);
            let agreed = agreed.filter(|_| !native.contains(&parent));
            if let Some(id) = agreed.or(spec) {
                parents.entry(child).or_default().push(id);
            }
        }
        parents
            .values_mut()
            .for_each(|ids| ids.sort_by(|a, b| crate::id_order::natural_id_cmp(a, b)));
        Ok(parents)
    }
}

// --------------------------------------------------------------- schema drift

/// Columns the current `requirements_fts` projection must expose. Adding a
/// column here (and to `cache_schema.sql` + `insert_one`) makes existing
/// caches self-heal on next open even if the SCHEMA_VERSION bump is missed.
// trace:BUG-485
const FTS_REQUIRED_COLUMNS: &[&str] = &[
    "id",
    "spec_id",
    "agreed_id",
    "title",
    "description",
    "external_refs",
];

/// Columns the current `requirements_cache` table must expose. Mirror of
/// `cache_schema.sql`'s `CREATE TABLE requirements_cache` column list. Adding a
/// column to the schema (and to `insert_one`) means adding it here too, so an
/// existing cache built by an older-schema binary self-heals on next open even
/// if the `SCHEMA_VERSION` bump was missed.
//
// The operator hit `table requirements_cache has no column named blocked`
// while `aida cache status` reported FRESH. `blocked` was added without the
// version stamp distinguishing a v7-without-blocked cache from a v7-with-blocked
// one — and concurrent worktree-isolated agents running different-SHA binaries
// against the SHARED `.aida/cache.db` can leave the table at an inconsistent
// schema (a torn/racy rebuild) even when the stamp is current. The version-meta
// check alone can't catch that. Verifying the ACTUAL columns on open
// (substrate-as-bouncer — don't trust the meta) makes a column drift self-heal
// instead of hard-erroring.
// trace:BUG-627 trace:TASK-902
const CACHE_REQUIRED_COLUMNS: &[&str] = &[
    "id",
    "spec_id",
    "agreed_id",
    "title",
    "description",
    "status",
    "priority",
    "owner",
    "assignee",
    "feature",
    "req_type",
    "tags_json",
    "created_at",
    "modified_at",
    "archived",
    "archived_at",
    "deferred",
    "deferred_at",
    "deferred_until",
    "deferred_reason",
    "in_degree",
    "out_degree",
    "heft",
    "blocked",
    // trace:TASK-1065 | ai:claude
    "has_pending_decision",
    // trace:STORY-776 | ai:claude
    "execution_mode",
    // trace:FR-283 | ai:claude
    "weight",
    // trace:STORY-634 | ai:claude
    "origin",
    // trace:TASK-1474 | ai:claude
    "completed_at",
    // trace:BUG-2597 | ai:codex
    "closed_at",
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
    "id_key",
    "agreed_id_key",
    "yaml_path",
];

/// Every table the current cache schema requires — including the FTS5 virtual
/// table. `cache_tables_present` / `cache_tables_partial` verify the ACTUAL
/// on-disk table set against this list (substrate-as-bouncer — don't trust the
/// version meta): a torn migration can leave `requirements_cache` present +
/// `schema_version` stamped current + `requirements_fts` absent, a state the
/// column-drift detectors can't see because there is nothing to PRAGMA.
/// Adding a table to `cache_schema.sql` means adding it here too.
// trace:BUG-757 | ai:claude
const EXPECTED_CACHE_TABLES: &[&str] = &[
    "requirements_cache",
    "requirements_fts",
    "hierarchy_edges",
    "cache_meta",
];

/// The projection tables a schema migration drops and recreates. `cache_meta`
/// survives so the head-SHA and version stamps keep their keys.
// trace:BUG-764 trace:TASK-1515 | ai:claude
const DROP_PROJECTION_SQL: &str = "DROP TABLE IF EXISTS requirements_cache;
     DROP TABLE IF EXISTS requirements_fts;
     DROP TABLE IF EXISTS hierarchy_edges;";

/// Outcome of `Cache::open`'s empty-table migration transaction.
// trace:TASK-1515 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmptyMigration {
    /// Dropped, re-applied and stamped in one transaction.
    Migrated,
    /// Another process finished the migration first; nothing to do.
    NoLongerNeeded,
    /// Another process refilled the old tables first; defer the drop to the
    /// rebuild transaction like any cache with rows.
    NowHasRows,
}

fn current_schema_version_num() -> u64 {
    SCHEMA_VERSION
        .parse()
        .expect("SCHEMA_VERSION must be a plain integer")
}

/// TASK-1478: `SCHEMA_VERSION` is a plain integer string, so compare
/// numerically and ORDER the mismatch. Only a stamp OLDER than this binary
/// (or an unparsable/bogus stamp, indistinguishable from "needs migration")
/// forces a migration; a NEWER stamp is handled by the drift check alone.
// trace:TASK-1478 trace:TASK-1515 | ai:claude
fn schema_stamp_is_older(stamp: Option<&str>) -> bool {
    match stamp {
        Some(v) => match v.parse::<u64>() {
            Ok(n) => n < current_schema_version_num(),
            Err(_) => true,
        },
        None => false,
    }
}

/// BUG-485 / BUG-627 / BUG-757: a drifted FTS table, a drifted cache table,
/// or a partial table set all need a drop + re-apply.
// trace:TASK-1515 | ai:claude
fn schema_structurally_drifted(conn: &Connection) -> bool {
    fts_schema_drifted(conn)
        || cache_schema_drifted(conn)
        || cache_tables_partial(conn)
        || (cache_tables_present(conn)
            && conn
                .prepare("SELECT author_id FROM hierarchy_edges LIMIT 0")
                .is_err_and(|error| is_cache_schema_drift_error(&error.into())))
}

/// The same migration decision `Cache::open` makes, re-evaluated on `conn`
/// (used under the write lock to re-check an unlocked probe).
// trace:TASK-1515 | ai:claude
fn schema_migration_needed(conn: &Connection) -> bool {
    let stamp: Option<String> = conn
        .query_row(
            "SELECT value FROM cache_meta WHERE key = ?1",
            params![META_KEY_SCHEMA_VERSION],
            |row| row.get::<_, String>(0),
        )
        .ok();
    schema_stamp_is_older(stamp.as_deref()) || schema_structurally_drifted(conn)
}

/// True when `requirements_cache` exists and holds at least one row, i.e. a
/// concurrent reader currently has something to lose if the tables were
/// dropped ahead of the rebuild.
// trace:TASK-1515 | ai:claude
fn projection_has_rows(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM requirements_cache)",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|v| v != 0)
    .unwrap_or(false)
}

/// Upsert one `cache_meta` key on `conn` (which may be an open transaction).
// trace:TASK-1515 | ai:claude
fn set_meta_on(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

// Older caches start at zero. trace:BUG-2861 | ai:codex
fn projection_generation(conn: &Connection) -> Result<u64> {
    let sql = "SELECT value FROM cache_meta WHERE key = 'projection_generation'";
    match conn
        .query_row(sql, [], |row| row.get::<_, String>(0))
        .optional()
    {
        Ok(value) => Ok(value.as_deref().unwrap_or("0").parse()?),
        Err(err) if err.to_string() == "no such table: cache_meta" => Ok(0),
        Err(err) => Err(err.into()),
    }
}

fn bump_projection_generation(tx: &Transaction<'_>) -> Result<()> {
    let next = projection_generation(tx)?
        .checked_add(1)
        .context("cache projection generation exhausted")?;
    set_meta_on(tx, "projection_generation", &next.to_string())
}

fn projection_write(
    conn: &Connection,
    write: impl FnOnce(&Transaction<'_>) -> Result<()>,
) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    write(&tx)?;
    bump_projection_generation(&tx)?;
    Ok(tx.commit()?)
}

/// Count of `EXPECTED_CACHE_TABLES` that exist on disk. Read-only
/// `sqlite_master` lookups (no write lock). FTS5 virtual tables are listed in
/// `sqlite_master` with `type = 'table'`, so one query shape covers all.
// trace:BUG-757 | ai:claude
fn expected_cache_tables_present_count(conn: &Connection) -> usize {
    EXPECTED_CACHE_TABLES
        .iter()
        .copied()
        .filter(|name| {
            conn.query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![name],
                |_| Ok(()),
            )
            .optional()
            .unwrap_or(None)
            .is_some()
        })
        .count()
}

/// True when EVERY expected cache table already exists on disk. Used by
/// `open()` to skip the schema apply on a healthy cache so a pure reader never
/// takes the write lock (BUG-664). Requiring the FULL table set — not just
/// `requirements_cache` — means a partially-created cache still gets the
/// idempotent schema apply instead of being mistaken for healthy (BUG-757).
// trace:BUG-664 trace:BUG-757 | ai:claude
fn cache_tables_present(conn: &Connection) -> bool {
    expected_cache_tables_present_count(conn) == EXPECTED_CACHE_TABLES.len()
}

/// True when SOME expected cache tables exist but not all — the torn-migration
/// signature (e.g. `requirements_cache` present with the version stamped
/// current, but `requirements_fts` missing). `open()` treats this as schema
/// DRIFT: drop + reapply + invalidate the head SHA so the next read rebuilds
/// from git, instead of the one-way `no such table: requirements_fts` trap.
/// A completely fresh db (zero tables) is NOT partial — the plain schema apply
/// creates everything with no drop needed.
// trace:BUG-757 | ai:claude
fn cache_tables_partial(conn: &Connection) -> bool {
    let present = expected_cache_tables_present_count(conn);
    present > 0 && present < EXPECTED_CACHE_TABLES.len()
}

/// Returns true when the on-disk `requirements_fts` table exists but is missing
/// one or more of the columns the current binary writes. A drifted FTS table
/// would make `insert_one`'s write hard-error (`table requirements_fts has no
/// column named external_refs`); detecting it structurally lets `open()` drop +
/// force a rebuild from git regardless of the stamped schema version (BUG-485).
///
/// When the table does not exist yet (fresh cache) this returns false — the
/// schema apply will create it correctly and no migration is needed.
// trace:BUG-485
fn fts_schema_drifted(conn: &Connection) -> bool {
    // `PRAGMA table_info` works on FTS5 virtual tables and lists the
    // user-visible columns. If the table is absent the pragma yields no rows.
    let cols: Vec<String> = match conn.prepare("PRAGMA table_info(requirements_fts)") {
        Ok(mut stmt) => match stmt.query_map([], |row| row.get::<_, String>(1)) {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => return false,
        },
        Err(_) => return false,
    };
    if cols.is_empty() {
        // Table doesn't exist yet — schema apply will create it fresh.
        return false;
    }
    FTS_REQUIRED_COLUMNS
        .iter()
        .any(|required| !cols.iter().any(|c| c == required))
}

/// Returns true when the on-disk `requirements_cache` table exists but is
/// missing one or more of the columns the current binary writes. A drifted
/// table makes reads/writes hard-error (`table requirements_cache has no column
/// named blocked`); detecting it structurally lets `open()` drop + force a
/// rebuild from git regardless of the stamped schema version.
///
/// When the table does not exist yet (fresh cache) this returns false — the
/// schema apply will create it correctly and no migration is needed.
// trace:BUG-627
fn cache_schema_drifted(conn: &Connection) -> bool {
    let cols: Vec<String> = match conn.prepare("PRAGMA table_info(requirements_cache)") {
        Ok(mut stmt) => match stmt.query_map([], |row| row.get::<_, String>(1)) {
            Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
            Err(_) => return false,
        },
        Err(_) => return false,
    };
    if cols.is_empty() {
        // Table doesn't exist yet — schema apply will create it fresh.
        return false;
    }
    CACHE_REQUIRED_COLUMNS
        .iter()
        .any(|required| !cols.iter().any(|c| c == required))
}

// ---------------------------------------------------------------- row helpers

/// TASK-902: compute one requirement's `blocked` flag from the BlockedBy targets'
/// statuses as currently recorded in the cache — the single-row analog of
/// `pickability::blocked_by_incomplete`. A BlockedBy target whose cached status
/// is anything other than `Completed`, OR that has no cache row at all (dangling /
/// not-yet-projected), leaves the row blocked (defensive: don't silently
/// un-block). Used by the write-through upsert path which has no whole-store
/// view. trace:TASK-902 | ai:claude
fn blocked_from_cache(conn: &Connection, req: &Requirement) -> bool {
    req.relationships
        .iter()
        .filter(|rel| matches!(rel.rel_type, RelationshipType::BlockedBy))
        .any(|rel| {
            let target_status: Option<String> = conn
                .query_row(
                    "SELECT status FROM requirements_cache WHERE id = ?1",
                    params![rel.target_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .ok();
            match target_status {
                // Resolvable blocker that hasn't reached Completed → blocked.
                Some(status) => status != "Completed",
                // Unresolvable in the cache → treat as unsatisfied.
                None => true,
            }
        })
}

/// When `req` is an EPIC, derive its rollup status from its descendants' CACHED
/// statuses. Returns the cache `status` string form, or `None` for a non-epic /
/// an epic whose rollup is indeterminate (only-rejected children → keep stored
/// status). Used by the single-row upsert so an epic's own row stays fresh when
/// the epic itself is written (e.g. a comment add).
///
/// BUG-764: the membership walks the materialized `hierarchy_edges` table (the
/// same both-endpoint oriented edges `descendant_ids` / the full rebuild use)
/// instead of the epic's OWN outbound `Parent`/`Child` edges. In the common
/// data shape the hierarchy edge lives on the CHILD (`Child -> epic`) and the
/// epic's record carries none — the old own-edges walk then tallied zero
/// children and re-derived the epic to Draft, so a comment add on a stuck epic
/// could never refresh it to the real rollup.
///
/// BUG-768: `req.status` is the epic's STORED status (this is the record being
/// written), so a human `--force` close is honored — a terminal stored status
/// yields `None` and `insert_one` projects it verbatim instead of reopening the
/// epic to the rollup's `InProgress`.
// trace:BUG-626 trace:BUG-764 trace:BUG-768 | ai:claude
fn epic_status_override_from_cache(conn: &Connection, req: &Requirement) -> Option<String> {
    if req.req_type != crate::models::RequirementType::Epic {
        return None;
    }
    let rollup = epic_rollup_from_hierarchy(conn, &req.id);
    crate::rollup::derive_epic_status_from_rollup_with_stored(&req.status, &rollup)
        .map(|s| format!("{s:?}"))
}

/// Tally the cached statuses of `epic_id`'s TRANSITIVE descendants — the same
/// subtree membership the full rebuild's `compute_epic_statuses` derives from
/// (`descendant_ids`' recursive walk over the materialized both-endpoint
/// `hierarchy_edges`), so the write-path refresh and the rebuild agree. The
/// root itself is excluded; archived descendants still count (BUG-628: archived
/// is a view flag, not a status). A descendant with an edge but no cache row
/// contributes nothing, matching `graph_walk::status_rollup`'s dangling-edge
/// tolerance.
// trace:BUG-764 | ai:claude
fn epic_rollup_from_hierarchy(
    conn: &Connection,
    epic_id: &Uuid,
) -> crate::graph_walk::StatusRollup {
    let mut rollup = crate::graph_walk::StatusRollup::default();
    let Ok(mut stmt) = conn.prepare(
        "WITH RECURSIVE subtree(id) AS (
             SELECT ?1
             UNION
             SELECT e.child_id
               FROM hierarchy_edges e
               JOIN subtree s ON e.parent_id = s.id
         )
         SELECT rc.status, rc.req_type, rc.deferred, rc.tags_json
           FROM requirements_cache rc
           JOIN subtree s ON rc.id = s.id
          WHERE rc.id <> ?1",
    ) else {
        return rollup;
    };
    let Ok(rows) = stmt.query_map(params![epic_id.to_string()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2).unwrap_or(0),
            row.get::<_, String>(3).unwrap_or_default(),
        ))
    }) else {
        return rollup;
    };
    for (status, req_type, deferred, tags_json) in rows.flatten() {
        // BUG-1128: a deferred descendant (flag set, or a legacy `deferred:*`
        // parking tag in tags_json) is resolved for rollup purposes — mirror
        // the store-path `graph_walk::status_rollup` so the cached epic status
        // and the store derivation agree. tags_json is the JSON array text, so
        // a parking tag shows up as the `"deferred:` substring.
        // trace:BUG-1128 | ai:claude
        if deferred != 0 || tags_json.contains("\"deferred:") {
            rollup.total += 1;
            rollup.deferred += 1;
            continue;
        }
        tally_status_str(&mut rollup, &status, &req_type);
    }
    rollup
}

/// Fold a cache `status` string (the `format!("{:?}", status)` form, or a
/// custom status) into a [`StatusRollup`] bucket. Mirrors the match in
/// `graph_walk::status_rollup`. An unrecognized (custom) status counts toward
/// `remaining` — it isn't a terminal/in-flight signal.
// trace:BUG-626 | ai:claude
// trace:BUG-810 | ai:codex
fn tally_status_str(r: &mut crate::graph_walk::StatusRollup, status: &str, req_type: &str) {
    r.total += 1;
    if crate::lifecycle::is_accepted_decision(req_type, status) {
        r.completed += 1;
        return;
    }
    match status {
        "Completed" => r.completed += 1,
        "Done" => r.done += 1,
        "InProgress" => r.in_progress += 1,
        "NeedsAttention" => r.shelved += 1,
        "Rejected" => r.rejected += 1,
        // trace:TASK-1176 | ai:claude
        "Superseded" => r.superseded += 1,
        // Draft / Approved / Planned / any custom status → not yet started.
        _ => r.remaining += 1,
    }
}

/// Project a single requirement row into the cache.
///
/// `status_override`: when `Some`, the projected `status` column is the override
/// string instead of the stored status. This is how the EPIC-rollup derived
/// status (computed over the whole child subtree at rebuild time, the same
/// whole-graph-fact pattern as `compute_blocked`) lands in the cache so the
/// cache-backed `aida list` filters and displays the derived epic status without
/// re-loading the full store. `None` projects the stored status verbatim.
///
/// TASK-1478: this INSERT's column list is fixed at compile time by whichever
/// binary is running. An OLDER binary — one that predates a column a newer
/// binary added (e.g. `completed_at`, STORY-86/TASK-1474) — simply doesn't
/// name that column here, so SQLite defaults it (NULL, since the column has
/// no `DEFAULT`) for every row it writes, whether via a single-row upsert or a
/// full `rebuild_from_store`. That's accepted rather than guarded against:
/// the cache is a rebuildable projection, never canonical, so a stale/NULL
/// derived column self-heals the next time a binary that knows the column
/// runs a rebuild (see `rebuild_from_store`'s schema-version re-stamp below,
/// which is what makes that rebuild actually happen instead of the newer
/// binary trusting a stamp an older rebuild left behind).
// trace:BUG-626 trace:TASK-1478 | ai:claude
fn insert_one(
    conn: &Connection,
    req: &Requirement,
    degrees: Degrees,
    blocked: bool,
    status_override: Option<&str>,
) -> Result<()> {
    #[cfg(test)]
    if super::store_lock::holding_write() {
        super::cache_refresh::test_count("locked_cache_row_insert");
    }
    let yaml_path = yaml_path_for(req);
    let tags_json = serde_json::to_string(&req.tags).unwrap_or_else(|_| "[]".into());
    let archived = if req.archived { 1 } else { 0 };
    // trace:STORY-441 | ai:claude
    let archived_at = req.archived_at.map(|dt| dt.to_rfc3339());
    // trace:STORY-584 | ai:claude
    let deferred = if req.deferred { 1 } else { 0 };
    let deferred_at = req.deferred_at.map(|dt| dt.to_rfc3339());
    let deferred_until = req.deferred_until.clone();
    let deferred_reason = req.deferred_reason.clone();
    let req_type_str = format!("{:?}", req.req_type);
    // trace:BUG-626 | ai:claude — an epic's status is a read-only rollup of its
    // children; the override (when present) is the derived value.
    let status_str = status_override.map(str::to_string).unwrap_or_else(|| {
        req.custom_status
            .clone()
            .unwrap_or_else(|| format!("{:?}", req.status))
    });
    let priority_str = req
        .custom_priority
        .clone()
        .unwrap_or_else(|| format!("{:?}", req.priority));

    // TASK-1065: per-row projection of "has an unanswered DecisionRequest" so the
    // `aida status --full` decision-inbox count reads the cache. trace:TASK-1065
    let has_pending_decision = req
        .decision_request
        .as_ref()
        .is_some_and(|d| d.is_pending());
    conn.execute(
        "INSERT INTO requirements_cache (
            id, spec_id, agreed_id, title, description, status, priority,
            owner, feature, req_type, tags_json, created_at, modified_at,
            archived, archived_at, deferred, deferred_at, deferred_until,
            deferred_reason,
            in_degree, out_degree, heft, blocked, yaml_path, assignee,
            has_pending_decision, execution_mode, weight, origin, completed_at,
            id_key, agreed_id_key, closed_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33)",
        params![
            req.id.to_string(),
            req.spec_id,
            req.agreed_id,
            req.title,
            req.description,
            status_str,
            priority_str,
            req.owner,
            req.feature,
            req_type_str,
            tags_json,
            req.created_at.to_rfc3339(),
            req.modified_at.to_rfc3339(),
            archived,
            archived_at,
            deferred,
            deferred_at,
            deferred_until,
            deferred_reason,
            degrees.in_degree,
            degrees.out_degree,
            degrees.heft,
            // trace:TASK-902 | ai:claude
            if blocked { 1 } else { 0 },
            yaml_path,
            // trace:STORY-639 | ai:claude
            req.assignee,
            // trace:TASK-1065 | ai:claude
            if has_pending_decision { 1 } else { 0 },
            // trace:STORY-776 | ai:claude — NULL when ungroomed.
            req.execution_mode.map(|m| m.to_string()),
            // trace:FR-283 | ai:claude — NULL when unset.
            req.weight.map(|w| w as f64),
            // trace:STORY-634 | ai:claude — NULL when single-repo.
            req.origin.as_ref().map(|o| o.to_string()),
            // trace:BUG-2597 | ai:codex — prefer the stamp, otherwise history;
            // unknown completion dates stay NULL.
            crate::terminal_timestamps::completed_at(req)
                .map(|t| t.to_rfc3339()),
            // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude —
            // numeric identity keys; NULL when the id is absent or blank.
            id_key_column(req.spec_id.as_deref()),
            id_key_column(req.agreed_id.as_deref()),
            crate::terminal_timestamps::closed_at(req).map(|t| t.to_rfc3339()),
        ],
    )?;

    // STORY-476: index external issue refs (space-joined) so
    // `aida search "linear:LIN-123"` finds the spec.
    let external_refs = req.external_refs.join(" ");
    conn.execute(
        "INSERT INTO requirements_fts (id, spec_id, agreed_id, title, description, external_refs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            req.id.to_string(),
            req.spec_id.clone().unwrap_or_default(),
            req.agreed_id.clone().unwrap_or_default(),
            req.title,
            req.description,
            external_refs,
        ],
    )?;
    Ok(())
}

fn row_to_summary(row: &rusqlite::Row) -> rusqlite::Result<RequirementSummary> {
    let id_str: String = row.get(0)?;
    let id = Uuid::parse_str(&id_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let tags_json: String = row.get(10)?;
    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
    let archived_int: i64 = row.get(13)?;
    let deferred_int: i64 = row.get(15)?;
    Ok(RequirementSummary {
        id,
        spec_id: row.get(1)?,
        agreed_id: row.get(2)?,
        title: row.get(3)?,
        description: row.get(4)?,
        status: row.get(5)?,
        priority: row.get(6)?,
        owner: row.get(7)?,
        feature: row.get(8)?,
        req_type: row.get(9)?,
        tags,
        created_at: row.get(11)?,
        modified_at: row.get(12)?,
        archived: archived_int != 0,
        // trace:STORY-441 | ai:claude — column index 14, nullable.
        archived_at: row.get(14)?,
        // trace:STORY-584 | ai:claude — columns 15/16/17.
        deferred: deferred_int != 0,
        deferred_at: row.get(16)?,
        deferred_until: row.get(17)?,
        deferred_reason: row.get(18)?,
        // trace:STORY-632 | ai:claude — columns 19/20/21 (stored as INTEGER).
        in_degree: row.get::<_, i64>(19)?.max(0) as u32,
        out_degree: row.get::<_, i64>(20)?.max(0) as u32,
        heft: row.get::<_, i64>(21)?.max(0) as u32,
        yaml_path: row.get(22)?,
        // trace:STORY-639 | ai:claude — column index 23, nullable.
        assignee: row.get(23)?,
        // trace:TASK-902 | ai:claude — column index 24, INTEGER 0/1.
        blocked: row.get::<_, i64>(24)? != 0,
        // trace:TASK-1065 | ai:claude — column index 25, INTEGER 0/1.
        has_pending_decision: row.get::<_, i64>(25)? != 0,
        // trace:STORY-776 | ai:claude — column index 26, nullable TEXT.
        execution_mode: row.get(26)?,
        // trace:FR-283 | ai:claude — column index 27, nullable REAL.
        weight: row.get(27)?,
        // trace:STORY-634 | ai:claude — column index 28, nullable TEXT.
        origin: row.get(28)?,
        // trace:TASK-1474 | ai:claude — column index 29, nullable TEXT.
        completed_at: row.get(29)?,
    })
}

/// The single-row upsert on `conn` (a plain connection or an open
/// transaction). See [`Cache::upsert_requirement`].
// trace:TASK-1515 | ai:claude
fn upsert_requirement_on(conn: &Connection, req: &Requirement) -> Result<()> {
    // Preserve the inbound axis recorded by the last full rebuild.
    let prior_in: u32 = conn
        .query_row(
            "SELECT in_degree FROM requirements_cache WHERE id = ?1",
            params![req.id.to_string()],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .map(|v| v.max(0) as u32)
        .unwrap_or(0);
    let (out_degree, out_heft) = own_outbound(&req.relationships);
    // Heft over inbound edges isn't recoverable from a single row's
    // state, so approximate the inbound contribution as 1-per-edge
    // (the modal weight) plus the exact outbound heft. The next rebuild
    // replaces this with the exact type-weighted value.
    let degrees = Degrees {
        in_degree: prior_in,
        out_degree,
        heft: out_heft + prior_in,
    };
    // TASK-902: recompute THIS row's blocked flag from its BlockedBy
    // targets' cached statuses. Mirrors pickability::blocked_by_incomplete:
    // any BlockedBy target that isn't Completed (or is unresolvable in the
    // cache) leaves the row blocked. trace:TASK-902 | ai:claude
    let blocked = blocked_from_cache(conn, req);
    delete_one_uncommitted(conn, &req.id)?;
    // TASK-955: refresh THIS spec's own outbound hierarchy edges. Like
    // the inbound-degree axis, an edge recorded on the OTHER endpoint
    // (a child carrying `Parent -> this`) is only re-derived on a full
    // rebuild — same rebuildable-projection contract. delete_one_uncommitted
    // already cleared this row's outbound edges above. Written BEFORE the
    // epic override is derived so the rollup walks this row's CURRENT
    // edges, not the pre-write set. trace:TASK-955 trace:BUG-764
    insert_edges(conn, req)?;
    // BUG-626: if the upserted row is an EPIC, its status is the derived
    // rollup of its children — resolved through the materialized
    // hierarchy edges (BUG-764), so child-authored edges count too. A
    // non-epic projects its stored status (None). Propagating a child's
    // status flip UP to its parent epic is handled by the backend
    // wrapper; here we only freshen the epic's own row when the epic
    // itself is the thing being written. trace:BUG-626 | ai:claude
    let epic_override = epic_status_override_from_cache(conn, req);
    insert_one(conn, req, degrees, blocked, epic_override.as_deref())?;
    Ok(())
}

/// The status to stamp on an epic's row, or `None` to keep the row as is.
/// See [`Cache::recompute_epic_status_from_hierarchy`].
// trace:BUG-626 trace:BUG-764 trace:BUG-768 trace:TASK-1515 | ai:claude
fn epic_status_to_stamp(
    conn: &Connection,
    epic_id: &Uuid,
    stored_status: &crate::models::RequirementStatus,
) -> Option<String> {
    if crate::rollup::is_terminal_epic_status(stored_status) {
        // BUG-768: a force-closed epic is stamped BACK to its stored
        // terminal status — the row may still carry a stale derived
        // override from before the close, so skipping the write would
        // leave the reopened value in place.
        return Some(format!("{stored_status:?}"));
    }
    let rollup = epic_rollup_from_hierarchy(conn, epic_id);
    // Only-rejected (or otherwise indeterminate) children: keep the stored
    // status already in the row.
    crate::rollup::derive_epic_status_from_rollup(&rollup).map(|derived| format!("{derived:?}"))
}

// trace:TASK-1515 | ai:claude
fn set_epic_status_on(conn: &Connection, epic_id: &Uuid, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE requirements_cache SET status = ?1 WHERE id = ?2",
        params![status, epic_id.to_string()],
    )?;
    Ok(())
}

/// See [`Cache::ancestor_epic_ids`].
// trace:BUG-764 trace:TASK-1515 | ai:claude
fn ancestor_epic_ids_on(conn: &Connection, id: &Uuid) -> Result<Vec<Uuid>> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE ancestors(id) AS (
             SELECT ?1
             UNION
             SELECT e.parent_id
               FROM hierarchy_edges e
               JOIN ancestors a ON e.child_id = a.id
         )
         SELECT rc.id
           FROM requirements_cache rc
           JOIN ancestors a ON rc.id = a.id
          WHERE rc.id <> ?1 AND rc.req_type = 'Epic'",
    )?;
    let rows = stmt
        .query_map(params![id.to_string()], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|s| Uuid::parse_str(&s).ok())
        .collect())
}

/// See [`Cache::delete_requirement`].
// trace:TASK-1515 | ai:claude
fn delete_requirement_on(conn: &Connection, id: &Uuid) -> Result<()> {
    delete_one_uncommitted(conn, id)?;
    // BUG-764: the row is GONE, so every hierarchy edge touching it is dead
    // whichever endpoint authored it — purge beyond the author-scoped delete
    // above.
    conn.execute(
        "DELETE FROM hierarchy_edges WHERE parent_id = ?1 OR child_id = ?1",
        params![id.to_string()],
    )?;
    Ok(())
}

/// See [`Cache::spec_id_for_uuid`].
// trace:BUG-634 trace:TASK-1515 | ai:claude
fn spec_id_for_uuid_on(conn: &Connection, id: &Uuid) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT spec_id FROM requirements_cache WHERE id = ?1",
            params![id.to_string()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// See [`Cache::uuid_for_spec_id`].
// trace:BUG-636 trace:TASK-1515 | ai:claude
fn uuid_for_spec_id_on(conn: &Connection, spec_id: &str) -> Result<Option<Uuid>> {
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — one indexed
    // equality on the numeric identity key; an exact-literal row wins over a
    // padded twin so a pre-migration collision answers deterministically.
    let id_str: Option<String> = conn
        .query_row(
            "SELECT id FROM requirements_cache \
             WHERE id_key = ?1 OR (id_key IS NULL AND spec_id = ?2 COLLATE NOCASE) \
             ORDER BY (spec_id = ?2 COLLATE NOCASE) DESC, spec_id LIMIT 1",
            params![crate::id_identity::id_key(spec_id), spec_id.trim()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(id_str.and_then(|s| Uuid::parse_str(&s).ok()))
}

/// The value stored in the `id_key` / `agreed_id_key` cache columns: the
/// numeric identity key, or NULL for an absent/blank id.
// trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
fn id_key_column(id: Option<&str>) -> Option<String> {
    id.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(crate::id_identity::id_key)
}

fn delete_one_uncommitted(conn: &Connection, id: &Uuid) -> Result<()> {
    let id_str = id.to_string();
    conn.execute(
        "DELETE FROM requirements_cache WHERE id = ?1",
        params![id_str],
    )?;
    conn.execute(
        "DELETE FROM requirements_fts WHERE id = ?1",
        params![id_str],
    )?;
    // TASK-955: clear the hierarchy edges this row AUTHORED — insert_edges
    // re-derives them from the fresh record. Edges authored by OTHER specs
    // survive even when they touch this id: they belong to that endpoint's
    // record and are refreshed when it is rewritten / on the next full rebuild.
    // BUG-764: the old predicate (`parent_id = ?1 OR child_id = ?1`) deleted
    // the OTHER endpoint's edges too, so an epic-self write (e.g. a comment
    // add) destroyed the child-authored edges its rollup membership depends on
    // until the next full rebuild. The author_id column makes the delete
    // precise. trace:TASK-955 trace:BUG-764 | ai:claude
    conn.execute(
        "DELETE FROM hierarchy_edges WHERE author_id = ?1",
        params![id_str],
    )?;
    Ok(())
}

/// Rank of a cache-stored `req_type` string (the `format!("{:?}", …)` Debug
/// form `insert_one` writes) — mirrors
/// [`crate::models::RequirementType::hierarchy_rank`] without a parse. An
/// unknown/absent type defaults to child-rank (2) so a dangling parent-ref does
/// not invert an edge.
// trace:TASK-1074 | ai:claude
fn rank_from_cache_type(s: &str) -> u8 {
    match s {
        "Epic" => 0,
        "Story" => 1,
        _ => 2,
    }
}

/// Write a single spec's parent->child hierarchy edges into the
/// `hierarchy_edges` table, oriented by the same shared rank rule the full
/// rebuild uses (`graph_walk::orient_hierarchy_edge`). The target's rank is read
/// from its cache row (child-rank if it is not yet cached — the full rebuild
/// re-derives the authoritative orientation from both endpoints' types, the same
/// authoritative-after-rebuild contract as in_degree/blocked). Idempotent via
/// the (parent_id, child_id) primary key (`INSERT OR IGNORE`).
// trace:TASK-955 trace:TASK-1074 | ai:claude
fn insert_edges(conn: &Connection, req: &Requirement) -> Result<()> {
    let src_rank = req.req_type.hierarchy_rank();
    for rel in &req.relationships {
        let tgt_rank = conn
            .query_row(
                "SELECT req_type FROM requirements_cache WHERE id = ?1",
                params![rel.target_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .map(|s| rank_from_cache_type(&s))
            .unwrap_or(2);
        if let Some((parent, child)) = crate::graph_walk::orient_hierarchy_edge(
            req.id,
            src_rank,
            &rel.rel_type,
            rel.target_id,
            tgt_rank,
        ) {
            conn.execute(
                "INSERT OR IGNORE INTO hierarchy_edges (parent_id, child_id, author_id)
                 VALUES (?1, ?2, ?3)",
                params![parent.to_string(), child.to_string(), req.id.to_string()],
            )?;
        }
    }
    Ok(())
}

/// Compute the relative YAML path inside the git store for a requirement.
/// Mirrors the layout used by `GitBackend` (objects/<TYPE>/<shard>/<spec_id>.yaml).
fn yaml_path_for(req: &Requirement) -> String {
    let prefix = req
        .spec_id
        .as_deref()
        .and_then(|s| s.split('-').next())
        .unwrap_or("SPEC");
    let spec_id = req.spec_id.clone().unwrap_or_else(|| req.id.to_string());
    format!("objects/{}/000/{}.yaml", prefix, spec_id)
}

#[cfg(test)]
mod tests {
    // trace:BUG-2597 | ai:codex
    #[test]
    fn bug2597_cache_rebuild_and_upsert_project_terminal_history() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).unwrap();
        let mut store = RequirementsStore::new();
        for (id, status) in [
            ("TASK-25970", RequirementStatus::Completed),
            ("TASK-25971", RequirementStatus::Rejected),
            ("TASK-25972", RequirementStatus::Superseded),
        ] {
            let mut req = sample_req(id, "historical terminal");
            req.status = status.clone();
            for date in ["2026-03-01T00:00:00Z", "2026-01-01T00:00:00Z"] {
                let mut entry = crate::models::HistoryEntry::new(
                    "operator".into(),
                    vec![Requirement::field_change(
                        "status",
                        "Draft".into(),
                        status.to_string(),
                    )],
                );
                entry.timestamp = date.parse().unwrap();
                req.history.push(entry);
            }
            store.requirements.push(req);
        }
        cache.rebuild_from_store(&store, "head").unwrap();
        let read_dates = || {
            let conn = Connection::open(&path).unwrap();
            let mut stmt = conn
                .prepare("SELECT completed_at, closed_at FROM requirements_cache ORDER BY spec_id")
                .unwrap();
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let date = Some("2026-03-01T00:00:00+00:00".to_string());
        let expected = vec![(date.clone(), None), (None, date.clone()), (None, date)];
        assert_eq!(read_dates(), expected);
        for req in &mut store.requirements {
            req.modified_at = chrono::Utc::now();
            cache.upsert_requirement(req).unwrap();
        }
        assert_eq!(read_dates(), expected);
    }

    // trace:BUG-1793 | ai:antigravity
    #[test]
    fn test_cache_round_trip_of_deferred_reason() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("test.db");
        let cache = Cache::open(&path).unwrap();

        let mut req = sample_req("TASK-42", "held task");
        req.deferred = true;
        req.deferred_reason = Some("waiting for ops".into());
        req.deferred_until = Some("next week".into());

        cache.upsert_requirement(&req)?;

        let loaded = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::Both,
                ..Default::default()
            })?
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(loaded.deferred_reason.as_deref(), Some("waiting for ops"));
        assert_eq!(loaded.deferred_until.as_deref(), Some("next week"));
        Ok(())
    }
    use super::super::cache_lock::{
        foreign_writer_holds_lock, observe_cache_lock, remove_cache_lock_info,
        write_cache_lock_info,
    };
    use super::*;
    use crate::models::{
        ImplementationInfo, RequirementPriority, RequirementStatus, RequirementType,
    };
    use tempfile::tempdir;

    fn sample_req(spec_id: &str, title: &str) -> Requirement {
        let mut r = Requirement::new(title.into(), "desc".into());
        r.spec_id = Some(spec_id.into());
        r.owner = "joe".into();
        r.feature = "storage".into();
        r.tags.insert("a".into());
        r.tags.insert("b".into());
        r
    }

    fn rel(rel_type: RelationshipType, target: Uuid) -> Relationship {
        Relationship {
            rel_type,
            target_id: target,
            created_at: None,
            created_by: None,
        }
    }

    /// STORY-632: a synthetic star graph — one hub with N inbound + M outbound
    /// edges — exercises the separate-axis degree computation and the
    /// type-weighted heft score.
    #[test]
    fn compute_degrees_counts_inbound_and_outbound_separately() {
        // Hub HUB-1 has 2 outbound edges (→ OUT-1, → OUT-2) and 3 inbound
        // edges (IN-1, IN-2, IN-3 each point at it).
        let hub = sample_req("HUB-1", "hub");
        let out1 = sample_req("OUT-1", "out1");
        let out2 = sample_req("OUT-2", "out2");
        let in1 = sample_req("IN-1", "in1");
        let in2 = sample_req("IN-2", "in2");
        let in3 = sample_req("IN-3", "in3");

        let (hub_id, out1_id, out2_id) = (hub.id, out1.id, out2.id);

        let mut hub = hub;
        hub.relationships
            .push(rel(RelationshipType::Blocks, out1_id)); // weight 3
        hub.relationships
            .push(rel(RelationshipType::References, out2_id)); // weight 1

        let mut in1 = in1;
        in1.relationships
            .push(rel(RelationshipType::BlockedBy, hub_id)); // weight 3
        let mut in2 = in2;
        in2.relationships
            .push(rel(RelationshipType::Parent, hub_id)); // weight 2
        let mut in3 = in3;
        in3.relationships
            .push(rel(RelationshipType::References, hub_id)); // weight 1

        let mut store = RequirementsStore::new();
        store.requirements.extend([hub, out1, out2, in1, in2, in3]);

        let degrees = compute_degrees(&store);
        let hub_d = degrees.get(&hub_id).copied().unwrap();
        assert_eq!(hub_d.in_degree, 3, "3 specs point at the hub");
        assert_eq!(hub_d.out_degree, 2, "hub has 2 outbound edges");
        // heft = outbound (3 + 1) + inbound (3 + 2 + 1) = 10
        assert_eq!(hub_d.heft, 10);

        // A pure leaf target of an outbound edge gets in_degree 1, out 0.
        let out1_d = degrees.get(&out1_id).copied().unwrap();
        assert_eq!(out1_d.in_degree, 1);
        assert_eq!(out1_d.out_degree, 0);
        assert_eq!(out1_d.heft, 3); // the inbound Blocks edge, weight 3
    }

    /// TASK-902: the cache-projected `blocked` flag matches the edge-walk
    /// result. A fixture with BlockedBy chains — an incomplete blocker, a
    /// Completed blocker, a dangling blocker, and an unblocked spec — is
    /// rebuilt into the cache; every row's cached `blocked` flag must equal
    /// both `compute_blocked` and `pickability::blocked_by_incomplete` over the
    /// full store (correctness: same WHICH-is-blocked set, just cache-fast).
    #[test]
    fn cache_blocked_flag_matches_edge_walk() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // lone: no edges → never blocked.
        let lone = sample_req("FR-1-001", "lone");
        // blocker_open: an Approved spec used as a live blocker.
        let mut blocker_open = sample_req("FR-1-002", "blocker-open");
        blocker_open.status = RequirementStatus::Approved;
        // blocker_done: a Completed spec — blocking it does NOT block.
        let mut blocker_done = sample_req("FR-1-003", "blocker-done");
        blocker_done.status = RequirementStatus::Completed;

        let (open_id, done_id) = (blocker_open.id, blocker_done.id);
        // A target id with no requirement in the store → dangling edge.
        let dangling_id = Uuid::new_v4();

        // dep_open: blocked by an incomplete blocker → BLOCKED.
        let mut dep_open = sample_req("FR-1-010", "dep-open");
        dep_open
            .relationships
            .push(rel(RelationshipType::BlockedBy, open_id));
        // dep_done: blocked only by a Completed blocker → NOT blocked.
        let mut dep_done = sample_req("FR-1-011", "dep-done");
        dep_done
            .relationships
            .push(rel(RelationshipType::BlockedBy, done_id));
        // dep_mixed: blocked by both a Completed and an incomplete blocker →
        // BLOCKED (any incomplete blocker blocks).
        let mut dep_mixed = sample_req("FR-1-012", "dep-mixed");
        dep_mixed
            .relationships
            .push(rel(RelationshipType::BlockedBy, done_id));
        dep_mixed
            .relationships
            .push(rel(RelationshipType::BlockedBy, open_id));
        // dep_dangling: blocked by an unresolvable target → BLOCKED (defensive).
        let mut dep_dangling = sample_req("FR-1-013", "dep-dangling");
        dep_dangling
            .relationships
            .push(rel(RelationshipType::BlockedBy, dangling_id));
        // dep_blocks_only: carries a Blocks edge (not BlockedBy) → NOT blocked.
        let mut dep_blocks_only = sample_req("FR-1-014", "dep-blocks-only");
        dep_blocks_only
            .relationships
            .push(rel(RelationshipType::Blocks, open_id));

        let mut store = RequirementsStore::new();
        store.requirements.extend([
            lone,
            blocker_open,
            blocker_done,
            dep_open,
            dep_done,
            dep_mixed,
            dep_dangling,
            dep_blocks_only,
        ]);

        let expected_rows = store.requirements.len();
        assert_eq!(
            cache.rebuild_from_store(&store, "head").unwrap(),
            expected_rows
        );
        assert_eq!(cache.requirement_count().unwrap(), expected_rows);

        // Ground truth: the edge-walk over the full store.
        let expected = compute_blocked(&store);

        // Read every row's cached blocked flag (Both = ignore archive/defer).
        let filter = ListFilter {
            archive: ArchiveFilter::Both,
            defer: DeferFilter::Both,
            ..Default::default()
        };
        let rows = cache.list_summaries(&filter).unwrap();
        assert_eq!(rows.len(), store.requirements.len());

        for row in &rows {
            let want = expected.contains(&row.id);
            assert_eq!(
                row.blocked, want,
                "cache blocked flag for {:?} disagrees with compute_blocked",
                row.spec_id
            );
            // And cross-check directly against the pickability predicate.
            let req = store.requirements.iter().find(|r| r.id == row.id).unwrap();
            assert_eq!(
                row.blocked,
                crate::pickability::blocked_by_incomplete(req, &store),
                "cache blocked flag for {:?} disagrees with blocked_by_incomplete",
                row.spec_id
            );
        }

        // The blocked-axis filter pushes down to the cache: only the three
        // genuinely-blocked specs come back.
        let blocked_filter = ListFilter {
            archive: ArchiveFilter::Both,
            defer: DeferFilter::Both,
            blocked: Some(true),
            ..Default::default()
        };
        let blocked_rows = cache.list_summaries(&blocked_filter).unwrap();
        let blocked_specs: std::collections::HashSet<String> = blocked_rows
            .iter()
            .filter_map(|r| r.spec_id.clone())
            .collect();
        assert_eq!(
            blocked_specs,
            ["FR-1-010", "FR-1-012", "FR-1-013"]
                .into_iter()
                .map(String::from)
                .collect::<std::collections::HashSet<_>>(),
        );
    }

    /// STORY-634: the multi-repo origin dimension round-trips through the
    /// cache projection as its "repo" / "repo/component" display form, with
    /// NULL (None) for single-repo rows.
    // trace:STORY-634 | ai:claude
    #[test]
    fn cache_origin_round_trips() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut repo_only = sample_req("FR-1-030", "repo only");
        repo_only.origin = Some(crate::Origin {
            repo: "api".into(),
            component: None,
        });
        let mut with_component = sample_req("FR-1-031", "with component");
        with_component.origin = Some(crate::Origin {
            repo: "api".into(),
            component: Some("orchestrator".into()),
        });
        let single_repo = sample_req("FR-1-032", "single repo");

        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([repo_only, with_component, single_repo]);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .unwrap();
        let origin_of = |spec: &str| {
            rows.iter()
                .find(|r| r.spec_id.as_deref() == Some(spec))
                .unwrap()
                .origin
                .clone()
        };
        assert_eq!(origin_of("FR-1-030").as_deref(), Some("api"));
        assert_eq!(origin_of("FR-1-031").as_deref(), Some("api/orchestrator"));
        assert_eq!(origin_of("FR-1-032"), None);
    }

    /// FR-283: the numeric weight/score round-trips through the cache
    /// projection, `--sort weight` orders heaviest-first with unweighted rows
    /// last, and the min/max bounds exclude unweighted rows.
    // trace:FR-283 | ai:claude
    #[test]
    fn cache_weight_round_trips_sorts_and_filters() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut heavy = sample_req("FR-1-020", "heavy");
        heavy.weight = Some(9.5);
        let mut light = sample_req("FR-1-021", "light");
        light.weight = Some(0.75);
        let unweighted = sample_req("FR-1-022", "unweighted");

        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([heavy.clone(), light.clone(), unweighted]);
        cache.rebuild_from_store(&store, "head").unwrap();

        // Round-trip: the projected summary carries the weight (None = unset).
        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .unwrap();
        let weight_of = |spec: &str| {
            rows.iter()
                .find(|r| r.spec_id.as_deref() == Some(spec))
                .unwrap()
                .weight
        };
        assert_eq!(weight_of("FR-1-020"), Some(9.5));
        assert_eq!(weight_of("FR-1-021"), Some(0.75));
        assert_eq!(weight_of("FR-1-022"), None);

        // Sort: heaviest first; the unweighted (NULL) row sorts last.
        let sorted = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                sort: SortOrder::WeightDesc,
                ..Default::default()
            })
            .unwrap();
        let order: Vec<&str> = sorted.iter().filter_map(|r| r.spec_id.as_deref()).collect();
        assert_eq!(order, ["FR-1-020", "FR-1-021", "FR-1-022"]);

        // Bounds: inclusive, and an unset weight fails any bound.
        let bounded = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                min_weight: Some(0.75),
                max_weight: Some(5.0),
                ..Default::default()
            })
            .unwrap();
        let bounded_specs: Vec<&str> = bounded
            .iter()
            .filter_map(|r| r.spec_id.as_deref())
            .collect();
        assert_eq!(bounded_specs, ["FR-1-021"]);

        // Single-row upsert path carries the weight too.
        let mut light_edit = light;
        light_edit.weight = Some(12.0);
        cache.upsert_requirement(&light_edit).unwrap();
        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                min_weight: Some(10.0),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].spec_id.as_deref(), Some("FR-1-021"));
        assert_eq!(rows[0].weight, Some(12.0));
    }

    /// STORY-632: the static type-weight table matches the operator-agreed
    /// values (BlockedBy/Blocks=3, Parent/Child=2, Verifies/References/Custom=1,
    /// Duplicate=0).
    #[test]
    fn edge_weight_table_matches_agreed_values() {
        assert_eq!(edge_weight(&RelationshipType::BlockedBy), 3);
        assert_eq!(edge_weight(&RelationshipType::Blocks), 3);
        assert_eq!(edge_weight(&RelationshipType::Parent), 2);
        assert_eq!(edge_weight(&RelationshipType::Child), 2);
        assert_eq!(edge_weight(&RelationshipType::Verifies), 1);
        assert_eq!(edge_weight(&RelationshipType::VerifiedBy), 1);
        assert_eq!(edge_weight(&RelationshipType::References), 1);
        assert_eq!(edge_weight(&RelationshipType::Duplicate), 0);
        assert_eq!(edge_weight(&RelationshipType::Custom("x".into())), 1);
    }

    /// STORY-632: the cache round-trips the new in/out degree + heft columns
    /// across a rebuild, and `degrees_for_id` reads them back.
    #[test]
    fn cache_roundtrips_degree_columns() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut a = sample_req("FR-1-001", "alpha");
        let b = sample_req("FR-1-002", "beta");
        let (a_id, b_id) = (a.id, b.id);
        // a --Blocks--> b  (weight 3). a: out 1, b: in 1.
        a.relationships.push(rel(RelationshipType::Blocks, b_id));

        let mut store = RequirementsStore::new();
        store.requirements.push(a);
        store.requirements.push(b);
        cache.rebuild_from_store(&store, "head").unwrap();

        let a_d = cache.degrees_for_id(&a_id).unwrap();
        assert_eq!(a_d.out_degree, 1);
        assert_eq!(a_d.in_degree, 0);
        assert_eq!(a_d.heft, 3);

        let b_d = cache.degrees_for_id(&b_id).unwrap();
        assert_eq!(b_d.in_degree, 1);
        assert_eq!(b_d.out_degree, 0);
        assert_eq!(b_d.heft, 3);

        // Unknown id → all-zero default.
        assert_eq!(
            cache.degrees_for_id(&Uuid::nil()).unwrap(),
            Degrees::default()
        );
    }

    /// STORY-632: `SortOrder::HeftDesc` orders the most-connected spec first.
    #[test]
    fn list_summaries_sorts_by_heft() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut hub = sample_req("HUB-1", "hub");
        let leaf = sample_req("LEAF-1", "leaf");
        let lonely = sample_req("LONE-1", "lonely");
        hub.relationships
            .push(rel(RelationshipType::Blocks, leaf.id)); // hub heft 3, leaf heft 3

        let mut store = RequirementsStore::new();
        store.requirements.push(hub);
        store.requirements.push(leaf);
        store.requirements.push(lonely); // heft 0
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                sort: SortOrder::HeftDesc,
                ..Default::default()
            })
            .unwrap();
        // Lonely (heft 0) must be last; the two heft-3 specs lead.
        assert_eq!(rows.last().unwrap().spec_id.as_deref(), Some("LONE-1"));
        assert!(rows[0].heft >= rows[2].heft);
    }

    /// TASK-1464: `--sort created` orders newest-created first, independent
    /// of `modified_at`.
    // trace:TASK-1464 | ai:claude
    #[test]
    fn list_summaries_sorts_by_created() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut older = sample_req("FR-1-010", "older");
        older.created_at = "2025-01-01T00:00:00Z".parse().unwrap();
        older.modified_at = "2026-06-01T00:00:00Z".parse().unwrap(); // freshest modified, oldest created

        let mut newer = sample_req("FR-1-011", "newer");
        newer.created_at = "2026-01-01T00:00:00Z".parse().unwrap();
        newer.modified_at = "2026-01-01T00:00:00Z".parse().unwrap();

        let mut store = RequirementsStore::new();
        store.requirements.push(older);
        store.requirements.push(newer);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                sort: SortOrder::CreatedDesc,
                ..Default::default()
            })
            .unwrap();
        let order: Vec<&str> = rows.iter().filter_map(|r| r.spec_id.as_deref()).collect();
        assert_eq!(
            order,
            ["FR-1-011", "FR-1-010"],
            "created DESC must order by created_at, not modified_at"
        );
    }

    /// TASK-1464: `--sort completed` orders the most-recently-completed spec
    /// first; specs with no completion date (not `Completed`) sort last,
    /// deterministically, regardless of their `modified_at`.
    // trace:TASK-1464 | ai:claude
    #[test]
    fn list_summaries_sorts_by_completed_with_missing_dates_last() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut completed_old = sample_req("FR-1-020", "completed old");
        completed_old.status = RequirementStatus::Completed;
        completed_old.modified_at = "2026-01-01T00:00:00Z".parse().unwrap();

        let mut completed_new = sample_req("FR-1-021", "completed new");
        completed_new.status = RequirementStatus::Completed;
        completed_new.modified_at = "2026-06-01T00:00:00Z".parse().unwrap();

        // In-progress, never completed — but touched MOST recently. Must
        // still sort after both Completed rows.
        let mut in_progress = sample_req("FR-1-022", "still open");
        in_progress.status = RequirementStatus::InProgress;
        in_progress.modified_at = "2026-09-01T00:00:00Z".parse().unwrap();

        let mut store = RequirementsStore::new();
        store.requirements.push(completed_old);
        store.requirements.push(completed_new);
        store.requirements.push(in_progress);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                sort: SortOrder::CompletedDesc,
                ..Default::default()
            })
            .unwrap();
        let order: Vec<&str> = rows.iter().filter_map(|r| r.spec_id.as_deref()).collect();
        assert_eq!(
            order,
            ["FR-1-021", "FR-1-020", "FR-1-022"],
            "most-recently-completed first; the never-completed row sorts last despite being freshest-modified"
        );
    }

    /// TASK-1474: `--sort completed` must order on the real `completed_at`
    /// timestamp (STORY-86), not `modified_at` — even when the two disagree.
    // trace:TASK-1474 | ai:claude
    #[test]
    fn list_summaries_sorts_by_real_completed_at_not_modified_at() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // Completed EARLIER (real completion date) but touched MOST recently
        // afterward (e.g. a tag edit) — modified_at is freshest, completed_at
        // is oldest. Must sort AFTER the other completed row.
        let mut edited_after_completion = sample_req("FR-1-030", "completed then edited");
        edited_after_completion.status = RequirementStatus::Completed;
        edited_after_completion.implementation_info = Some(ImplementationInfo {
            completed_at: Some("2026-01-01T00:00:00Z".parse().unwrap()),
            ..Default::default()
        });
        edited_after_completion.modified_at = "2026-09-01T00:00:00Z".parse().unwrap();

        // Completed LATER (real completion date) but never touched again —
        // modified_at is oldest of the two, completed_at is newest. Must
        // sort FIRST despite the stale modified_at.
        let mut completed_recently = sample_req("FR-1-031", "completed recently");
        completed_recently.status = RequirementStatus::Completed;
        completed_recently.implementation_info = Some(ImplementationInfo {
            completed_at: Some("2026-06-01T00:00:00Z".parse().unwrap()),
            ..Default::default()
        });
        completed_recently.modified_at = "2026-06-01T00:00:00Z".parse().unwrap();

        let mut store = RequirementsStore::new();
        store.requirements.push(edited_after_completion);
        store.requirements.push(completed_recently);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                sort: SortOrder::CompletedDesc,
                ..Default::default()
            })
            .unwrap();
        let order: Vec<&str> = rows.iter().filter_map(|r| r.spec_id.as_deref()).collect();
        assert_eq!(
            order,
            ["FR-1-031", "FR-1-030"],
            "completed DESC must order by the real completed_at, not modified_at"
        );
        assert_eq!(
            rows[0].completed_at.as_deref(),
            Some("2026-06-01T00:00:00+00:00")
        );
    }

    /// TASK-1474: a post-completion edit (e.g. a tag or comment add, which
    /// bumps `modified_at` but leaves `completed_at` untouched) must NOT
    /// reorder the `--sort completed` view.
    // trace:TASK-1474 | ai:claude
    #[test]
    fn post_completion_edit_does_not_reorder_completed_sort() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut older = sample_req("FR-1-040", "completed first");
        older.status = RequirementStatus::Completed;
        older.implementation_info = Some(ImplementationInfo {
            completed_at: Some("2026-01-01T00:00:00Z".parse().unwrap()),
            ..Default::default()
        });
        older.modified_at = "2026-01-01T00:00:00Z".parse().unwrap();

        let mut newer = sample_req("FR-1-041", "completed second");
        newer.status = RequirementStatus::Completed;
        newer.implementation_info = Some(ImplementationInfo {
            completed_at: Some("2026-02-01T00:00:00Z".parse().unwrap()),
            ..Default::default()
        });
        newer.modified_at = "2026-02-01T00:00:00Z".parse().unwrap();

        let mut store = RequirementsStore::new();
        store.requirements.push(older.clone());
        store.requirements.push(newer);
        cache.rebuild_from_store(&store, "head").unwrap();

        let filter = ListFilter {
            archive: ArchiveFilter::Both,
            defer: DeferFilter::Both,
            sort: SortOrder::CompletedDesc,
            ..Default::default()
        };
        let before: Vec<String> = cache
            .list_summaries(&filter)
            .unwrap()
            .iter()
            .filter_map(|r| r.spec_id.clone())
            .collect();
        assert_eq!(before, ["FR-1-041", "FR-1-040"]);

        // Simulate a post-completion edit on the OLDER-completed spec (e.g.
        // `aida edit FR-1-040 --add-tag foo`): modified_at jumps to the
        // present, far past `newer`'s modified_at, but completed_at is
        // unchanged.
        older.modified_at = "2026-09-01T00:00:00Z".parse().unwrap();
        older.tags.insert("foo".into());
        cache.upsert_requirement(&older).unwrap();

        let after: Vec<String> = cache
            .list_summaries(&filter)
            .unwrap()
            .iter()
            .filter_map(|r| r.spec_id.clone())
            .collect();
        assert_eq!(
            after, before,
            "a post-completion edit must not reorder the completed-sort view"
        );
    }

    // trace:BUG-2598 | ai:codex
    #[test]
    fn bug2598_rebuild_bounds_wal_and_explicit_checkpoint_truncates() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).unwrap();
        let wal = dir.path().join("cache.db-wal");
        {
            let conn = cache.conn();
            conn.execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                CREATE TABLE padding (data BLOB);
                INSERT INTO padding VALUES (zeroblob(20000000));",
            )
            .unwrap();
        }
        assert!(std::fs::metadata(&wal).unwrap().len() > 16 * 1024 * 1024);
        cache
            .rebuild_from_store(&RequirementsStore::default(), "head")
            .unwrap();
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        {
            let conn = cache.conn();
            conn.execute_batch("INSERT INTO padding VALUES (zeroblob(100));")
                .unwrap();
        }
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        cache.checkpoint_truncate().unwrap();
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    }

    // trace:BUG-2861 | ai:codex
    #[test]
    fn bug2861_empty_stamp_cannot_skip_cache_refresh() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        cache.set_source_head_sha("").unwrap();
        assert!(!cache.is_stale("").unwrap());
        assert!(!refresh_head_reached(&cache.conn(), "", dir.path()).unwrap());
        cache.invalidate_source_head().unwrap();
        assert!(cache.is_stale("").unwrap());
    }

    #[test]
    fn roundtrip_rebuild_and_upsert() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // Initially stale (no recorded SHA).
        assert!(cache.is_stale("anysha").unwrap());

        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("FR-1-001", "first"));
        store.requirements.push(sample_req("FR-1-002", "second"));

        let n = cache.rebuild_from_store(&store, "headsha1").unwrap();
        assert_eq!(n, 2);
        assert_eq!(cache.requirement_count().unwrap(), 2);
        assert!(!cache.is_stale("headsha1").unwrap());
        assert!(cache.is_stale("headsha2").unwrap());

        // Upsert: replace title of an existing requirement.
        let mut updated = store.requirements[0].clone();
        updated.title = "first updated".into();
        cache.upsert_requirement(&updated).unwrap();
        assert_eq!(cache.requirement_count().unwrap(), 2);

        // Delete: remove the second requirement.
        cache.delete_requirement(&store.requirements[1].id).unwrap();
        assert_eq!(cache.requirement_count().unwrap(), 1);
    }

    #[test]
    fn list_summaries_filters_and_orders() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut a = sample_req("FR-1-001", "alpha");
        a.owner = "joe".into();
        let mut b = sample_req("FR-1-002", "beta");
        b.owner = "spock".into();
        let mut c = sample_req("BUG-1-003", "gamma");
        c.owner = "joe".into();
        c.archived = true;
        store.requirements.push(a);
        store.requirements.push(b);
        store.requirements.push(c);

        cache.rebuild_from_store(&store, "head").unwrap();

        // Default filter: skip archived → 2 rows.
        let all = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.len(), 2);

        // Filter by owner.
        let mine = cache
            .list_summaries(&ListFilter {
                owner: Some("joe".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].spec_id.as_deref(), Some("FR-1-001"));

        // ArchiveFilter::Both returns the BUG too.
        let everything = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(everything.len(), 3);
    }

    /// STORY-639: the assignee column round-trips through the cache and the
    /// `assignee` filter narrows to specs assigned to that user (the substrate
    /// behind `aida list --mine` / `--assigned`). trace:STORY-639 | ai:claude
    #[test]
    fn list_summaries_filter_by_assignee() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut a = sample_req("FR-1-001", "alpha");
        a.assignee = Some("alice".into());
        let mut b = sample_req("FR-1-002", "beta");
        b.assignee = Some("bob".into());
        let c = sample_req("FR-1-003", "gamma"); // unassigned
        store.requirements.push(a);
        store.requirements.push(b);
        store.requirements.push(c);

        cache.rebuild_from_store(&store, "head").unwrap();

        // The assignee column round-trips (None for the unassigned row).
        let all = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .unwrap();
        let by_id = |id: &str| {
            all.iter()
                .find(|r| r.spec_id.as_deref() == Some(id))
                .unwrap()
        };
        assert_eq!(by_id("FR-1-001").assignee.as_deref(), Some("alice"));
        assert_eq!(by_id("FR-1-003").assignee, None);

        // Filter to alice's work only.
        let alices = cache
            .list_summaries(&ListFilter {
                assignee: Some("alice".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(alices.len(), 1);
        assert_eq!(alices[0].spec_id.as_deref(), Some("FR-1-001"));

        // An unassigned filter target matches nothing.
        let nobody = cache
            .list_summaries(&ListFilter {
                assignee: Some("carol".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(nobody.is_empty());
    }

    /// STORY-662: the `owner_or_assignee` filter (behind `aida list --user
    /// <name>` / `me` / `user:<name>`) matches a spec the person OWNS or is
    /// ASSIGNED — broader than the owner-only or assignee-only filters.
    /// trace:STORY-662 | ai:claude
    #[test]
    fn list_summaries_filter_by_owner_or_assignee() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        // owned by joe (sample_req default), unassigned.
        let owned = sample_req("FR-1-001", "owned-by-joe");
        // owned by spock, ASSIGNED to joe.
        let mut assigned = sample_req("FR-1-002", "assigned-to-joe");
        assigned.owner = "spock".into();
        assigned.assignee = Some("joe".into());
        // neither owned by nor assigned to joe.
        let mut neither = sample_req("FR-1-003", "spocks");
        neither.owner = "spock".into();
        neither.assignee = Some("uhura".into());
        store.requirements.push(owned);
        store.requirements.push(assigned);
        store.requirements.push(neither);

        cache.rebuild_from_store(&store, "head").unwrap();

        // joe's view: the owned one AND the assigned-to-joe one, not spock's.
        let joes = cache
            .list_summaries(&ListFilter {
                owner_or_assignee: Some("joe".into()),
                ..Default::default()
            })
            .unwrap();
        let mut ids: Vec<&str> = joes.iter().filter_map(|r| r.spec_id.as_deref()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["FR-1-001", "FR-1-002"]);

        // A handle that neither owns nor is assigned anything matches nothing.
        let nobody = cache
            .list_summaries(&ListFilter {
                owner_or_assignee: Some("carol".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(nobody.is_empty());
    }

    // TASK-845: the assignee filter ORs in the canonical person's aliases, so
    // `--mine` / `--assigned` surfaces specs assigned under ANY of one human's
    // cross-host owner strings. Empty `assignee_aliases` keeps the plain match.
    // trace:TASK-845 | ai:claude
    #[test]
    fn list_summaries_assignee_filter_matches_person_aliases() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut a = sample_req("FR-1-001", "assigned-to-sam");
        a.assignee = Some("sam".into());
        let mut b = sample_req("FR-1-002", "assigned-to-alias");
        b.assignee = Some("sam.reed@example.com".into());
        let mut c = sample_req("FR-1-003", "assigned-to-stranger");
        c.assignee = Some("uhura".into());
        store.requirements.push(a);
        store.requirements.push(b);
        store.requirements.push(c);
        cache.rebuild_from_store(&store, "head").unwrap();

        // Plain assignee filter (no aliases) → only the exact handle.
        let plain = cache
            .list_summaries(&ListFilter {
                assignee: Some("sam".into()),
                ..Default::default()
            })
            .unwrap();
        let ids: Vec<&str> = plain.iter().filter_map(|r| r.spec_id.as_deref()).collect();
        assert_eq!(ids, vec!["FR-1-001"], "no aliases → single-handle match");

        // With the person's aliases expanded → both sam and the linked alias.
        let mut sams = cache
            .list_summaries(&ListFilter {
                assignee: Some("sam".into()),
                assignee_aliases: vec!["sam.reed@example.com".into()],
                ..Default::default()
            })
            .unwrap();
        sams.sort_by(|x, y| x.spec_id.cmp(&y.spec_id));
        let ids: Vec<&str> = sams.iter().filter_map(|r| r.spec_id.as_deref()).collect();
        assert_eq!(
            ids,
            vec!["FR-1-001", "FR-1-002"],
            "alias-expanded filter spans both owner strings, never the stranger"
        );
    }

    /// TASK-527: `--tags aida:queue:*` prefix-glob matches every tag under the
    /// `aida:queue:` surface plus an exact bare `aida:queue`, and never a
    /// sibling surface; exact match still works.
    #[test]
    fn list_summaries_tag_prefix_glob() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut work = sample_req("TASK-1", "work");
        work.tags.insert("aida:queue:work".into());
        let mut list = sample_req("TASK-2", "list");
        list.tags.insert("aida:queue:list".into());
        let mut bare = sample_req("TASK-3", "bare");
        bare.tags.insert("aida:queue".into());
        let mut status = sample_req("TASK-4", "status");
        status.tags.insert("aida:status".into());
        store.requirements.extend([work, list, bare, status]);
        cache.rebuild_from_store(&store, "head").unwrap();

        let glob = cache
            .list_summaries(&ListFilter {
                tags: vec!["aida:queue:*".into()],
                ..Default::default()
            })
            .unwrap();
        // work + list (prefix) + bare (exact via glob) = 3; aida:status excluded.
        assert_eq!(glob.len(), 3, "prefix-glob over the queue surface");

        let exact = cache
            .list_summaries(&ListFilter {
                tags: vec!["aida:status".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(exact.len(), 1, "exact match unaffected");
    }

    /// trace:TASK-132 | ai:codex
    #[test]
    fn list_summaries_combines_status_type_and_priority_with_and() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut exact = sample_req("TASK-132-001", "approved low task");
        exact.status = RequirementStatus::Approved;
        exact.priority = RequirementPriority::Low;
        exact.req_type = RequirementType::Task;

        let mut wrong_priority = sample_req("TASK-132-002", "approved medium task");
        wrong_priority.status = RequirementStatus::Approved;
        wrong_priority.priority = RequirementPriority::Medium;
        wrong_priority.req_type = RequirementType::Task;

        let mut wrong_status = sample_req("TASK-132-003", "planned low task");
        wrong_status.status = RequirementStatus::Planned;
        wrong_status.priority = RequirementPriority::Low;
        wrong_status.req_type = RequirementType::Task;

        let mut wrong_type = sample_req("BUG-132-004", "approved low bug");
        wrong_type.status = RequirementStatus::Approved;
        wrong_type.priority = RequirementPriority::Low;
        wrong_type.req_type = RequirementType::Bug;

        store.requirements.push(exact);
        store.requirements.push(wrong_priority);
        store.requirements.push(wrong_status);
        store.requirements.push(wrong_type);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                status: Some("approved".into()),
                req_type: Some("Task".into()),
                priority: Some("low".into()),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].spec_id.as_deref(), Some("TASK-132-001"));
    }

    /// trace:TASK-0415 — a comma-separated status spec is a logical OR within
    /// the status axis, and still composes with other filters via AND.
    #[test]
    fn list_summaries_status_comma_is_or() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut draft = sample_req("TASK-415-001", "draft task");
        draft.status = RequirementStatus::Draft;
        let mut approved = sample_req("TASK-415-002", "approved task");
        approved.status = RequirementStatus::Approved;
        let mut planned = sample_req("TASK-415-003", "planned task");
        planned.status = RequirementStatus::Planned;
        store.requirements.push(draft);
        store.requirements.push(approved);
        store.requirements.push(planned);
        cache.rebuild_from_store(&store, "head").unwrap();

        // Draft OR Approved → two rows, Planned excluded.
        let rows = cache
            .list_summaries(&ListFilter {
                status: Some("Draft,Approved".into()),
                ..Default::default()
            })
            .unwrap();
        let mut ids: Vec<_> = rows.iter().filter_map(|r| r.spec_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["TASK-415-001", "TASK-415-002"]);

        // A single value still behaves like equality (backward compat).
        let one = cache
            .list_summaries(&ListFilter {
                status: Some("Planned".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].spec_id.as_deref(), Some("TASK-415-003"));
    }

    /// trace:STORY-441 | ai:claude
    #[test]
    fn archive_filter_non_archived_only_excludes_archived() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let active = sample_req("FR-1-001", "active");
        let mut archived = sample_req("FR-1-002", "archived");
        archived.archived = true;
        archived.archived_at = Some(chrono::Utc::now());
        store.requirements.push(active);
        store.requirements.push(archived);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::NonArchivedOnly,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "active");
    }

    /// trace:STORY-441 | ai:claude
    #[test]
    fn archive_filter_archived_only_returns_only_archived() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let active = sample_req("FR-1-001", "active");
        let mut archived = sample_req("FR-1-002", "archived");
        archived.archived = true;
        archived.archived_at = Some(chrono::Utc::now());
        store.requirements.push(active);
        store.requirements.push(archived);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::ArchivedOnly,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "archived");
        assert!(rows[0].archived);
        assert!(rows[0].archived_at.is_some());
    }

    /// trace:STORY-441 | ai:claude
    #[test]
    fn archive_filter_both_returns_everything() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let active = sample_req("FR-1-001", "active");
        let mut archived = sample_req("FR-1-002", "archived");
        archived.archived = true;
        archived.archived_at = Some(chrono::Utc::now());
        store.requirements.push(active);
        store.requirements.push(archived);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2);
    }

    /// trace:STORY-441 | ai:claude
    #[test]
    fn archived_at_round_trips_through_cache() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut req = sample_req("FR-1-001", "archived");
        req.archived = true;
        let ts = chrono::Utc::now();
        req.archived_at = Some(ts);
        store.requirements.push(req);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                ..Default::default()
            })
            .unwrap();
        let row = rows.into_iter().next().expect("at least one row");
        let raw = row.archived_at.expect("archived_at should be set");
        // Parses back as the same instant (round-trips to millisecond
        // resolution at minimum — RFC3339 keeps full precision).
        let parsed = chrono::DateTime::parse_from_rfc3339(&raw).unwrap();
        assert_eq!(
            parsed.with_timezone(&chrono::Utc).timestamp_millis(),
            ts.timestamp_millis()
        );
    }

    /// trace:STORY-584 | ai:claude
    #[test]
    fn defer_filter_non_deferred_only_excludes_deferred() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let active = sample_req("FR-1-001", "active");
        let mut deferred = sample_req("FR-1-002", "deferred");
        deferred.deferred = true;
        deferred.deferred_at = Some(chrono::Utc::now());
        deferred.deferred_until = Some("when the shelf grows".into());
        store.requirements.push(active);
        store.requirements.push(deferred);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::NonDeferredOnly,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "active");
    }

    /// The legacy `deferred:*` parking tag is honored by the default view even
    /// when the flag is unset (honor-both migration). trace:STORY-584 | ai:claude
    #[test]
    fn defer_filter_honors_legacy_deferred_tag() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let active = sample_req("FR-1-001", "active");
        let mut tagged = sample_req("FR-1-002", "tag-deferred");
        tagged.tags.insert("deferred:stabilization-first".into());
        store.requirements.push(active);
        store.requirements.push(tagged);
        cache.rebuild_from_store(&store, "head").unwrap();

        // Default hides the tag-deferred spec...
        let active_rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::NonDeferredOnly,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(active_rows.len(), 1);
        assert_eq!(active_rows[0].title, "active");

        // ...and DeferredOnly surfaces it despite the unset flag.
        let deferred_rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::DeferredOnly,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(deferred_rows.len(), 1);
        assert_eq!(deferred_rows[0].title, "tag-deferred");
        assert!(!deferred_rows[0].deferred); // flag unset; matched by tag
    }

    /// trace:STORY-584 | ai:claude
    #[test]
    fn defer_filter_deferred_only_returns_flag_and_tag_deferred() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("FR-1-001", "active"));
        let mut flagged = sample_req("FR-1-002", "flag-deferred");
        flagged.deferred = true;
        let mut tagged = sample_req("FR-1-003", "tag-deferred");
        tagged.tags.insert("deferred:on-demand".into());
        store.requirements.push(flagged);
        store.requirements.push(tagged);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::DeferredOnly,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.title != "active"));
    }

    /// trace:STORY-584 | ai:claude
    #[test]
    fn defer_filter_both_returns_everything() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("FR-1-001", "active"));
        let mut deferred = sample_req("FR-1-002", "deferred");
        deferred.deferred = true;
        store.requirements.push(deferred);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2);
    }

    /// The defer axis is orthogonal to the archive axis — each filters
    /// independently. trace:STORY-584 | ai:claude
    #[test]
    fn defer_and_archive_axes_compose_independently() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("FR-1-001", "active"));
        let mut deferred = sample_req("FR-1-002", "deferred");
        deferred.deferred = true;
        let mut archived = sample_req("FR-1-003", "archived");
        archived.archived = true;
        store.requirements.push(deferred);
        store.requirements.push(archived);
        cache.rebuild_from_store(&store, "head").unwrap();

        // Default both-axes view: only the active row.
        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::NonArchivedOnly,
                defer: DeferFilter::NonDeferredOnly,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "active");
    }

    /// deferred_at + deferred_until survive the cache round-trip.
    /// trace:STORY-584 | ai:claude
    #[test]
    fn deferred_fields_round_trip_through_cache() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut req = sample_req("FR-1-001", "deferred");
        req.deferred = true;
        let ts = chrono::Utc::now();
        req.deferred_at = Some(ts);
        req.deferred_until = Some("when a slice verb ships".into());
        store.requirements.push(req);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .unwrap();
        let row = rows.into_iter().next().expect("at least one row");
        assert!(row.deferred);
        assert_eq!(
            row.deferred_until.as_deref(),
            Some("when a slice verb ships")
        );
        let raw = row.deferred_at.expect("deferred_at should be set");
        let parsed = chrono::DateTime::parse_from_rfc3339(&raw).unwrap();
        assert_eq!(
            parsed.with_timezone(&chrono::Utc).timestamp_millis(),
            ts.timestamp_millis()
        );
    }

    #[test]
    fn search_uses_fts5() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(sample_req("FR-1-001", "git canonical storage"));
        store
            .requirements
            .push(sample_req("FR-1-002", "react dashboard"));
        store
            .requirements
            .push(sample_req("FR-1-003", "canonical readme"));

        cache.rebuild_from_store(&store, "head").unwrap();

        let hits = cache
            .search(
                "canonical",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly,
            )
            .unwrap();
        assert_eq!(hits.len(), 2);
        let titles: Vec<_> = hits.iter().map(|h| h.title.as_str()).collect();
        assert!(titles.contains(&"git canonical storage"));
        assert!(titles.contains(&"canonical readme"));
    }

    #[test]
    fn search_handles_spec_id_shaped_queries() {
        // trace:BUG-77 | ai:claude
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut a = sample_req("PR-9", "PR-9 thing");
        a.spec_id = Some("PR-9".into());
        store.requirements.push(a);
        store.requirements.push(sample_req("FR-1-002", "unrelated"));

        cache.rebuild_from_store(&store, "head").unwrap();

        // Each of these used to error with `no such column: 9` (or similar).
        for q in &["PR-9", "EPIC-20", "STORY-86", "BUG:78", "*foo", "(a)"] {
            let _ = cache
                .search(
                    q,
                    10,
                    ArchiveFilter::NonArchivedOnly,
                    DeferFilter::NonDeferredOnly,
                )
                .unwrap_or_else(|e| {
                    panic!("search({:?}) errored: {}", q, e);
                });
        }

        // Multi-word still does implicit-AND across tokens.
        let mut s = RequirementsStore::new();
        s.requirements
            .push(sample_req("FR-2-001", "alpha beta gamma"));
        s.requirements.push(sample_req("FR-2-002", "alpha delta"));
        let dir2 = tempdir().unwrap();
        let c2 = Cache::open(dir2.path().join("cache.db")).unwrap();
        c2.rebuild_from_store(&s, "head").unwrap();
        let hits = c2
            .search(
                "alpha beta",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "alpha beta gamma");

        // Empty query: well-formed (returns nothing rather than panicking).
        assert!(cache
            .search(
                "",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly
            )
            .is_ok());
        assert!(cache
            .search(
                "   ",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly
            )
            .is_ok());
    }

    #[test]
    fn search_finds_spec_by_external_ref() {
        // STORY-476: external issue refs are indexed in FTS so a spec is
        // findable by its linear:/jira:/github: pointer.
        // trace:STORY-476 | ai:claude
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        let mut a = sample_req("STORY-476", "external refs");
        a.external_refs = vec!["linear:LIN-123".into(), "github:owner/repo#7".into()];
        store.requirements.push(a);
        store.requirements.push(sample_req("FR-1-002", "unrelated"));

        cache.rebuild_from_store(&store, "head").unwrap();

        let hits = cache
            .search(
                "LIN-123",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly,
            )
            .unwrap();
        assert_eq!(
            hits.len(),
            1,
            "should find the spec carrying linear:LIN-123"
        );
        assert_eq!(hits[0].spec_id.as_deref(), Some("STORY-476"));

        // The other ref's token is searchable too.
        let hits2 = cache
            .search(
                "owner",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly,
            )
            .unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].spec_id.as_deref(), Some("STORY-476"));
    }

    #[test]
    fn old_schema_fts_cache_self_heals_on_open() {
        // BUG-485: a cache whose `requirements_fts` predates the
        // `external_refs` column must drop + rebuild on open rather than
        // hard-erroring on the next write with `table requirements_fts has no
        // column named external_refs`. Worst-case: the on-disk schema_version
        // already matches the current SCHEMA_VERSION (the bump was missed /
        // the FTS table drifted), so a version-stamp check alone would NOT
        // fire — the structural drift detector must.
        // trace:BUG-485
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");

        // Hand-build an OLD-schema cache: the FTS table is the pre-STORY-476
        // 5-column shape (no `external_refs`), but the meta version is stamped
        // to the CURRENT value to prove the trap a pure version-check leaves.
        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cache_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE VIRTUAL TABLE requirements_fts USING fts5(
                     id UNINDEXED, spec_id, agreed_id, title, description,
                     tokenize = 'porter unicode61'
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, SCHEMA_VERSION],
            )
            .unwrap();
            // Stamp a head SHA so a naive open would think the cache is fresh.
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "stalehead"],
            )
            .unwrap();
        }

        // Open with the current binary — must self-heal (drop drifted table)
        // and clear the stamped head SHA so the next read rebuilds from git.
        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            cache.source_head_sha().unwrap().is_none(),
            "self-heal should invalidate the recorded head SHA so a rebuild fires"
        );

        // A write that uses the new `external_refs` FTS column must now
        // succeed (would have hard-errored against the old table).
        let mut store = RequirementsStore::new();
        let mut a = sample_req("BUG-485", "fts drift heals");
        a.external_refs = vec!["linear:LIN-485".into()];
        store.requirements.push(a);
        cache
            .rebuild_from_store(&store, "newhead")
            .expect("rebuild against the healed FTS schema must succeed");

        // And the external ref is searchable, proving the column is live.
        let hits = cache
            .search(
                "LIN-485",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].spec_id.as_deref(), Some("BUG-485"));
    }

    #[test]
    fn fts_schema_drift_detects_missing_column_only() {
        // trace:BUG-485 — the detector must fire on a drifted (old) FTS table
        // and stay quiet on a current one and on a fresh (absent) one.
        let dir = tempdir().unwrap();

        // Absent table → not drifted (fresh apply will create it).
        let fresh = Connection::open(dir.path().join("fresh.db")).unwrap();
        assert!(!fts_schema_drifted(&fresh));

        // Old 5-column FTS table → drifted.
        let old = Connection::open(dir.path().join("old.db")).unwrap();
        old.execute_batch(
            "CREATE VIRTUAL TABLE requirements_fts USING fts5(
                 id UNINDEXED, spec_id, agreed_id, title, description
             );",
        )
        .unwrap();
        assert!(fts_schema_drifted(&old));

        // Current schema → not drifted (no spurious rebuild on normal runs).
        let current = Connection::open(dir.path().join("current.db")).unwrap();
        current.execute_batch(SCHEMA_SQL).unwrap();
        assert!(!fts_schema_drifted(&current));
    }

    #[test]
    fn old_schema_cache_missing_column_self_heals_on_open() {
        // BUG-627: a cache whose `requirements_cache` table predates the
        // `blocked` column (TASK-902) must drop + rebuild on open rather than
        // hard-erroring with `table requirements_cache has no column named
        // blocked`. Worst-case (the operator's actual hit): the on-disk
        // schema_version already matches the CURRENT SCHEMA_VERSION and the head
        // SHA is stamped — `aida cache status` reports FRESH — yet the table is
        // missing the column because a concurrent older-schema binary built it
        // (or a torn rebuild). A version-stamp + HEAD-SHA check alone would NOT
        // fire here; the structural column-existence detector must.
        // trace:BUG-627
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");

        // Hand-build an OLD-schema cache: the requirements_cache table is the
        // pre-TASK-902 shape (no `blocked` column), but the meta version is
        // stamped to the CURRENT value and a head SHA is recorded to prove the
        // FRESH-but-broken trap a pure version/SHA check leaves.
        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cache_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE requirements_cache (
                     id TEXT PRIMARY KEY NOT NULL,
                     spec_id TEXT,
                     agreed_id TEXT,
                     title TEXT NOT NULL,
                     description TEXT NOT NULL DEFAULT '',
                     status TEXT NOT NULL,
                     priority TEXT NOT NULL,
                     owner TEXT NOT NULL DEFAULT '',
                     assignee TEXT,
                     feature TEXT NOT NULL DEFAULT '',
                     req_type TEXT NOT NULL,
                     tags_json TEXT NOT NULL DEFAULT '[]',
                     created_at TEXT NOT NULL,
                     modified_at TEXT NOT NULL,
                     archived INTEGER NOT NULL DEFAULT 0,
                     archived_at TEXT,
                     deferred INTEGER NOT NULL DEFAULT 0,
                     deferred_at TEXT,
                     deferred_until TEXT,
                     in_degree INTEGER NOT NULL DEFAULT 0,
                     out_degree INTEGER NOT NULL DEFAULT 0,
                     heft INTEGER NOT NULL DEFAULT 0,
                     -- NOTE: no `blocked` column — pre-TASK-902 shape.
                     yaml_path TEXT NOT NULL
                 );
                 CREATE VIRTUAL TABLE requirements_fts USING fts5(
                     id UNINDEXED, spec_id, agreed_id, title, description, external_refs,
                     tokenize = 'porter unicode61'
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, SCHEMA_VERSION],
            )
            .unwrap();
            // Stamp a head SHA so a naive open would think the cache is fresh.
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "stalehead"],
            )
            .unwrap();
        }

        // Open with the current binary — must self-heal (drop the drifted table)
        // and clear the stamped head SHA so the next read rebuilds from git.
        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            cache.source_head_sha().unwrap().is_none(),
            "self-heal should invalidate the recorded head SHA so a rebuild fires"
        );

        // A rebuild that writes the `blocked` column must now succeed (would have
        // hard-errored against the old table). This is the `insert_one` write
        // path the operator's `aida show`/`list` exercised.
        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(sample_req("BUG-627", "blocked drift heals"));
        cache
            .rebuild_from_store(&store, "newhead")
            .expect("rebuild against the healed cache schema must succeed");

        // And a query touching the `blocked` column must succeed, not error.
        let rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .expect("list reading the `blocked` column must succeed after self-heal");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].spec_id.as_deref(), Some("BUG-627"));
    }

    // TASK-1478: a stored version OLDER than this binary's still migrates
    // (unchanged behavior). Build a fully healthy CURRENT-shaped cache, but
    // stamp its version one below `SCHEMA_VERSION` — the pre-fix `!=` check
    // and the new ordered check must agree here: drop + rebuild + re-stamp to
    // the binary's own (higher) version + invalidate the head SHA.
    #[test]
    fn older_stored_version_migrates_and_bumps_stamp_to_current() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let current: u64 = SCHEMA_VERSION.parse().unwrap();
        let older = (current - 1).to_string();

        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, older],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "oldhead"],
            )
            .unwrap();
        }

        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            cache.source_head_sha().unwrap().is_none(),
            "an older stamp must still migration-drop, invalidating the head SHA"
        );
        assert_eq!(
            cache.get_meta(META_KEY_SCHEMA_VERSION).unwrap().as_deref(),
            Some(SCHEMA_VERSION),
            "post-migration stamp must be this binary's own (higher) version"
        );
    }

    // TASK-1478: the core fix. A stored version NEWER than this binary's — the
    // shape a newer dev build already migrated to — must NOT be dropped and
    // rebuilt by an older binary as long as every column this binary needs is
    // present. Before the fix this alternated full rebuilds between a dev
    // binary and an installed one on every open.
    #[test]
    fn newer_stored_version_with_no_drift_is_left_alone() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let current: u64 = SCHEMA_VERSION.parse().unwrap();
        let newer = (current + 1).to_string();

        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, newer],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "futurehead"],
            )
            .unwrap();
        }

        let cache = Cache::open(&cache_path).unwrap();
        assert_eq!(
            cache.source_head_sha().unwrap().as_deref(),
            Some("futurehead"),
            "a newer, column-complete stamp must not be migration-dropped — the \
             head SHA (only cleared by a drop) must survive untouched"
        );
        assert_eq!(
            cache.get_meta(META_KEY_SCHEMA_VERSION).unwrap().as_deref(),
            Some(newer.as_str()),
            "an older binary opening a healthy newer cache must NOT downgrade \
             the stamp — the newer binary would then think its own cache needs \
             rebuilding on its next open"
        );
    }

    // TASK-1478: drift beats version order. A stored version NEWER than this
    // binary's, but missing a column this binary needs (the `blocked` column,
    // same drifted shape as BUG-627), must still migrate — and the stamp
    // written afterward is THIS binary's own version, not the (now-incorrect)
    // newer one the drop just discarded.
    #[test]
    fn newer_stored_version_missing_required_column_still_migrates() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let current: u64 = SCHEMA_VERSION.parse().unwrap();
        let newer = (current + 1).to_string();

        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            // Simulate a newer schema that is nonetheless missing a column this
            // binary requires (the drift the BUG-627 PRAGMA check exists for).
            // The index on `blocked` must go first — SQLite refuses to drop a
            // column an index still references.
            conn.execute_batch(
                "DROP INDEX idx_cache_blocked;
                 ALTER TABLE requirements_cache DROP COLUMN blocked;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, newer],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "futurehead"],
            )
            .unwrap();
        }

        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            cache.source_head_sha().unwrap().is_none(),
            "a newer-but-drifted stamp must still migration-drop, invalidating \
             the head SHA"
        );
        assert_eq!(
            cache.get_meta(META_KEY_SCHEMA_VERSION).unwrap().as_deref(),
            Some(SCHEMA_VERSION),
            "the drop rebuilds with THIS binary's schema, so the stamp must \
             reflect that — not the higher number the drop just discarded"
        );
        // The rebuilt table must actually have the column back and be usable.
        assert!(!cache_schema_drifted(&cache.conn.lock().unwrap()));
    }

    // TASK-1478 (review follow-up): a full rebuild must stamp its OWN version
    // unconditionally — even DOWNGRADING a higher pre-existing stamp — or an
    // older binary's rebuild (which writes rows without a column a newer
    // binary added) leaves the newer stamp in place, and the newer binary's
    // next `open()` sees "stamp already current" and never re-migrates to
    // refill the column: the column is then silently wrong across the whole
    // store. Walks the full scenario: (1) a newer stamp is on disk, (2) an
    // older binary's rebuild downgrades it to its own version, (3) that
    // downgrade is what lets a genuinely newer binary detect on its next
    // open that it must re-migrate — proven by
    // `older_stored_version_migrates_and_bumps_stamp_to_current`, whose setup
    // is exactly the post-step-2 state this test produces (a stamp older
    // than `SCHEMA_VERSION`) — while a SAME-version reopen right after step 2
    // is confirmed here to be a steady-state no-op, so the fix doesn't loop
    // on every alternation.
    #[test]
    fn rebuild_from_store_downgrades_a_newer_stamp_so_a_later_open_can_remigrate() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let current: u64 = SCHEMA_VERSION.parse().unwrap();
        let newer = (current + 1).to_string();

        // Step 1: a newer stamp is already on disk, as if a newer binary had
        // built this cache. Healthy, column-complete schema — the "left
        // alone" shape from `newer_stored_version_with_no_drift_is_left_alone`.
        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, newer],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "fromnewerbinary"],
            )
            .unwrap();
        }

        // Opening with this (older, relative to `newer`) binary must leave
        // the stamp and head SHA untouched.
        let cache = Cache::open(&cache_path).unwrap();
        assert_eq!(
            cache.source_head_sha().unwrap().as_deref(),
            Some("fromnewerbinary")
        );
        assert_eq!(
            cache.get_meta(META_KEY_SCHEMA_VERSION).unwrap().as_deref(),
            Some(newer.as_str())
        );

        // Step 2: this (older) binary does a full rebuild — the operation
        // the bug report is about. It must downgrade the stamp to ITS OWN
        // version rather than leaving `newer` in place.
        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(sample_req("TASK-1478", "older binary rebuild"));
        cache.rebuild_from_store(&store, "olderrebuildsha").unwrap();
        assert_eq!(
            cache.get_meta(META_KEY_SCHEMA_VERSION).unwrap().as_deref(),
            Some(SCHEMA_VERSION),
            "a full rebuild must always stamp its OWN version, even \
             downgrading a higher pre-existing stamp — otherwise a newer \
             binary would trust the stale-but-higher stamp and never \
             re-migrate to refill the column the older rebuild left NULL"
        );

        // Step 3: re-opening with the SAME binary right after must be a
        // steady-state no-op, not another rebuild loop — the stamp now
        // matches this binary's own version exactly.
        let head_after_rebuild = cache.source_head_sha().unwrap();
        let cache2 = Cache::open(&cache_path).unwrap();
        assert_eq!(cache2.source_head_sha().unwrap(), head_after_rebuild);
        assert_eq!(
            cache2.get_meta(META_KEY_SCHEMA_VERSION).unwrap().as_deref(),
            Some(SCHEMA_VERSION)
        );
        // A genuinely newer binary opening THIS post-step-2 state (a stamp
        // strictly older than its own SCHEMA_VERSION) is exactly the
        // scenario `older_stored_version_migrates_and_bumps_stamp_to_current`
        // proves migrates + re-stamps + invalidates the head SHA.
    }

    #[test]
    fn old_schema_cache_missing_completed_at_column_self_heals_on_open() {
        // TASK-1474: a cache whose `requirements_cache` table predates the
        // `completed_at` column must drop + rebuild on open rather than
        // hard-erroring with `table requirements_cache has no column named
        // completed_at` — same BUG-627 self-heal contract as `blocked`,
        // `origin`, etc. The on-disk schema_version is stamped CURRENT and a
        // head SHA is recorded, so only the structural column check catches
        // this (a version/SHA check alone would report FRESH).
        // trace:BUG-627 trace:TASK-1474 | ai:claude
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");

        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cache_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE requirements_cache (
                     id TEXT PRIMARY KEY NOT NULL,
                     spec_id TEXT,
                     agreed_id TEXT,
                     title TEXT NOT NULL,
                     description TEXT NOT NULL DEFAULT '',
                     status TEXT NOT NULL,
                     priority TEXT NOT NULL,
                     owner TEXT NOT NULL DEFAULT '',
                     assignee TEXT,
                     feature TEXT NOT NULL DEFAULT '',
                     req_type TEXT NOT NULL,
                     tags_json TEXT NOT NULL DEFAULT '[]',
                     created_at TEXT NOT NULL,
                     modified_at TEXT NOT NULL,
                     archived INTEGER NOT NULL DEFAULT 0,
                     archived_at TEXT,
                     deferred INTEGER NOT NULL DEFAULT 0,
                     deferred_at TEXT,
                     deferred_until TEXT,
                     in_degree INTEGER NOT NULL DEFAULT 0,
                     out_degree INTEGER NOT NULL DEFAULT 0,
                     heft INTEGER NOT NULL DEFAULT 0,
                     blocked INTEGER NOT NULL DEFAULT 0,
                     has_pending_decision INTEGER NOT NULL DEFAULT 0,
                     execution_mode TEXT,
                     weight REAL,
                     origin TEXT,
                     -- NOTE: no `completed_at` column — pre-TASK-1474 shape.
                     yaml_path TEXT NOT NULL
                 );
                 CREATE VIRTUAL TABLE requirements_fts USING fts5(
                     id UNINDEXED, spec_id, agreed_id, title, description, external_refs,
                     tokenize = 'porter unicode61'
                 );
                 CREATE TABLE hierarchy_edges (
                     parent_id TEXT NOT NULL,
                     child_id TEXT NOT NULL,
                     author_id TEXT NOT NULL DEFAULT '',
                     PRIMARY KEY (parent_id, child_id, author_id)
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, SCHEMA_VERSION],
            )
            .unwrap();
            // Stamp a head SHA so a naive open would think the cache is fresh.
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "stalehead"],
            )
            .unwrap();
        }

        // Open with the current binary — must self-heal (drop the drifted
        // table) and clear the stamped head SHA so the next read rebuilds.
        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            cache.source_head_sha().unwrap().is_none(),
            "self-heal should invalidate the recorded head SHA so a rebuild fires"
        );

        // A rebuild that writes the `completed_at` column must now succeed
        // (would have hard-errored against the old table).
        let mut req = sample_req("TASK-1474", "completed_at drift heals");
        req.status = RequirementStatus::Completed;
        req.implementation_info = Some(ImplementationInfo {
            completed_at: Some("2026-09-01T00:00:00Z".parse().unwrap()),
            ..Default::default()
        });
        let mut store = RequirementsStore::new();
        store.requirements.push(req);
        cache
            .rebuild_from_store(&store, "newhead")
            .expect("rebuild against the healed cache schema must succeed");

        // A `--sort completed` query touching the new column must succeed
        // and reflect the real completed_at value, not error.
        let rows = cache
            .list_summaries(&ListFilter {
                sort: SortOrder::CompletedDesc,
                ..Default::default()
            })
            .expect("list reading the `completed_at` column must succeed after self-heal");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].spec_id.as_deref(), Some("TASK-1474"));
        assert_eq!(
            rows[0].completed_at.as_deref(),
            Some("2026-09-01T00:00:00+00:00")
        );
    }

    #[test]
    fn cache_schema_drift_detects_missing_column_only() {
        // trace:BUG-627 — the detector must fire on a drifted (old) cache table
        // and stay quiet on a current one and on a fresh (absent) one.
        let dir = tempdir().unwrap();

        // Absent table → not drifted (fresh apply will create it).
        let fresh = Connection::open(dir.path().join("fresh.db")).unwrap();
        assert!(!cache_schema_drifted(&fresh));

        // Old table missing the `blocked` column → drifted.
        let old = Connection::open(dir.path().join("old.db")).unwrap();
        old.execute_batch(
            "CREATE TABLE requirements_cache (
                 id TEXT PRIMARY KEY NOT NULL,
                 spec_id TEXT,
                 agreed_id TEXT,
                 title TEXT NOT NULL,
                 description TEXT NOT NULL DEFAULT '',
                 status TEXT NOT NULL,
                 priority TEXT NOT NULL,
                 owner TEXT NOT NULL DEFAULT '',
                 assignee TEXT,
                 feature TEXT NOT NULL DEFAULT '',
                 req_type TEXT NOT NULL,
                 tags_json TEXT NOT NULL DEFAULT '[]',
                 created_at TEXT NOT NULL,
                 modified_at TEXT NOT NULL,
                 archived INTEGER NOT NULL DEFAULT 0,
                 archived_at TEXT,
                 deferred INTEGER NOT NULL DEFAULT 0,
                 deferred_at TEXT,
                 deferred_until TEXT,
                 in_degree INTEGER NOT NULL DEFAULT 0,
                 out_degree INTEGER NOT NULL DEFAULT 0,
                 heft INTEGER NOT NULL DEFAULT 0,
                 yaml_path TEXT NOT NULL
             );",
        )
        .unwrap();
        assert!(cache_schema_drifted(&old));

        // Current schema → not drifted (no spurious rebuild on normal runs).
        let current = Connection::open(dir.path().join("current.db")).unwrap();
        current.execute_batch(SCHEMA_SQL).unwrap();
        assert!(!cache_schema_drifted(&current));
    }

    #[test]
    fn missing_fts_table_self_heals_on_open() {
        // BUG-757: a torn/partial migration can leave `requirements_cache`
        // present, `schema_version` stamped CURRENT, and `requirements_fts`
        // entirely ABSENT. The column-drift detectors see nothing (no table to
        // PRAGMA) and the old `cache_tables_present` passed on
        // `requirements_cache` alone — so the schema never re-applied and
        // every cache op hard-errored with `no such table: requirements_fts`
        // until the db was deleted by hand. Open must treat the partial table
        // set as drift and self-heal.
        // trace:BUG-757 | ai:claude
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");

        // Build a CURRENT-schema cache, then drop only the fts table and stamp
        // the current version + a head SHA — the exact torn state observed.
        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute_batch("DROP TABLE requirements_fts;").unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "stalehead"],
            )
            .unwrap();
        }

        // Open with the current binary — must self-heal instead of leaving the
        // trap armed, and clear the stamped head SHA so the next read rebuilds.
        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            cache.source_head_sha().unwrap().is_none(),
            "self-heal should invalidate the recorded head SHA so a rebuild fires"
        );

        // A rebuild + an FTS query must now succeed (both used to error with
        // `no such table: requirements_fts`).
        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(sample_req("BUG-757", "missing fts table heals"));
        cache
            .rebuild_from_store(&store, "newhead")
            .expect("rebuild against the healed schema must succeed");
        let hits = cache
            .search(
                "BUG-757",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly,
            )
            .expect("FTS search must succeed after self-heal");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].spec_id.as_deref(), Some("BUG-757"));
    }

    #[test]
    fn metadata_only_cache_self_heals_missing_requirements_cache_on_open() {
        // TASK-1185: `aida findings list --count` needs the standard cache open
        // path to recover when `cache_meta` exists but `requirements_cache` does
        // not. A stamped version + head SHA must not let a metadata-only cache
        // look healthy until the first list query hard-errors with
        // `no such table: requirements_cache`.
        // trace:TASK-1185 | ai:codex
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");

        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE cache_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SCHEMA_VERSION, SCHEMA_VERSION],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, ?2)",
                params![META_KEY_SOURCE_HEAD_SHA, "stalehead"],
            )
            .unwrap();
        }

        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            cache.source_head_sha().unwrap().is_none(),
            "metadata-only self-heal should invalidate the recorded head SHA so a rebuild fires"
        );

        let rows = cache
            .list_summaries(&ListFilter {
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .expect("list should see a recreated requirements_cache table");
        assert!(rows.is_empty());
    }

    #[test]
    fn cache_tables_present_requires_every_table() {
        // trace:BUG-757 | ai:claude — the table-set detectors must require the
        // FULL expected set (incl. the fts virtual table), flag a partial set
        // as drift, and stay quiet on both a fresh db and a complete one.
        let dir = tempdir().unwrap();

        // Fresh db: nothing present → not "present", but also NOT partial
        // (the plain schema apply creates everything; no drop needed).
        let fresh = Connection::open(dir.path().join("fresh.db")).unwrap();
        assert!(!cache_tables_present(&fresh));
        assert!(!cache_tables_partial(&fresh));

        // Complete current schema → present, not partial.
        let full = Connection::open(dir.path().join("full.db")).unwrap();
        full.execute_batch(SCHEMA_SQL).unwrap();
        assert!(cache_tables_present(&full));
        assert!(!cache_tables_partial(&full));

        // Drop only the fts table → no longer present, and PARTIAL (= drift).
        full.execute_batch("DROP TABLE requirements_fts;").unwrap();
        assert!(!cache_tables_present(&full));
        assert!(cache_tables_partial(&full));
    }

    #[test]
    fn rebuild_and_truncate_recover_missing_fts_table() {
        // trace:BUG-757 | ai:claude — even if the fts table disappears out
        // from under an already-open cache (a concurrent torn migration), the
        // rebuild and truncate verbs must recreate it instead of erroring on
        // their DELETEs — `aida cache rebuild` is always a valid recovery verb.
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        {
            let conn = cache.conn.lock().unwrap();
            conn.execute_batch("DROP TABLE requirements_fts;").unwrap();
        }
        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(sample_req("BUG-757", "rebuild recovers"));
        cache
            .rebuild_from_store(&store, "head1")
            .expect("rebuild must recreate the missing fts table, not error");
        let hits = cache
            .search(
                "BUG-757",
                10,
                ArchiveFilter::NonArchivedOnly,
                DeferFilter::NonDeferredOnly,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);

        {
            let conn = cache.conn.lock().unwrap();
            conn.execute_batch("DROP TABLE requirements_fts;").unwrap();
        }
        cache
            .truncate()
            .expect("truncate must recreate the missing fts table, not error");
    }

    #[test]
    fn escape_fts5_query_quotes_each_token() {
        // trace:BUG-77 | ai:claude
        assert_eq!(escape_fts5_query("PR-9"), "\"PR-9\"");
        assert_eq!(escape_fts5_query("EPIC-20"), "\"EPIC-20\"");
        assert_eq!(escape_fts5_query("alpha beta"), "\"alpha\" \"beta\"");
        assert_eq!(escape_fts5_query(""), "");
        assert_eq!(escape_fts5_query("   "), "");
        // Embedded double-quote → doubled.
        assert_eq!(escape_fts5_query(r#"a"b"#), "\"a\"\"b\"");
    }

    #[test]
    fn yaml_path_layout_matches_git_backend() {
        let r = sample_req("FR-1-001", "x");
        assert_eq!(yaml_path_for(&r), "objects/FR/000/FR-1-001.yaml");

        let mut r2 = sample_req("BUG-7", "y");
        r2.spec_id = Some("BUG-7".into());
        assert_eq!(yaml_path_for(&r2), "objects/BUG/000/BUG-7.yaml");
    }

    #[test]
    fn cache_open_enables_wal_and_keeps_busy_timeout_zero() {
        // trace:STORY-580 | ai:codex
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let conn = cache.conn.lock().unwrap();

        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        let busy_timeout_ms: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();

        assert_eq!(journal_mode.to_lowercase(), "wal");
        assert_eq!(busy_timeout_ms, 0);
    }

    // BUG-664: re-opening a HEALTHY (current-schema) cache must not take the
    // write lock — so a pure reader never blocks behind a writer's lock for the
    // ~25s retry ladder. We hold an exclusive write transaction on a separate
    // connection and assert the re-open still completes promptly. A regression
    // (the old unconditional schema-apply / version re-stamp) would block on the
    // held write lock and the open would not return within the timeout.
    #[test]
    fn open_on_healthy_cache_does_not_block_behind_write_lock() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        // First open establishes the current schema + version stamp.
        drop(Cache::open(&cache_path).unwrap());

        // Hold an exclusive (write) transaction on a separate connection.
        let holder = Connection::open(&cache_path).unwrap();
        holder.busy_timeout(Duration::from_millis(0)).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        let p = cache_path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = Cache::open(&p).map(|_| ()).map_err(|e| e.to_string());
            let _ = tx.send(outcome);
        });
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("re-opening a healthy cache must not block behind a held write lock (BUG-664)");
        result.expect("re-open of a current-schema cache should succeed without writing");

        holder.execute_batch("ROLLBACK").unwrap();
    }

    // BUG-664 originally had read paths consult `foreign_writer_holds_lock` to
    // serve the last-good snapshot instead of contending for the write lock.
    // TASK-1526 deleted that sidecar-based stale shortcut: the sidecar is a
    // diagnostic and never authorizes stale serving, so the helper survives only
    // as a test oracle for owner classification. No production read path calls it.
    // trace:TASK-1526 | ai:claude
    #[test]
    fn foreign_writer_holds_lock_only_for_live_foreign_pid() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let lock_path = cache_lock_info_path(&cache_path);

        // No lock-info file → no holder.
        assert!(!foreign_writer_holds_lock(&cache_path));

        let write_lock = |pid: u32| {
            let info = CacheLockInfo {
                pid,
                command: "test-writer".to_string(),
                started_at: chrono::Utc::now().to_rfc3339(),
                user: "test".to_string(),
                session_id: None,
                ..Default::default()
            };
            std::fs::write(&lock_path, serde_json::to_string(&info).unwrap()).unwrap();
        };

        // This process holds it → not "foreign", must never defer to itself.
        write_lock(std::process::id());
        assert!(!foreign_writer_holds_lock(&cache_path));

        // A dead pid (crashed writer) → not held, so it never wedges readers.
        write_lock(0x7fff_fffe);
        assert!(!foreign_writer_holds_lock(&cache_path));

        // A live, foreign pid (init, pid 1, always alive on unix) → held.
        #[cfg(unix)]
        {
            write_lock(1);
            assert!(foreign_writer_holds_lock(&cache_path));
        }
    }

    #[test]
    fn cache_reader_sees_last_committed_snapshot_during_write() {
        // trace:STORY-580 | ai:codex
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let writer_cache = Cache::open(&cache_path).unwrap();
        let reader_cache = Cache::open(&cache_path).unwrap();

        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(sample_req("STORY-580-A", "committed"));
        writer_cache.rebuild_from_store(&store, "head").unwrap();

        let writer = Connection::open(&cache_path).unwrap();
        writer.busy_timeout(Duration::from_millis(0)).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "UPDATE requirements_cache SET title = ?1 WHERE spec_id = ?2",
                params!["uncommitted", "STORY-580-A"],
            )
            .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = reader_cache
                .list_summaries(&ListFilter {
                    defer: DeferFilter::Both,
                    ..Default::default()
                })
                .map(|rows| rows.into_iter().map(|row| row.title).collect::<Vec<_>>());
            tx.send(result).unwrap();
        });

        let titles = rx
            .recv_timeout(Duration::from_millis(500))
            .expect("reader should not block behind an uncommitted WAL writer")
            .unwrap();
        assert_eq!(titles, vec!["committed"]);

        writer.execute_batch("ROLLBACK").unwrap();
    }

    // trace:TASK-1532 | ai:agy
    #[test]
    fn default_cache_retry_budget_is_patient_enough_for_schema_contention() {
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_CACHE_RETRY_COUNT", None),
            ("AIDA_CACHE_RETRY_MS", None),
        ]);

        let delays = cache_retry_delays()
            .into_iter()
            .map(|duration| duration.as_millis())
            .collect::<Vec<_>>();

        assert_eq!(delays, vec![100, 200, 400, 800, 1600, 3200, 6400, 12800]);
        assert!(
            delays.iter().sum::<u128>() >= 10_000,
            "default retry budget should cover 10-15s production cache locks"
        );
    }

    #[test]
    fn cache_retry_count_zero_keeps_empty_retry_budget() {
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_CACHE_RETRY_COUNT", Some("0")),
            ("AIDA_CACHE_RETRY_MS", None),
        ]);

        assert!(cache_retry_delays().is_empty());
    }

    // BUG-681: on the advisory `aida awaiting --notice` path, the retry ladder
    // must collapse to a short bounded set so a lock-contended open/read bails in
    // ~150ms instead of the full ~25s backoff that blows past Claude Code's 5s
    // UserPromptSubmit hook timeout. Normal (unarmed) reads keep the full ladder.
    #[test]
    fn fast_fail_cache_mode_uses_short_bounded_ladder() {
        let mut env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_CACHE_RETRY_COUNT", None),
            ("AIDA_CACHE_RETRY_MS", None),
        ]);

        // Off by default → the full, patient production ladder.
        assert!(!fast_fail_cache_enabled());
        let full: u128 = cache_retry_delays().iter().map(|d| d.as_millis()).sum();
        assert!(full >= 10_000, "unarmed reads keep the resilient ladder");

        // Armed → a short bounded ladder that bails well under the 5s hook budget.
        let prior = set_fast_fail_cache(true);
        assert!(fast_fail_cache_enabled());
        let fast = cache_retry_delays()
            .into_iter()
            .map(|d| d.as_millis())
            .collect::<Vec<_>>();
        assert_eq!(fast, vec![50, 100]);
        assert!(
            fast.iter().sum::<u128>() < 1_000,
            "notice-path ladder must bail far under the 5s hook timeout"
        );

        // An explicit AIDA_CACHE_RETRY_COUNT=0 still disables retries entirely.
        env.set_key("AIDA_CACHE_RETRY_COUNT", "0");
        assert!(cache_retry_delays().is_empty());
        env.unset_key("AIDA_CACHE_RETRY_COUNT");

        // Restore the thread-local so a reused test thread is unaffected.
        set_fast_fail_cache(prior);
        assert!(!fast_fail_cache_enabled());
    }

    // BUG-HOME-041: past the fail-fast deadline, a contended attempt whose
    // recorded holder runs in another PID namespace ends the ladder at once
    // with the IO-pressure message; before the deadline it would retry.
    // trace:BUG-HOME-041 | ai:claude
    #[test]
    fn bug_home_041_fail_fast_deadline_ends_the_ladder_on_a_foreign_holder() {
        let dir = tempdir().unwrap();
        let lock_info = cache_lock_info_path(&dir.path().join("cache.db"));
        let seen = (chrono::Utc::now() - chrono::Duration::hours(10)).to_rfc3339();
        let info = CacheLockInfo {
            pid: 19,
            pid_ns: Some("not-a-local-ns".into()),
            command: "aida cache refresh --worker".into(),
            started_at: seen.clone(),
            heartbeat_at: Some(seen),
            ..Default::default()
        };
        std::fs::write(&lock_info, serde_json::to_string(&info).unwrap()).unwrap();
        let mut attempts = 0;
        let err = with_cache_retry_until(
            &lock_info,
            "rebuild cache",
            false,
            Some(std::time::UNIX_EPOCH),
            || -> Result<()> {
                attempts += 1;
                Err(anyhow::Error::new(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("database is locked".to_string()),
                )))
            },
        )
        .expect_err("a blocked holder past the deadline fails");
        assert_eq!(attempts, 1, "no retry sleeps past the deadline");
        assert!(is_cache_lock_error(&err));
        let text = err.to_string();
        assert!(text.contains("fail-fast deadline"), "{text}");
        assert!(text.contains("another PID namespace"), "{text}");
    }

    // BUG-681: end-to-end — with fast-fail armed, a lock-contended cache
    // read/open must GIVE UP quickly rather than block on the full retry budget.
    // We drive the shared retry driver (`with_cache_retry`) with a closure that
    // ALWAYS reports SQLITE_BUSY, simulating a writer that never releases the
    // lock. Without the fix this spins ~25s (well past the 5s hook timeout); with
    // it, the notice-path short ladder gives up in a fraction of a second.
    #[test]
    fn fast_fail_cache_retry_bails_fast_on_persistent_lock() {
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_CACHE_RETRY_COUNT", None),
            ("AIDA_CACHE_RETRY_MS", None),
        ]);

        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");

        // A fresh SQLITE_BUSY error per attempt (rusqlite::Error is not Clone).
        let busy = || {
            anyhow::Error::new(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("database is locked".to_string()),
            ))
        };

        let prior = set_fast_fail_cache(true);
        let started = std::time::Instant::now();
        let result: Result<()> =
            with_cache_retry(&cache_path, "simulated locked read", || Err(busy()));
        let elapsed = started.elapsed();
        set_fast_fail_cache(prior);

        let err = result.expect_err("a permanently-locked read must surface an error, not hang");
        assert!(
            err.to_string().contains("locked"),
            "the surfaced error should name the lock condition: {err}"
        );
        // Short ladder is 50ms + 100ms of sleeps; comfortably under a second and
        // an order of magnitude under both the ~25s full ladder and the 5s hook
        // timeout.
        assert!(
            elapsed < Duration::from_secs(1),
            "fast-fail retry must give up in ~150ms, took {elapsed:?}"
        );
    }

    // TASK-1484: fixtures for the lock-info lifecycle through real cache writes.
    // trace:TASK-1484 | ai:claude
    fn write_lock_fixture(cache_path: &Path, pid: u32, identity: Option<&str>) -> PathBuf {
        let path = cache_lock_info_path(cache_path);
        let info = CacheLockInfo {
            pid,
            command: "aida schedule tick --hook".to_string(),
            started_at: (chrono::Utc::now() - chrono::Duration::minutes(30)).to_rfc3339(),
            user: "tester".to_string(),
            pid_start_identity: identity.map(str::to_string),
            expected_duration_secs: Some(60),
            ..Default::default()
        };
        std::fs::write(&path, serde_json::to_string(&info).unwrap()).unwrap();
        path
    }

    #[test]
    fn interrupted_tick_dead_owner_metadata_is_cleared_after_acquisition() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let path = write_lock_fixture(&cache_path, 0x7fff_fffe, None);
        // Fresh cache: open applies the schema under with_cache_write.
        let cache = Cache::open(&cache_path).unwrap();
        assert!(
            !path.exists(),
            "a dead owner's lock-info must be removed after a successful write"
        );
        cache.truncate().unwrap();
        assert!(!path.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reused_pid_metadata_is_cleared_after_acquisition() {
        // pid 1 is alive, but this recorded start identity cannot be its own.
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let path = write_lock_fixture(&cache_path, 1, Some("linux-starttime:18446744073709551615"));
        drop(Cache::open(&cache_path).unwrap());
        assert!(
            !path.exists(),
            "PID reuse must mark the recorded owner dead"
        );
    }

    #[cfg(unix)]
    #[test]
    fn live_owner_metadata_survives_writes_even_past_deadline() {
        // pid 1 is always alive; a legacy (identity-less) record is PID-only.
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let path = write_lock_fixture(&cache_path, 1, None);
        let cache = Cache::open(&cache_path).unwrap();
        cache.truncate().unwrap();
        assert!(
            path.exists(),
            "a live owner's lock-info must never be deleted"
        );
        let obs = observe_cache_lock(&cache_path).unwrap().unwrap();
        assert!(obs.owner.presumed_alive());
        assert!(
            obs.overrun_note().is_some(),
            "overrun is reported, not acted on"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sqlite_contention_with_dead_owner_metadata_is_reported_then_cleaned() {
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_CACHE_RETRY_COUNT", "1"),
            ("AIDA_CACHE_RETRY_MS", "1"),
        ]);

        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let cache = Cache::open(&cache_path).unwrap();
        let path = write_lock_fixture(&cache_path, 0x7fff_fffe, None);

        let holder = Connection::open(&cache_path).unwrap();
        holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let err = cache.truncate().expect_err("sqlite lock is held");
        let msg = format!("{err:#}");
        assert!(msg.contains("stale metadata"), "{msg}");
        assert!(msg.contains("no longer running"), "{msg}");
        assert!(path.exists(), "not cleaned before acquisition");
        holder.execute_batch("ROLLBACK").unwrap();
        drop(holder);

        cache.truncate().unwrap();
        assert!(!path.exists(), "cleaned after the next successful write");
    }

    #[test]
    fn cache_lock_info_round_trips_sidecar_path() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        write_cache_lock_info(&cache_path, "test").unwrap();

        let info = read_cache_lock_info(&cache_path)
            .unwrap()
            .expect("lock info should exist");
        assert_eq!(info.pid, std::process::id());
        assert!(!info.started_at.is_empty());
        // TASK-1484: richer metadata is recorded on write.
        assert_eq!(info.kind.as_deref(), Some("cache-write"));
        assert_eq!(info.phase.as_deref(), Some("test"));
        assert!(info.soft_deadline_utc().is_some());
        assert!(info.heartbeat_at_utc().is_some());
        #[cfg(target_os = "linux")]
        assert!(info.pid_start_identity.is_some());
        assert_eq!(
            super::super::cache_lock::classify_lock_owner(&info),
            super::super::cache_lock::LockOwnerState::Current
        );
        assert_eq!(
            cache_lock_info_path(&cache_path),
            dir.path().join("cache.db.lock-info")
        );

        remove_cache_lock_info(&cache_path);
        assert!(read_cache_lock_info(&cache_path).unwrap().is_none());
    }

    #[test]
    fn cache_lock_info_cleanup_preserves_other_process_sidecar() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let path = cache_lock_info_path(&cache_path);
        let other = CacheLockInfo {
            pid: std::process::id().saturating_add(1),
            command: "other aida".to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            user: "tester".to_string(),
            session_id: None,
            ..Default::default()
        };
        std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();

        remove_cache_lock_info(&cache_path);

        assert!(path.exists(), "must not remove another process's sidecar");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cache_open_retries_sqlite_lock_then_succeeds() {
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_CACHE_RETRY_COUNT", "3"),
            ("AIDA_CACHE_RETRY_MS", "50,200,500"),
        ]);

        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        Cache::open(&cache_path).unwrap();
        let locker = Connection::open(&cache_path).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE").unwrap();

        let path_for_thread = cache_path.clone();
        let handle = std::thread::spawn(move || Cache::open(path_for_thread));
        std::thread::sleep(Duration::from_millis(100));
        locker.execute_batch("COMMIT").unwrap();

        let opened = handle.join().unwrap();
        if let Err(err) = opened {
            panic!("second cache open should wait for the lock: {err}");
        }
        assert!(
            !cache_lock_info_path(&cache_path).exists(),
            "successful write should remove sidecar"
        );
    }

    #[test]
    fn cache_retry_count_zero_fails_fast_with_lock_holder_hint() {
        let _env = crate::test_env::EnvVarGuard::set("AIDA_CACHE_RETRY_COUNT", "0");

        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let path = cache_lock_info_path(&cache_path);
        let other = CacheLockInfo {
            pid: std::process::id().saturating_add(1),
            command: "aida pr ship".to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            user: "tester".to_string(),
            session_id: None,
            ..Default::default()
        };
        std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();

        let mut attempts = 0usize;
        let err = match with_cache_retry(&cache_path, "test cache write", || {
            attempts += 1;
            Err(anyhow::Error::new(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: rusqlite::ErrorCode::DatabaseBusy,
                    extended_code: 5,
                },
                None,
            )))
        }) {
            Ok(()) => panic!("lock should fail without retries"),
            Err(err) => err,
        };
        assert_eq!(attempts, 1);
        let msg = err.to_string();
        assert!(msg.contains("database is locked"), "{msg}");
        assert!(msg.contains("pid="), "{msg}");
        assert!(msg.contains("aida doctor heal stale-locks"), "{msg}");
        remove_cache_lock_info(&cache_path);
    }

    fn busy_ladder(cache_path: &Path) -> anyhow::Error {
        with_cache_retry(cache_path, "read-side cache write", || -> Result<()> {
            Err(anyhow::Error::new(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: rusqlite::ErrorCode::DatabaseBusy,
                    extended_code: 5,
                },
                None,
            )))
        })
        .expect_err("a held lock must exhaust the ladder")
    }

    /// BUG-1956: an armed, explicitly budgeted read caps the whole retry
    /// ladder at what is left of the invocation's wait allowance, and the
    /// terminal error still names the lock.
    // trace:BUG-1956 | ai:claude
    #[test]
    fn read_ladder_budget_caps_the_retry_ladder() {
        use super::super::cache_refresh::{record_ladder_wait, CacheReadScope, ReadBudget};
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let scope = CacheReadScope::new();
        scope.configure(false, Some(ReadBudget(Duration::ZERO)));
        // An earlier refresh in this invocation already waited most of it.
        record_ladder_wait(READ_LADDER_CAP - Duration::from_millis(300));
        let started = std::time::Instant::now();
        let err = {
            let _armed = ReadLadderBudget::arm();
            busy_ladder(&cache_path)
        };
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(2), "ladder ran {elapsed:?}");
        assert!(is_cache_lock_error(&err), "{err:#}");
        assert!(err.to_string().contains("database is locked"), "{err}");
        // The allowance is spent for the rest of this invocation.
        let _armed = ReadLadderBudget::arm();
        assert_eq!(read_ladder_allowance(), Some(Duration::ZERO));
        assert_eq!(ladder_delay(&[Duration::from_millis(100)], 0), None);
    }

    /// BUG-1956: without an explicit read budget (a mutation's invocation)
    /// or without an armed guard, the ladder is never capped.
    // trace:BUG-1956 | ai:claude
    #[test]
    fn read_ladder_budget_leaves_unbudgeted_ladders_alone() {
        use super::super::cache_refresh::{record_ladder_wait, CacheReadScope, ReadBudget};
        let full = [Duration::from_millis(100)];
        let scope = CacheReadScope::new();
        scope.configure(false, None);
        record_ladder_wait(READ_LADDER_CAP);
        {
            let _armed = ReadLadderBudget::arm();
            assert_eq!(read_ladder_allowance(), None);
            assert_eq!(ladder_delay(&full, 0), Some(full[0]));
        }
        scope.configure(false, Some(ReadBudget(Duration::ZERO)));
        assert_eq!(read_ladder_allowance(), None, "not armed");
        assert_eq!(ladder_delay(&full, 0), Some(full[0]));
    }

    // trace:BUG-1995 | ai:antigravity
    #[test]
    fn read_ladder_cap_stays_well_under_five_second_budget() {
        assert!(
            READ_LADDER_CAP <= Duration::from_secs(3),
            "READ_LADDER_CAP ({:?}) must stay well under ADR-53's 5 s budget",
            READ_LADDER_CAP
        );
        assert!(READ_LADDER_CAP > Duration::ZERO);
    }

    #[test]
    fn cache_retry_exhaustion_keeps_lock_holder_hint() {
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_CACHE_RETRY_COUNT", "2"),
            ("AIDA_CACHE_RETRY_MS", "1"),
        ]);

        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        let path = cache_lock_info_path(&cache_path);
        let other = CacheLockInfo {
            pid: std::process::id().saturating_add(1),
            command: "aida queue work".to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            user: "tester".to_string(),
            session_id: None,
            ..Default::default()
        };
        std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();

        let mut attempts = 0usize;
        let err = match with_cache_retry(&cache_path, "apply cache schema", || {
            attempts += 1;
            Err(anyhow::Error::new(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code: rusqlite::ErrorCode::DatabaseLocked,
                    extended_code: 6,
                },
                None,
            )))
        }) {
            Ok(()) => panic!("lock should exhaust retries"),
            Err(err) => err,
        };

        assert_eq!(attempts, 3);
        let msg = err.to_string();
        assert!(msg.contains("database is locked"), "{msg}");
        assert!(msg.contains("pid="), "{msg}");
        assert!(msg.contains("aida queue work"), "{msg}");
        assert!(msg.contains("aida doctor heal stale-locks"), "{msg}");
        remove_cache_lock_info(&cache_path);
    }

    // The cache projects an EPIC's status as the read-only rollup of its
    // children, not the stored field. An epic stored as Draft whose child is In
    // Progress must read In Progress from the cache; a childless epic stored In
    // Progress must read Draft. trace:BUG-626 | ai:claude
    fn cached_status(cache: &Cache, id: Uuid) -> String {
        let rows = cache
            .list_summaries(&ListFilter {
                archive: ArchiveFilter::Both,
                defer: DeferFilter::Both,
                ..Default::default()
            })
            .unwrap();
        rows.into_iter()
            .find(|r| r.id == id)
            .map(|r| r.status)
            .unwrap()
    }

    #[test]
    fn cache_projects_epic_status_as_child_rollup() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // Active epic: stored Draft, but a child is In Progress.
        let mut epic = sample_req("EPIC-1", "active epic");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::Draft;
        let mut child = sample_req("STORY-1", "child");
        child.status = RequirementStatus::InProgress;
        epic.relationships
            .push(rel(RelationshipType::Parent, child.id));
        child
            .relationships
            .push(rel(RelationshipType::Child, epic.id));

        // Childless epic: stored In Progress (the false-active drift) → Draft.
        let mut childless = sample_req("EPIC-2", "childless epic");
        childless.req_type = RequirementType::Epic;
        childless.status = RequirementStatus::InProgress;

        // Done epic: every child Completed → Completed.
        let mut done_epic = sample_req("EPIC-3", "done epic");
        done_epic.req_type = RequirementType::Epic;
        done_epic.status = RequirementStatus::Draft;
        let mut done_child = sample_req("STORY-2", "done child");
        done_child.status = RequirementStatus::Completed;
        done_epic
            .relationships
            .push(rel(RelationshipType::Parent, done_child.id));

        let (epic_id, childless_id, done_id) = (epic.id, childless.id, done_epic.id);

        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([epic, child, childless, done_epic, done_child]);

        cache.rebuild_from_store(&store, "head").unwrap();

        assert_eq!(cached_status(&cache, epic_id), "InProgress");
        assert_eq!(cached_status(&cache, childless_id), "Draft");
        assert_eq!(cached_status(&cache, done_id), "Completed");
    }

    // BUG-771: a CHILDLESS epic the operator rejected must never project as
    // Draft. Case (1) of the rollup ("no children -> Draft") fires before any
    // other arm, so without the stored-status guard every projection path
    // re-derives a Rejected epic back to Draft — the read lie that let an
    // advisor start decomposing closed work. All three cache write paths
    // (full rebuild, single-row upsert, ancestor recompute) must hold the line.
    // trace:BUG-771 | ai:claude
    #[test]
    fn cache_never_reopens_a_rejected_childless_epic() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut epic = sample_req("EPIC-7", "operator-rejected epic, no children");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::Rejected;
        let epic_id = epic.id;

        let mut store = RequirementsStore::new();
        store.requirements.push(epic.clone());

        cache.rebuild_from_store(&store, "head").unwrap();
        assert_eq!(
            cached_status(&cache, epic_id),
            "Rejected",
            "full rebuild must not re-derive a rejected childless epic to Draft"
        );

        // Epic-self write (e.g. `aida comment add EPIC-7`).
        cache.upsert_requirement(&epic).unwrap();
        assert_eq!(
            cached_status(&cache, epic_id),
            "Rejected",
            "single-row upsert must not re-derive a rejected childless epic"
        );

        // Ancestor refresh triggered by a child write elsewhere in the graph.
        cache
            .recompute_epic_status_from_hierarchy(&epic_id, &RequirementStatus::Rejected)
            .unwrap();
        assert_eq!(
            cached_status(&cache, epic_id),
            "Rejected",
            "hierarchy recompute must not re-derive a rejected childless epic"
        );
    }

    // BUG-771 audit rider: the HEAD-SHA freshness check cannot see a row that
    // disagrees with git while the two HEADs match. `status_divergences` is the
    // sweep that can — it must find a seeded status lie and report clean once a
    // rebuild has repaired it. trace:BUG-771 | ai:claude
    #[test]
    fn status_divergence_sweep_finds_seeded_drift_and_rebuild_heals_it() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut epic = sample_req("EPIC-7", "rejected epic");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::Rejected;
        let epic_id = epic.id;

        let mut task = sample_req("TASK-1", "an ordinary spec");
        task.status = RequirementStatus::Approved;
        let task_id = task.id;

        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, task]);
        cache.rebuild_from_store(&store, "head").unwrap();

        assert!(
            status_divergences(&cache, &store).unwrap().is_empty(),
            "a freshly-rebuilt cache agrees with the store"
        );

        // Seed the drift the incident exhibited: the row silently carries a
        // status git never recorded, with the cache HEAD still matching.
        {
            let conn = cache.conn.lock().unwrap();
            conn.execute(
                "UPDATE requirements_cache SET status = 'Draft' WHERE id = ?1",
                params![epic_id.to_string()],
            )
            .unwrap();
            conn.execute(
                "UPDATE requirements_cache SET status = 'Completed' WHERE id = ?1",
                params![task_id.to_string()],
            )
            .unwrap();
        }

        let found = status_divergences(&cache, &store).unwrap();
        assert_eq!(found.len(), 2, "both seeded lies are reported: {found:?}");
        // Sorted by spec id: EPIC-7 before TASK-1.
        assert_eq!(found[0].spec_id, "EPIC-7");
        assert!(found[0].is_epic, "the epic divergence is flagged as such");
        assert_eq!(found[0].cached, "Draft");
        assert_eq!(found[0].expected, "Rejected");
        assert_eq!(found[1].spec_id, "TASK-1");
        assert!(!found[1].is_epic);
        assert_eq!(found[1].cached, "Completed");
        assert_eq!(found[1].expected, "Approved");

        // The `--fix` path: a rebuild re-projects from git and clears the drift.
        cache.rebuild_from_store(&store, "head").unwrap();
        assert!(
            status_divergences(&cache, &store).unwrap().is_empty(),
            "rebuild self-heals the seeded divergence"
        );
    }

    // BUG-771: the sweep compares against the status the STORE PROJECTS, not
    // the raw stored field — a legitimately derived epic status (BUG-626's
    // read-only rollup) and an archived row are both "agreement", not drift.
    // Without this the audit surface would cry wolf on every active epic.
    // trace:BUG-771 | ai:claude
    #[test]
    fn status_divergence_sweep_accepts_derived_epic_rollup_and_archived_rows() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // Epic STORED Draft whose child is In Progress → the cache legitimately
        // holds InProgress.
        let mut epic = sample_req("EPIC-1", "active epic");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::Draft;
        let mut child = sample_req("STORY-1", "child");
        child.status = RequirementStatus::InProgress;
        epic.relationships
            .push(rel(RelationshipType::Parent, child.id));
        child
            .relationships
            .push(rel(RelationshipType::Child, epic.id));

        // An archived spec — a view flag, orthogonal to status.
        let mut archived = sample_req("TASK-2", "archived spec");
        archived.status = RequirementStatus::Completed;
        archived.archived = true;
        let archived_id = archived.id;

        let epic_id = epic.id;
        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, child, archived]);
        cache.rebuild_from_store(&store, "head").unwrap();

        assert_eq!(cached_status(&cache, epic_id), "InProgress");
        assert!(
            status_divergences(&cache, &store).unwrap().is_empty(),
            "a derived epic rollup is agreement, not drift"
        );

        // Archived rows are swept too — the default list view hides them, which
        // is exactly how a mis-projected archived spec would stay invisible.
        {
            let conn = cache.conn.lock().unwrap();
            conn.execute(
                "UPDATE requirements_cache SET status = 'Draft' WHERE id = ?1",
                params![archived_id.to_string()],
            )
            .unwrap();
        }
        let found = status_divergences(&cache, &store).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].spec_id, "TASK-2");
    }

    // BUG-628: archived is a view flag, not a status — the cache-projected epic
    // rollup must count archived-Completed children. A fully-shipped epic whose
    // Completed children were archived previously projected Draft (the archived
    // children appeared excluded); it must project Completed. trace:BUG-628
    #[test]
    fn cache_rollup_counts_archived_completed_children() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // Epic stored Draft; both children Completed-but-archived.
        let mut epic = sample_req("EPIC-1", "shipped epic, children archived");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::Draft;

        let mut c1 = sample_req("STORY-1", "archived completed child 1");
        c1.status = RequirementStatus::Completed;
        c1.archived = true;
        let mut c2 = sample_req("STORY-2", "archived completed child 2");
        c2.status = RequirementStatus::Completed;
        c2.archived = true;

        epic.relationships
            .push(rel(RelationshipType::Parent, c1.id));
        epic.relationships
            .push(rel(RelationshipType::Parent, c2.id));
        c1.relationships.push(rel(RelationshipType::Child, epic.id));
        c2.relationships.push(rel(RelationshipType::Child, epic.id));

        let epic_id = epic.id;
        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, c1, c2]);

        cache.rebuild_from_store(&store, "head").unwrap();

        // Before BUG-628 this read "Draft" — the archived children were treated
        // as absent from the rollup.
        assert_eq!(
            cached_status(&cache, epic_id),
            "Completed",
            "an epic whose only children are Completed-but-archived projects Completed"
        );
    }

    #[test]
    fn upsert_refreshes_epic_own_row_from_cached_children() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // Epic stored Draft with one remaining child → derived Draft.
        let mut epic = sample_req("EPIC-9", "epic");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::Draft;
        let mut child = sample_req("STORY-9", "child");
        child.status = RequirementStatus::Approved;
        epic.relationships
            .push(rel(RelationshipType::Parent, child.id));

        let (epic_id, child_id) = (epic.id, child.id);
        let mut store = RequirementsStore::new();
        store.requirements.extend([epic.clone(), child.clone()]);
        cache.rebuild_from_store(&store, "head").unwrap();
        assert_eq!(cached_status(&cache, epic_id), "Draft");

        // The child starts; the child's own cache row reflects it, then an
        // epic-self upsert re-derives the epic's row from the now-In-Progress
        // child read from the cache.
        let mut child = child;
        child.status = RequirementStatus::InProgress;
        cache.upsert_requirement(&child).unwrap();
        assert_eq!(cached_status(&cache, child_id), "InProgress");
        cache.upsert_requirement(&epic).unwrap();
        assert_eq!(cached_status(&cache, epic_id), "InProgress");
    }

    // BUG-764: an epic-self upsert (the `aida comment add <epic>` write shape)
    // must re-derive the rollup even when every hierarchy edge is recorded on
    // the CHILDREN (`aida add --parent` writes the edge on the child; the
    // epic's record carries none). The old own-edges walk tallied zero children
    // and re-derived the epic from an empty rollup, so a comment-add nudge
    // could never refresh a stuck epic. trace:BUG-764 | ai:claude
    #[test]
    fn epic_self_upsert_derives_from_child_authored_edges() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        // Epic with NO outbound hierarchy edges; the children point up at it.
        let mut epic = sample_req("EPIC-7", "epic with child-authored edges");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::InProgress;
        let mut open_child = sample_req("STORY-7", "open child");
        open_child.status = RequirementStatus::Approved;
        open_child
            .relationships
            .push(rel(RelationshipType::Parent, epic.id));
        let mut rejected = sample_req("STORY-8", "rejected sibling");
        rejected.status = RequirementStatus::Rejected;
        rejected
            .relationships
            .push(rel(RelationshipType::Parent, epic.id));

        let (epic_id, child_id) = (epic.id, open_child.id);
        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([epic.clone(), open_child.clone(), rejected]);
        cache.rebuild_from_store(&store, "head").unwrap();
        assert_eq!(cached_status(&cache, epic_id), "Draft");

        // The open child completes AND is archived (BUG-628 recheck: archived
        // is a view flag, not a status — it still counts toward the rollup);
        // its own row reflects it.
        let mut open_child = open_child;
        open_child.status = RequirementStatus::Completed;
        open_child.archived = true;
        cache.upsert_requirement(&open_child).unwrap();
        assert_eq!(cached_status(&cache, child_id), "Completed");

        // An epic-self write (comment add) re-derives from the live child set:
        // zero open children (completed + rejected) → Completed.
        cache.upsert_requirement(&epic).unwrap();
        assert_eq!(cached_status(&cache, epic_id), "Completed");
    }

    // BUG-764: the stuck terminal mix at rebuild level — an epic whose children
    // are all resolved (Completed + Rejected, zero open) must project
    // Completed, not the InProgress it could never leave.
    #[test]
    fn cache_rollup_completes_epic_with_completed_plus_rejected_children() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut epic = sample_req("EPIC-8", "terminal-mix epic");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::InProgress;
        let mut c1 = sample_req("STORY-10", "completed child");
        c1.status = RequirementStatus::Completed;
        c1.relationships
            .push(rel(RelationshipType::Parent, epic.id));
        let mut c2 = sample_req("STORY-11", "rejected child");
        c2.status = RequirementStatus::Rejected;
        c2.relationships
            .push(rel(RelationshipType::Parent, epic.id));

        let epic_id = epic.id;
        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, c1, c2]);
        cache.rebuild_from_store(&store, "head").unwrap();

        assert_eq!(
            cached_status(&cache, epic_id),
            "Completed",
            "zero open children must not read In Progress"
        );
    }

    // BUG-810: the cache-side epic rollup must mirror graph_walk::status_rollup:
    // an accepted ADR is resolved and should not keep a fully delivered epic
    // in progress.
    #[test]
    fn cache_rollup_counts_accepted_decision_as_completed() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut epic = sample_req("EPIC-810", "accepted decision child epic");
        epic.req_type = RequirementType::Epic;
        epic.status = RequirementStatus::InProgress;
        let mut story = sample_req("STORY-810", "completed story");
        story.req_type = RequirementType::Story;
        story.status = RequirementStatus::Completed;
        story
            .relationships
            .push(rel(RelationshipType::Parent, epic.id));
        let mut task = sample_req("TASK-810", "completed task");
        task.req_type = RequirementType::Task;
        task.status = RequirementStatus::Completed;
        task.relationships
            .push(rel(RelationshipType::Parent, epic.id));
        let mut accepted_adr = sample_req("ADR-810", "accepted decision");
        accepted_adr.req_type = RequirementType::Decision;
        accepted_adr.status = RequirementStatus::Approved;
        accepted_adr
            .relationships
            .push(rel(RelationshipType::Parent, epic.id));

        let epic_id = epic.id;
        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, story, task, accepted_adr]);
        cache.rebuild_from_store(&store, "head").unwrap();

        assert_eq!(
            cached_status(&cache, epic_id),
            "Completed",
            "Decision+Approved must be resolved for epic rollups"
        );
    }

    #[test]
    fn story_3962_parent_ids_use_natural_order_and_native_labels() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let mut store = RequirementsStore::new();
        let child = sample_req("STORY-1", "child");
        let child_id = child.id;
        store.requirements.push(child);
        let mut native = HashSet::new();
        for id in ["EPIC-10", "EPIC-2", "EPIC-3"] {
            let mut epic = sample_req(id, "parent");
            epic.req_type = RequirementType::Epic;
            epic.relationships
                .push(rel(RelationshipType::Parent, child_id));
            if id == "EPIC-3" {
                epic.agreed_id = Some("EPIC-10".into());
                native.insert(epic.id);
            }
            store.requirements.push(epic);
        }
        cache.rebuild_from_store(&store, "head").unwrap();
        let parents = cache.parent_ids(&native).unwrap();
        assert_eq!(parents[&child_id], ["EPIC-2", "EPIC-3", "EPIC-10"]);
    }

    // BUG-1535: an agreed_id that equals another object's native spec_id makes
    // the id resolve to BOTH; the cache lookup must return both rows, native
    // owner first. trace:BUG-1535 | ai:claude
    #[test]
    fn id_rows_for_returns_every_object_an_ambiguous_id_resolves_to() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let mut fixture = sample_req("BUG-34", "[test] fixture");
        fixture.agreed_id = Some("BUG-34".to_string());
        let mut real = sample_req("BUG-2-081", "real spec");
        real.agreed_id = Some("BUG-34".to_string());
        let other = sample_req("BUG-35", "unrelated");
        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([real.clone(), fixture.clone(), other]);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache.id_rows_for("bug-34").unwrap();
        let cands = crate::id_collisions::candidates_for_id(rows.iter(), "bug-34");
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].uuid, fixture.id);
        assert_eq!(cands[1].uuid, real.id);
        assert_eq!(cache.id_rows_for("BUG-35").unwrap().len(), 1);
        assert!(cache.id_rows_for("BUG-99").unwrap().is_empty());
        let all = cache.id_rows_all().unwrap();
        assert_eq!(all.len(), 3);
        let collisions = crate::id_collisions::find_id_collisions(all.iter());
        assert_eq!(collisions.len(), 1);
        assert_eq!(collisions[0].id, "BUG-34");
    }

    /// BUG-HOME-046: a v15 cache (no key columns) is migrated by the v16
    /// bump, and the new columns are present afterwards.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046.ac8d44cf | ai:claude
    #[test]
    fn bug_046_schema_bump_adds_indexed_id_key_columns() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        {
            let conn = Connection::open(&cache_path).unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute_batch(
                "DROP INDEX idx_cache_id_key; DROP INDEX idx_cache_agreed_id_key; \
                 ALTER TABLE requirements_cache DROP COLUMN id_key; \
                 ALTER TABLE requirements_cache DROP COLUMN agreed_id_key;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cache_meta (key, value) VALUES (?1, '15')",
                params![META_KEY_SCHEMA_VERSION],
            )
            .unwrap();
        }
        let cache = Cache::open(&cache_path).unwrap();
        assert_eq!(
            cache.get_meta(META_KEY_SCHEMA_VERSION).unwrap().as_deref(),
            Some(SCHEMA_VERSION)
        );
        let conn = cache.conn();
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('requirements_cache')")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(cols.iter().any(|c| c == "id_key"), "{cols:?}");
        assert!(cols.iter().any(|c| c == "agreed_id_key"), "{cols:?}");
        let idx: Vec<String> = conn
            .prepare("SELECT name FROM pragma_index_list('requirements_cache')")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert!(idx.iter().any(|i| i == "idx_cache_id_key"), "{idx:?}");
        assert!(
            idx.iter().any(|i| i == "idx_cache_agreed_id_key"),
            "{idx:?}"
        );
    }

    /// BUG-HOME-046 AC1: id lookups use numeric identity through the key
    /// columns — `TASK-0042` / `task-00042` find a row stored as `TASK-42`,
    /// for the native spec_id and for an agreed_id — and the store-wide
    /// collision scan groups padded twins.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046.ac8d44cf | ai:claude
    #[test]
    fn bug_046_id_lookups_ignore_leading_zeros() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let plain = sample_req("TASK-418", "plain");
        let mut agreed = sample_req("TASK-2-007", "agreed");
        agreed.agreed_id = Some("TASK-77".to_string());
        let near = sample_req("TASK-1418", "near miss");
        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([plain.clone(), agreed.clone(), near]);
        cache.rebuild_from_store(&store, "head").unwrap();

        for id in ["TASK-418", "TASK-0418", "task-00418"] {
            let rows = cache.id_rows_for(id).unwrap();
            assert_eq!(rows.len(), 1, "{id}: {rows:?}");
            assert_eq!(rows[0].uuid, plain.id, "{id}");
            assert_eq!(cache.uuid_for_spec_id(id).unwrap(), Some(plain.id), "{id}");
        }
        for id in ["TASK-077", "task-0077"] {
            let rows = cache.id_rows_for(id).unwrap();
            assert_eq!(rows.len(), 1, "{id}");
            assert_eq!(rows[0].uuid, agreed.id);
        }
        assert_eq!(cache.uuid_for_spec_id("TASK-2-7").unwrap(), Some(agreed.id));
        assert!(cache.id_rows_for("TASK-41").unwrap().is_empty());

        // A padded twin: both rows answer the key, the exact literal wins
        // the single-uuid lookup, and the collision scan groups them.
        let twin = sample_req("TASK-0418", "padded twin");
        cache.upsert_requirement(&twin).unwrap();
        assert_eq!(cache.id_rows_for("TASK-00418").unwrap().len(), 2);
        assert_eq!(cache.uuid_for_spec_id("TASK-0418").unwrap(), Some(twin.id));
        assert_eq!(cache.uuid_for_spec_id("task-418").unwrap(), Some(plain.id));
        let all = cache.id_rows_all().unwrap();
        let collisions = crate::id_collisions::find_id_collisions(all.iter());
        assert_eq!(collisions.len(), 1, "{collisions:?}");
    }

    /// A row upserted by an older binary into a shared newer-schema cache has
    /// NULL key columns; the literal arm still resolves it.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046.ac8d44cf | ai:claude
    #[test]
    fn bug_046_row_without_keys_still_resolves_literally() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let r = sample_req("TASK-55", "old writer");
        cache.upsert_requirement(&r).unwrap();
        cache
            .conn()
            .execute(
                "UPDATE requirements_cache SET id_key = NULL, agreed_id_key = NULL",
                [],
            )
            .unwrap();
        assert_eq!(cache.uuid_for_spec_id("task-55").unwrap(), Some(r.id));
        assert_eq!(cache.id_rows_for("TASK-55").unwrap().len(), 1);
    }

    // BUG-701: the cache-backed spec_id collision scan that replaces the O(n)
    // full-store load on the `aida add` path. A collision = one spec_id claimed
    // by ≥2 distinct uuids (a bad distributed merge). trace:BUG-701
    #[test]
    fn spec_id_collisions_flags_duplicate_and_ignores_unique() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let a = sample_req("FR-1", "first claimant");
        let b = sample_req("FR-1", "second claimant"); // same spec_id, new uuid
        let c = sample_req("BUG-2", "unique");
        let mut store = RequirementsStore::new();
        store.requirements.extend([a.clone(), b.clone(), c]);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache.spec_id_collisions().unwrap();
        // Only FR-1 collided; both of its claimants are returned, BUG-2 is not.
        let sids: std::collections::BTreeSet<_> = rows.iter().map(|(s, _, _)| s.clone()).collect();
        assert_eq!(sids, ["FR-1".to_string()].into_iter().collect());
        let uuids: std::collections::BTreeSet<_> = rows.iter().map(|(_, u, _)| *u).collect();
        assert!(uuids.contains(&a.id) && uuids.contains(&b.id));
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn spec_id_collisions_empty_when_all_unique() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([sample_req("FR-1", "a"), sample_req("BUG-2", "b")]);
        cache.rebuild_from_store(&store, "head").unwrap();
        assert!(cache.spec_id_collisions().unwrap().is_empty());
    }

    // Case-insensitive, matching the old `find_spec_id_collisions` (upper-cased
    // grouping): `fr-1` and `FR-1` are the same id → a collision. trace:BUG-701
    #[test]
    fn spec_id_collisions_is_case_insensitive() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let mut store = RequirementsStore::new();
        store
            .requirements
            .extend([sample_req("FR-1", "upper"), sample_req("fr-1", "lower")]);
        cache.rebuild_from_store(&store, "head").unwrap();
        let rows = cache.spec_id_collisions().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|(s, _, _)| s == "FR-1")); // normalized upper
    }

    /// The sync guard groups by numeric identity: padded twins (`TASK-0042`
    /// / `TASK-42`) under different uuids are ONE collision, keyed by the
    /// shared id key; `TASK-420` stays unique.
    // trace:TASK-B6B1278890774EF993D2EBC327862470-149 | ai:claude
    #[test]
    fn spec_id_collisions_groups_padded_twins_numerically() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let padded = sample_req("TASK-0042", "padded");
        let plain = sample_req("task-42", "plain");
        let mut store = RequirementsStore::new();
        store.requirements.extend([
            padded.clone(),
            plain.clone(),
            sample_req("TASK-420", "other"),
        ]);
        cache.rebuild_from_store(&store, "head").unwrap();
        let rows = cache.spec_id_collisions().unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().all(|(s, _, _)| s == "TASK-42"), "{rows:?}");
        let uuids: std::collections::BTreeSet<_> = rows.iter().map(|(_, u, _)| *u).collect();
        assert_eq!(uuids, [padded.id, plain.id].into_iter().collect());
    }

    // TASK-955: a 3-level hierarchy (epic -> story -> task) where --parent shows
    // only the direct child but --recursive (descendant_ids) shows the whole
    // subtree. Mirrors the edge convention this store actually uses: a `Parent`
    // rel_type on a node points at that node's CHILD. trace:TASK-955 | ai:claude
    #[test]
    fn descendant_ids_walks_transitive_subtree() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut epic = sample_req("EPIC-1", "epic");
        epic.req_type = RequirementType::Epic;
        let mut story = sample_req("STORY-1", "story");
        story.req_type = RequirementType::Story;
        let mut task = sample_req("TASK-1", "task");
        task.req_type = RequirementType::Task;
        // A sibling of the epic with no link — must NOT appear in the subtree.
        let mut unrelated = sample_req("TASK-2", "unrelated");
        unrelated.req_type = RequirementType::Task;

        let (epic_id, story_id, task_id, unrelated_id) = (epic.id, story.id, task.id, unrelated.id);

        // Parent edges point DOWN at the child (this store's convention).
        epic.relationships
            .push(rel(RelationshipType::Parent, story_id));
        story
            .relationships
            .push(rel(RelationshipType::Parent, task_id));

        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, story, task, unrelated]);
        cache.rebuild_from_store(&store, "head").unwrap();

        // Direct children of the epic: just the story (the STORY-62 filter).
        // The transitive subtree: epic + story + task (the root is included).
        let subtree = cache.descendant_ids(&epic_id).unwrap();
        assert!(subtree.contains(&epic_id), "subtree includes the root epic");
        assert!(subtree.contains(&story_id), "subtree includes the story");
        assert!(
            subtree.contains(&task_id),
            "subtree includes the transitively-nested task"
        );
        assert!(
            !subtree.contains(&unrelated_id),
            "an unlinked sibling is NOT in the subtree"
        );
        assert_eq!(subtree.len(), 3, "exactly epic + story + task");

        // Walking from the story finds story + task but not the epic above it.
        let story_subtree = cache.descendant_ids(&story_id).unwrap();
        assert!(story_subtree.contains(&story_id));
        assert!(story_subtree.contains(&task_id));
        assert!(
            !story_subtree.contains(&epic_id),
            "descendant walk does not climb to the parent"
        );
        assert_eq!(story_subtree.len(), 2);

        // A leaf's subtree is just itself.
        let leaf_subtree = cache.descendant_ids(&task_id).unwrap();
        assert_eq!(leaf_subtree.len(), 1);
        assert!(leaf_subtree.contains(&task_id));
    }

    // TASK-955: the child may record the hierarchy edge instead of the parent
    // (a `Child` rel_type on a node points UP at its parent). descendant_ids
    // must reach the child whichever endpoint authored the edge — the same
    // either-endpoint union `aida graph tree` walks (BUG-448). trace:TASK-955
    #[test]
    fn descendant_ids_handles_child_authored_edge() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut epic = sample_req("EPIC-1", "epic");
        epic.req_type = RequirementType::Epic;
        let mut story = sample_req("STORY-1", "story");
        story.req_type = RequirementType::Story;
        let (epic_id, story_id) = (epic.id, story.id);

        // The CHILD records the edge pointing UP at its parent (Child -> parent).
        story
            .relationships
            .push(rel(RelationshipType::Child, epic_id));

        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, story]);
        cache.rebuild_from_store(&store, "head").unwrap();

        let subtree = cache.descendant_ids(&epic_id).unwrap();
        assert!(
            subtree.contains(&story_id),
            "child-authored edge still places the story under the epic"
        );
        assert_eq!(subtree.len(), 2);
    }

    // TASK-1074: the EPIC-54 discrepancy — `aida focus`'s `descendant_ids` closure
    // and `aida graph tree`'s `graph_walk::subtree_ids` must reach the SAME
    // subtree. The pathology: a story that is a child of the epic AND has a
    // SAME-RANK second parent (another story) OUTSIDE the epic. The old agnostic
    // tree walk leaked the second parent in (44 vs 43); the shared rank-oriented
    // rule excludes it. This test proves the cache CTE and the in-memory closure
    // now AGREE on that exact shape. trace:TASK-1074 | ai:claude
    #[test]
    fn descendant_ids_agrees_with_subtree_ids_on_same_rank_second_parent() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut epic = sample_req("EPIC-54", "epic");
        epic.req_type = RequirementType::Epic;
        let mut child = sample_req("STORY-699", "real child");
        child.req_type = RequirementType::Story;
        let mut second_parent = sample_req("STORY-698", "same-rank second parent");
        second_parent.req_type = RequirementType::Story;

        // epic --Parent--> child ; child --Child--> epic (convention B, both ends).
        epic.relationships
            .push(rel(RelationshipType::Parent, child.id));
        child
            .relationships
            .push(rel(RelationshipType::Child, epic.id));
        // second_parent --Parent--> child ; child --Child--> second_parent
        // (the 698<->699 shape: same STORY rank, so type gives no signal and the
        // rel_type places 698 ABOVE 699 — a parent, not a descendant of the epic).
        second_parent
            .relationships
            .push(rel(RelationshipType::Parent, child.id));
        child
            .relationships
            .push(rel(RelationshipType::Child, second_parent.id));

        let (epic_id, child_id, second_parent_id) = (epic.id, child.id, second_parent.id);
        let mut store = RequirementsStore::new();
        store.requirements.extend([epic, child, second_parent]);
        cache.rebuild_from_store(&store, "head").unwrap();

        // Cache CTE closure (includes the root); in-memory closure (excludes root).
        let desc = cache.descendant_ids(&epic_id).unwrap();
        let sub: std::collections::HashSet<Uuid> =
            crate::graph_walk::subtree_ids(&store, epic_id, None)
                .nodes
                .into_iter()
                .collect();

        assert!(desc.contains(&child_id), "real child in the cache closure");
        assert!(sub.contains(&child_id), "real child in the graph closure");
        assert!(
            !desc.contains(&second_parent_id),
            "same-rank second parent is NOT a descendant (cache)"
        );
        assert!(
            !sub.contains(&second_parent_id),
            "same-rank second parent is NOT a descendant (graph)"
        );
        // Exact agreement: descendant_ids minus the root == subtree_ids nodes.
        let desc_no_root: std::collections::HashSet<Uuid> =
            desc.into_iter().filter(|id| *id != epic_id).collect();
        assert_eq!(
            desc_no_root, sub,
            "aida focus and aida graph tree agree on subtree membership"
        );
    }

    // BUG-683: a corrupt / non-sqlite `.aida/cache.db` must NOT dead-end every
    // read. Opening it self-heals — the corrupt file is deleted, a fresh empty
    // db is recreated, and the read succeeds (rebuild-from-git happens on the
    // next stale-check because the head SHA is absent).
    #[test]
    fn open_self_heals_a_corrupt_cache_file() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        // Write non-sqlite bytes — sqlite reports SQLITE_NOTADB (the corruption
        // class) when it tries to read the header via the WAL pragma.
        std::fs::write(&cache_path, b"this is not a sqlite database at all\n").unwrap();

        // Open self-heals instead of erroring: the file is replaced and the
        // cache is usable (a query against the fresh schema succeeds).
        let cache = Cache::open(&cache_path)
            .expect("a corrupt cache file must self-heal on open, not dead-end");
        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("BUG-683-A", "healed"));
        cache
            .rebuild_from_store(&store, "head")
            .expect("the healed cache is a normal, writable db");

        // The on-disk file is now a valid sqlite db (starts with the header).
        let header = std::fs::read(&cache_path).unwrap();
        assert!(
            header.starts_with(b"SQLite format 3\0"),
            "the healed file is a real sqlite database"
        );
    }

    // BUG-683: `aida cache rebuild` must recover from a corrupt starting file
    // too — it opens the cache (via CachedGitBackend) before rebuilding, so the
    // corrupt file has to self-heal at open. We exercise the same open path a
    // rebuild would take.
    #[test]
    fn cache_open_then_rebuild_recovers_from_corrupt_file() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        std::fs::write(&cache_path, &[0u8; 4096]).unwrap(); // zeroed, non-sqlite

        let cache = Cache::open(&cache_path).expect("open self-heals the corrupt file");
        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(sample_req("BUG-683-B", "rebuilt after corruption"));
        let n = cache
            .rebuild_from_store(&store, "head")
            .expect("rebuild succeeds on the healed cache");
        assert_eq!(n, 1, "the rebuilt cache holds the store's one requirement");
    }

    // BUG-683: the self-heal is scoped to the CORRUPTION class ONLY. A transient
    // busy/lock error must NOT be misclassified as corruption (never delete the
    // file for a lock). `is_sqlite_corruption_error` is the gate — assert it
    // rejects the lock codes and accepts the corruption codes.
    #[test]
    fn corruption_detection_excludes_transient_lock_errors() {
        let lock = anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("database is locked".to_string()),
        ));
        assert!(
            !is_sqlite_corruption_error(&lock),
            "a busy/lock error is transient, NOT corruption — must not trigger a delete"
        );
        assert!(
            is_sqlite_lock_error(&lock),
            "the lock error stays classified as a lock (BUG-681 fast-fail path)"
        );

        let not_a_db = anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
            Some("file is not a database".to_string()),
        ));
        assert!(
            is_sqlite_corruption_error(&not_a_db),
            "SQLITE_NOTADB is the corruption class — self-heal applies"
        );
        assert!(
            !is_sqlite_lock_error(&not_a_db),
            "corruption is not a lock error"
        );

        let corrupt = anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("malformed image".to_string()),
        ));
        assert!(
            is_sqlite_corruption_error(&corrupt),
            "SQLITE_CORRUPT is the corruption class — self-heal applies"
        );
    }

    // BUG-1940: the broader classifier used by rebuild/verify/read hints
    // accepts the broken-FTS shape and never a lock.
    #[test]
    fn cache_corruption_classifier_accepts_broken_fts_and_rejects_locks() {
        for code in [rusqlite::ffi::SQLITE_BUSY, rusqlite::ffi::SQLITE_LOCKED] {
            let lock = anyhow::Error::from(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("database is locked".to_string()),
            ));
            assert!(
                !is_cache_corruption_error(&lock),
                "code {code} is not corruption"
            );
        }
        let vtab = anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some("vtable constructor failed: requirements_fts".to_string()),
        ));
        assert!(is_cache_corruption_error(&vtab));
        let corrupt_vtab = anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(267), // SQLITE_CORRUPT_VTAB
            None,
        ));
        assert!(is_cache_corruption_error(&corrupt_vtab));
    }

    // BUG-1940: integrity_problem finds a broken FTS table, quarantine moves
    // the files aside, and the reopened handle is a usable fresh cache.
    #[test]
    fn integrity_problem_then_quarantine_and_reopen_recovers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).unwrap();
        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("BUG-1940-A", "fts row"));
        cache.rebuild_from_store(&store, "head").unwrap();
        assert_eq!(cache.integrity_problem().unwrap(), None, "healthy cache");

        let breaker = Connection::open(&path).unwrap();
        breaker
            .execute_batch("DROP TABLE requirements_fts_config")
            .unwrap();
        drop(breaker);
        let problem = cache.integrity_problem().unwrap().expect("damage found");
        assert!(problem.contains("requirements_fts"), "{problem}");

        let (moved, found) = cache.quarantine_and_reopen().unwrap();
        assert!(
            found.is_some(),
            "re-check under the lock still finds damage"
        );
        assert!(!moved.is_empty());
        assert!(moved[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("cache.db.corrupt-"));
        assert!(moved[0].exists());
        assert_eq!(
            cache.rebuild_from_store(&store, "head").unwrap(),
            1,
            "the reopened handle rebuilds into a fresh file"
        );
        assert_eq!(cache.integrity_problem().unwrap(), None);
    }

    // BUG-1940: quarantine names never collide (main, -wal and -shm are all
    // checked) and only the newest QUARANTINE_KEEP sets are retained.
    #[test]
    fn quarantine_names_are_unique_and_old_sets_are_pruned() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let mut bases = Vec::new();
        for round in 0..4 {
            std::fs::write(&path, format!("bad {round}")).unwrap();
            std::fs::write(format!("{}-wal", path.display()), "wal").unwrap();
            let moved = quarantine_cache_files(&path).unwrap();
            assert_eq!(moved.len(), 2, "main + wal moved");
            assert!(!path.exists());
            assert!(!Path::new(&format!("{}-wal", path.display())).exists());
            bases.push(moved[0].clone());
        }
        let unique: HashSet<_> = bases.iter().collect();
        assert_eq!(unique.len(), 4, "every round got its own name: {bases:?}");
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("cache.db.corrupt-"))
            .collect();
        assert_eq!(left.len(), QUARANTINE_KEEP * 2, "{left:?}");
        for kept in &bases[bases.len() - QUARANTINE_KEEP..] {
            assert!(kept.exists(), "newest sets survive: {kept:?}");
        }
        assert!(!bases[0].exists(), "oldest set pruned");
        // The newest set holds the latest bytes.
        assert_eq!(std::fs::read_to_string(&bases[3]).unwrap(), "bad 3");
    }

    // BUG-1940: the CLI hint keys on the CacheCorruption tag, applied only to
    // errors from the cache file; lock errors are never tagged.
    #[test]
    fn tag_cache_corruption_tags_only_corruption() {
        let path = Path::new("project/.aida/cache.db");
        let corrupt = anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            None,
        ));
        let tagged = tag_cache_corruption(path, corrupt);
        assert!(tagged
            .chain()
            .any(|c| c.downcast_ref::<CacheCorruption>().is_some()));
        assert!(
            is_cache_corruption_error(&tagged),
            "the sqlite cause stays reachable"
        );
        let busy = anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        let busy = tag_cache_corruption(path, busy);
        assert!(!busy
            .chain()
            .any(|c| c.downcast_ref::<CacheCorruption>().is_some()));
    }

    // BUG-1940: a healthy cache under another connection's write lock is not
    // reported as damaged (BUSY is not corruption).
    #[test]
    fn integrity_problem_on_a_locked_healthy_cache_is_not_damage() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).unwrap();
        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("BUG-1940-B", "locked"));
        cache.rebuild_from_store(&store, "head").unwrap();
        let holder = Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let got = cache.integrity_problem();
        assert!(
            !matches!(got, Ok(Some(_))),
            "a lock is never reported as damage: {got:?}"
        );
        holder.execute_batch("ROLLBACK").unwrap();
        assert!(path.exists());
    }

    // trace:BUG-1752 | ai:codex
    #[cfg(unix)]
    #[test]
    fn old_stamp_in_unwritable_cache_with_live_wal_keeps_committed_rows() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).unwrap();
        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("BUG-1752", "readable"));
        cache.rebuild_from_store(&store, "head").unwrap();
        let old = (current_schema_version_num() - 1).to_string();
        cache.set_meta(META_KEY_SCHEMA_VERSION, &old).unwrap();
        drop(cache);

        // Keep WAL shared memory live across chmod. A WAL reader can only
        // attach to a read-only directory when another connection owns -shm.
        let wal_keeper = Connection::open(&path).unwrap();
        wal_keeper
            .execute_batch("BEGIN DEFERRED; SELECT * FROM cache_meta;")
            .unwrap();

        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
        let dir_mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
        let result = (|| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(file_mode & !0o222))?;
            std::fs::set_permissions(
                dir.path(),
                std::fs::Permissions::from_mode(dir_mode & !0o222),
            )?;
            let cache = Cache::open(&path).context("reopen read-only cache")?;
            let snapshot = cache.read_snapshot().context("pin read-only snapshot")?;
            let rows = snapshot
                .list_summaries(&ListFilter {
                    defer: DeferFilter::Both,
                    ..Default::default()
                })
                .context("query read-only snapshot")?;
            anyhow::ensure!(rows
                .iter()
                .any(|row| row.spec_id.as_deref() == Some("BUG-1752")));
            anyhow::ensure!(cache.migration_pending());
            let stamp: String = snapshot.get_meta(META_KEY_SCHEMA_VERSION)?.unwrap();
            anyhow::ensure!(
                stamp == old,
                "read-only open must preserve the on-disk stamp"
            );
            drop(snapshot);
            drop(cache);
            drop(wal_keeper);
            Ok::<_, anyhow::Error>(())
        })();
        // Restore permissions even when an assertion fails, so the tempdir can
        // always be removed cleanly.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(file_mode)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(dir_mode)).unwrap();
        result.unwrap();
    }

    // trace:BUG-1752 | ai:codex
    #[cfg(unix)]
    #[test]
    fn empty_old_stamp_in_unwritable_cache_with_live_wal_defers_migration() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        drop(Cache::open(&path).unwrap());
        let old = (current_schema_version_num() - 1).to_string();
        let conn = Connection::open(&path).unwrap();
        set_meta_on(&conn, META_KEY_SCHEMA_VERSION, &old).unwrap();
        drop(conn);
        // The cache handle under test is opened later; this second connection
        // preserves the live WAL shared-memory region through the chmod.
        let wal_keeper = Connection::open(&path).unwrap();
        wal_keeper
            .execute_batch("BEGIN DEFERRED; SELECT * FROM cache_meta;")
            .unwrap();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
        let dir_mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
        let result = (|| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(file_mode & !0o222))?;
            std::fs::set_permissions(
                dir.path(),
                std::fs::Permissions::from_mode(dir_mode & !0o222),
            )?;
            let cache = Cache::open(&path)?;
            anyhow::ensure!(cache.migration_pending());
            let got = cache.get_meta(META_KEY_SCHEMA_VERSION)?;
            anyhow::ensure!(got.as_deref() == Some(old.as_str()));
            drop(cache);
            drop(wal_keeper);
            Ok::<_, anyhow::Error>(())
        })();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(file_mode)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(dir_mode)).unwrap();
        result.unwrap();
    }

    // BUG-683: a lock-held cache must keep failing as a LOCK (not be deleted as
    // corruption). Hold an exclusive write lock, disable the retry ladder, and
    // assert the file survives and the error is the lock message — never the
    // corruption self-heal.
    #[test]
    fn locked_cache_is_not_treated_as_corruption() {
        let dir = tempdir().unwrap();
        let cache_path = dir.path().join("cache.db");
        // Establish a healthy cache first.
        drop(Cache::open(&cache_path).unwrap());

        // Hold an exclusive write transaction on a separate connection so the
        // cache is under lock contention while we re-open it.
        let holder = Connection::open(&cache_path).unwrap();
        holder.busy_timeout(Duration::from_millis(0)).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        // Re-open while the lock is held. Whatever the outcome (WAL lets the
        // read through, or a lock surfaces), the corruption guard must NOT fire:
        // the file must survive untouched. (No env-var fiddling — that would
        // race sibling tests; the classification is asserted directly by
        // `corruption_detection_excludes_transient_lock_errors`.)
        let _ = open_connection_with_retry(&cache_path, &cache_lock_info_path(&cache_path));
        holder.execute_batch("ROLLBACK").unwrap();

        assert!(
            cache_path.exists(),
            "a lock-contended open must NEVER delete the cache file (BUG-683 corruption-only scope)"
        );
        // And the file is still a valid sqlite db (never replaced).
        let header = std::fs::read(&cache_path).unwrap();
        assert!(
            header.starts_with(b"SQLite format 3\0"),
            "the healthy cache file was not clobbered by a lock event"
        );
    }

    /// TASK-1176: the `Superseded` status round-trips through BOTH persistence
    /// layers — the git-canonical YAML (serde, the writer of record) and the
    /// SQLite read-projection — and stays reachable by a `--status superseded`
    /// filter afterwards.
    ///
    /// A new enum variant that serializes but does not survive the cache
    /// projection would make every superseded spec invisible to the cache-backed
    /// surfaces (`aida list` / `search` / `status`) while still sitting on disk.
    // trace:TASK-1176 | ai:claude
    #[test]
    fn superseded_round_trips_through_yaml_and_cache() {
        // ── YAML leg: the orphan-branch writer of record ──────────────────
        let mut superseded = sample_req("ADR-3", "the replaced decision");
        superseded.req_type = RequirementType::Decision;
        superseded.status = RequirementStatus::Superseded;
        let yaml = serde_yaml::to_string(&superseded).unwrap();
        assert!(
            yaml.contains("Superseded"),
            "status must serialize by name: {yaml}"
        );
        let superseded: Requirement = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(superseded.status, RequirementStatus::Superseded);
        assert!(
            superseded.custom_status.is_none(),
            "a canonical status must never land in custom_status"
        );

        // ── Cache leg: the derived read-projection ────────────────────────
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();
        let mut rejected = sample_req("ADR-4", "the declined decision");
        rejected.req_type = RequirementType::Decision;
        rejected.status = RequirementStatus::Rejected;

        let mut store = RequirementsStore::new();
        store.requirements.extend([superseded, rejected]);
        cache.rebuild_from_store(&store, "head").unwrap();

        let everything = ListFilter {
            archive: ArchiveFilter::Both,
            defer: DeferFilter::Both,
            ..Default::default()
        };
        let rows = cache.list_summaries(&everything).unwrap();
        let projected = rows
            .iter()
            .find(|r| r.spec_id.as_deref() == Some("ADR-3"))
            .expect("the superseded spec must project into the cache");
        assert_eq!(
            projected.status,
            RequirementStatus::Superseded.cache_key(),
            "the cache stores the canonical cache-key form"
        );

        // ...and the status filter finds it — WITHOUT sweeping up the rejected
        // sibling, which is the whole point of a distinct state.
        for spelling in ["superseded", "Superseded", "SUPERSEDED"] {
            let hits = cache
                .list_summaries(&ListFilter {
                    status: Some(spelling.to_string()),
                    archive: ArchiveFilter::Both,
                    defer: DeferFilter::Both,
                    ..Default::default()
                })
                .unwrap();
            let ids: Vec<&str> = hits.iter().filter_map(|r| r.spec_id.as_deref()).collect();
            assert_eq!(ids, vec!["ADR-3"], "--status {spelling}");
        }
    }

    /// BUG-1644: a cache write through a sibling worktree's SYMLINKED
    /// `cache.db` claims the SHARED sidecar beside the main checkout's real
    /// cache (the path `Cache::open` resolved), never one beside the symlink.
    /// Built under the canonical temp root (macOS `/var` -> `/private/var`).
    // trace:BUG-1644 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1644_with_cache_write_claims_shared_sidecar_through_worktree_symlink() {
        let root = tempdir().unwrap();
        let base = std::fs::canonicalize(root.path()).unwrap();
        let main_aida = base.join("main").join(".aida");
        let wt_aida = base.join("wt-sibling").join(".aida");
        std::fs::create_dir_all(&main_aida).unwrap();
        std::fs::create_dir_all(&wt_aida).unwrap();
        let main_cache = main_aida.join("cache.db");
        drop(Cache::open(&main_cache).unwrap());
        let wt_cache = wt_aida.join("cache.db");
        std::os::unix::fs::symlink(&main_cache, &wt_cache).unwrap();

        let shared_sidecar = main_aida.join("cache.db.lock-info");
        let worktree_sidecar = wt_aida.join("cache.db.lock-info");
        let cache = Cache::open(&wt_cache).unwrap();
        assert_eq!(cache.lock_info_path(), shared_sidecar.as_path());

        let mut ran = false;
        with_cache_write(
            cache.path(),
            cache.lock_info_path(),
            "bug-1644 test write",
            cache.is_read_only(),
            || {
                ran = true;
                let info = read_cache_lock_info(&main_cache)?
                    .expect("the shared sidecar must exist during the write");
                assert_eq!(info.pid, std::process::id());
                assert!(
                    !worktree_sidecar.exists(),
                    "no sidecar may be written beside the worktree symlink"
                );
                Ok(())
            },
        )
        .unwrap();
        assert!(ran);
        // Released at the shared location; nothing leaked beside the symlink.
        assert!(!shared_sidecar.exists());
        assert!(!worktree_sidecar.exists());
    }

    // ---------------------------------------------------------------- TASK-1515

    /// A store whose every row is labelled with its build: titles are
    /// `<label>-<k>`, so a reader can check that the rows it sees belong to
    /// the head SHA it sees (`<label>`).
    // trace:TASK-1515 | ai:claude
    fn task_1515_store(label: &str, n: usize) -> RequirementsStore {
        let mut store = RequirementsStore::new();
        for k in 0..n {
            store.requirements.push(sample_req(
                &format!("FR-1-{:03}", k + 1),
                &format!("{label}-{k}"),
            ));
        }
        store
    }

    /// One read transaction on a SEPARATE connection: the recorded head SHA,
    /// the cached titles, and the stamped schema version.
    // trace:TASK-1515 | ai:claude
    fn task_1515_snapshot(conn: &Connection) -> (Option<String>, Vec<String>, Option<String>) {
        conn.execute_batch("BEGIN").unwrap();
        let meta = |key: &str| {
            conn.query_row(
                "SELECT value FROM cache_meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .unwrap()
        };
        let sha = meta(META_KEY_SOURCE_HEAD_SHA);
        let version = meta(META_KEY_SCHEMA_VERSION);
        let mut stmt = conn
            .prepare("SELECT title FROM requirements_cache ORDER BY title")
            .unwrap();
        let titles = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        drop(stmt);
        conn.execute_batch("COMMIT").unwrap();
        (sha, titles, version)
    }

    /// Make every write of the `source_head_sha` stamp fail, so a test can
    /// prove the rows roll back with it (they share one transaction).
    // trace:TASK-1515 | ai:claude
    fn task_1515_fail_head_stamp(conn: &Connection, on: bool) {
        if on {
            conn.execute_batch(&format!(
                "CREATE TRIGGER t1515_ins BEFORE INSERT ON cache_meta
                   WHEN NEW.key = '{META_KEY_SOURCE_HEAD_SHA}'
                   BEGIN SELECT RAISE(ABORT, 'task-1515 injected stamp failure'); END;
                 CREATE TRIGGER t1515_upd BEFORE UPDATE ON cache_meta
                   WHEN NEW.key = '{META_KEY_SOURCE_HEAD_SHA}'
                   BEGIN SELECT RAISE(ABORT, 'task-1515 injected stamp failure'); END;"
            ))
            .unwrap();
        } else {
            conn.execute_batch("DROP TRIGGER t1515_ins; DROP TRIGGER t1515_upd;")
                .unwrap();
        }
    }

    // TASK-1515: the rows and the head/built_at/version stamps are ONE
    // transaction. If the stamp fails, the rows must roll back with it; the
    // pre-fix code committed the rows first and stamped afterwards, leaving
    // HEAD-B rows labelled HEAD-A.
    // trace:TASK-1515 | ai:claude
    #[test]
    fn task_1515_rebuild_rows_roll_back_when_the_stamp_fails() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).unwrap();
        cache
            .rebuild_from_store(&task_1515_store("A", 3), "A")
            .unwrap();
        let built_a = cache.built_at().unwrap();
        let reader = Connection::open(&path).unwrap();

        task_1515_fail_head_stamp(&reader, true);
        let err = cache
            .rebuild_from_store(&task_1515_store("B", 5), "B")
            .unwrap_err();
        assert!(format!("{err:#}").contains("injected"), "{err:#}");

        let (sha, titles, _) = task_1515_snapshot(&reader);
        assert_eq!(sha.as_deref(), Some("A"));
        assert_eq!(titles, vec!["A-0", "A-1", "A-2"], "rows must roll back");
        assert_eq!(
            cache.built_at().unwrap(),
            built_a,
            "built_at rolls back too"
        );

        task_1515_fail_head_stamp(&reader, false);
        cache
            .rebuild_from_store(&task_1515_store("B", 5), "B")
            .unwrap();
        let (sha, titles, version) = task_1515_snapshot(&reader);
        assert_eq!(sha.as_deref(), Some("B"));
        assert_eq!(titles.len(), 5);
        assert!(titles.iter().all(|t| t.starts_with("B-")));
        assert_eq!(version.as_deref(), Some(SCHEMA_VERSION));
    }

    // TASK-1515: an open that needs a schema migration while the old tables
    // still hold rows must NOT commit the drop. A reader connection held open
    // across the migration keeps seeing the old rows (never empty tables)
    // until the drop, schema apply, refill and stamps commit together, and a
    // failed rebuild leaves the old tables intact.
    // trace:TASK-1515 | ai:claude
    #[test]
    fn task_1515_migration_drop_commits_with_the_rebuild_for_a_held_reader() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        {
            let cache = Cache::open(&path).unwrap();
            cache
                .rebuild_from_store(&task_1515_store("A", 3), "A")
                .unwrap();
        }
        let older = (current_schema_version_num() - 1).to_string();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute(
                "UPDATE cache_meta SET value = ?1 WHERE key = ?2",
                params![older, META_KEY_SCHEMA_VERSION],
            )
            .unwrap();

        // A read transaction that stays open across the whole migration.
        let held = Connection::open(&path).unwrap();
        held.execute_batch("BEGIN").unwrap();
        let held_count = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM requirements_cache", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(held_count(&held), 3);

        let cache = Cache::open(&path).unwrap();
        assert!(cache.migration_pending(), "rows present: drop is deferred");
        assert_eq!(cache.source_head_sha().unwrap(), None, "pending = stale");
        assert!(cache.is_stale("A").unwrap());
        // Nothing was committed by the open: a fresh reader transaction still
        // sees the old rows, the old head and the old stamp.
        let (sha, titles, version) = task_1515_snapshot(&reader);
        assert_eq!(sha.as_deref(), Some("A"));
        assert_eq!(titles, vec!["A-0", "A-1", "A-2"], "never empty tables");
        assert_eq!(version.as_deref(), Some(older.as_str()));
        // A second open (another process) re-detects the same migration.
        assert!(Cache::open(&path).unwrap().migration_pending());

        // A rebuild that fails at its stamp rolls back the drop as well.
        task_1515_fail_head_stamp(&reader, true);
        cache
            .rebuild_from_store(&task_1515_store("B", 4), "B")
            .unwrap_err();
        let (sha, titles, version) = task_1515_snapshot(&reader);
        assert_eq!(sha.as_deref(), Some("A"));
        assert_eq!(titles, vec!["A-0", "A-1", "A-2"]);
        assert_eq!(version.as_deref(), Some(older.as_str()));
        assert!(cache.migration_pending());
        task_1515_fail_head_stamp(&reader, false);

        cache
            .rebuild_from_store(&task_1515_store("B", 4), "B")
            .unwrap();
        assert!(!cache.migration_pending());
        assert_eq!(cache.source_head_sha().unwrap().as_deref(), Some("B"));
        // The held snapshot still sees the old committed rows...
        assert_eq!(held_count(&held), 3);
        held.execute_batch("COMMIT").unwrap();
        // ...and the next one sees the fully rebuilt tables and stamps.
        let (sha, titles, version) = task_1515_snapshot(&held);
        assert_eq!(sha.as_deref(), Some("B"));
        assert_eq!(titles, vec!["B-0", "B-1", "B-2", "B-3"]);
        assert_eq!(version.as_deref(), Some(SCHEMA_VERSION));
        assert!(!Cache::open(&path).unwrap().migration_pending());
    }

    // TASK-1515: a second connection reading continuously while rebuilds
    // (some of them schema migrations) commit must only ever see a complete
    // build: never empty tables, never rows of one build labelled with
    // another build's head SHA, never a partial row set.
    // trace:TASK-1515 | ai:claude
    #[test]
    fn task_1515_concurrent_reader_never_sees_mixed_heads_or_empty_tables() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let rows_for = |i: usize| 2 + i % 4;
        {
            let cache = Cache::open(&path).unwrap();
            cache
                .rebuild_from_store(&task_1515_store("g0", rows_for(0)), "g0")
                .unwrap();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = {
            let (path, stop, reads) = (path.clone(), stop.clone(), reads.clone());
            std::thread::spawn(move || {
                let conn = Connection::open(&path).unwrap();
                while !stop.load(Ordering::SeqCst) {
                    let (sha, titles, _) = task_1515_snapshot(&conn);
                    let sha = sha.expect("a committed build always carries its head");
                    let i: usize = sha[1..].parse().unwrap();
                    assert_eq!(titles.len(), rows_for(i), "partial/empty build {sha}");
                    assert!(
                        titles.iter().all(|t| t.starts_with(&format!("{sha}-"))),
                        "rows from another build labelled {sha}: {titles:?}"
                    );
                    reads.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        let older = (current_schema_version_num() - 1).to_string();
        let writer_meta = Connection::open(&path).unwrap();
        for i in 1..=24 {
            if i % 3 == 0 {
                // Force a deferred migration on the next open.
                writer_meta
                    .execute(
                        "UPDATE cache_meta SET value = ?1 WHERE key = ?2",
                        params![older, META_KEY_SCHEMA_VERSION],
                    )
                    .unwrap();
            }
            let cache = Cache::open(&path).unwrap();
            assert_eq!(cache.migration_pending(), i % 3 == 0);
            let label = format!("g{i}");
            cache
                .rebuild_from_store(&task_1515_store(&label, rows_for(i)), &label)
                .unwrap();
            // Give the reader a chance to observe this committed build.
            let seen = reads.load(Ordering::SeqCst);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while reads.load(Ordering::SeqCst) == seen && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
        }
        stop.store(true, Ordering::SeqCst);
        reader.join().expect("reader saw an inconsistent snapshot");
        assert!(reads.load(Ordering::SeqCst) > 0);
    }
    // trace:TASK-1587 | ai:antigravity
    #[test]
    fn list_summaries_sorts_by_id() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let b = sample_req("B-2", "second");
        let a = sample_req("A-1", "first");
        let c = sample_req("C-3", "third");

        let mut store = RequirementsStore::new();
        store.requirements.push(b);
        store.requirements.push(c);
        store.requirements.push(a);
        cache.rebuild_from_store(&store, "head").unwrap();

        let rows = cache
            .list_summaries(&ListFilter {
                sort: SortOrder::IdAsc,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].spec_id.as_deref(), Some("A-1"));
        assert_eq!(rows[1].spec_id.as_deref(), Some("B-2"));
        assert_eq!(rows[2].spec_id.as_deref(), Some("C-3"));
    }

    // trace:STORY-1644 | ai:claude — natural numeric order, agreed ID as the
    // key, node-aware IDs after agreed IDs of their type, and the limit
    // applied AFTER the natural sort (not to SQLite's text order).
    #[test]
    fn list_summaries_id_sort_is_natural_and_limit_follows_sort() {
        let dir = tempdir().unwrap();
        let cache = Cache::open(dir.path().join("cache.db")).unwrap();

        let mut store = RequirementsStore::new();
        for id in [
            "FAQ-11",
            "FAQ-2",
            "TASK-1000",
            "FAQ-1-232",
            "TASK-2",
            "BUG-9",
        ] {
            store.requirements.push(sample_req(id, id));
        }
        // A promoted spec: node-aware spec_id, agreed FAQ-10 is the sort key.
        let mut promoted = sample_req("FAQ-1-7", "promoted");
        promoted.agreed_id = Some("FAQ-10".into());
        store.requirements.push(promoted);
        cache.rebuild_from_store(&store, "head").unwrap();

        let display = |rows: &[RequirementSummary]| -> Vec<String> {
            rows.iter()
                .map(|r| {
                    r.agreed_id
                        .clone()
                        .or_else(|| r.spec_id.clone())
                        .unwrap_or_default()
                })
                .collect()
        };
        let all = cache
            .list_summaries(&ListFilter {
                sort: SortOrder::IdAsc,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            display(&all),
            [
                "BUG-9",
                "FAQ-2",
                "FAQ-10",
                "FAQ-11",
                "FAQ-1-232",
                "TASK-2",
                "TASK-1000"
            ]
        );

        let limited = cache
            .list_summaries(&ListFilter {
                sort: SortOrder::IdAsc,
                limit: Some(3),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(display(&limited), ["BUG-9", "FAQ-2", "FAQ-10"]);
    }

    // BUG-1929: the WAL sidecars survive the last connection closing, so a
    // contained session's sandbox (which binds only existing files, by inode)
    // keeps a live, shared WAL.
    // trace:BUG-1929 | ai:claude
    #[test]
    fn cache_connections_persist_wal() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let cache = Cache::open(&path).unwrap();
        let mut store = RequirementsStore::new();
        store.requirements.push(sample_req("BUG-1929", "persist"));
        cache.rebuild_from_store(&store, "head").unwrap();
        drop(cache);
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{}{suffix}", path.display()));
            assert!(
                sidecar.exists(),
                "{} must persist after close",
                sidecar.display()
            );
        }
        let reopened = Cache::open(&path).unwrap();
        assert!(!reopened.is_read_only());
    }

    // BUG-1929: a read-only cache DIRECTORY with writable database and WAL
    // files (what a contained session's sandbox grants) is writable, and a
    // write through it lands.
    // trace:BUG-1929 | ai:claude
    #[cfg(unix)]
    #[test]
    fn writable_cache_files_in_read_only_dir_count_as_writable() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping: root ignores directory permissions");
            return;
        }
        let dir = tempdir().unwrap();
        let cache_dir = dir.path().join(".aida");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let path = cache_dir.join("cache.db");
        drop(Cache::open(&path).unwrap());
        let dir_mode = std::fs::metadata(&cache_dir).unwrap().permissions().mode();
        std::fs::set_permissions(
            &cache_dir,
            std::fs::Permissions::from_mode(dir_mode & !0o222),
        )
        .unwrap();
        let result = (|| -> Result<()> {
            let cache = Cache::open(&path)?;
            anyhow::ensure!(
                !cache.is_read_only(),
                "file-level write access must be enough"
            );
            let mut store = RequirementsStore::new();
            store.requirements.push(sample_req("BUG-1929", "lands"));
            cache.rebuild_from_store(&store, "head")?;
            Ok(())
        })();
        std::fs::set_permissions(&cache_dir, std::fs::Permissions::from_mode(dir_mode)).unwrap();
        result.unwrap();
    }
}
