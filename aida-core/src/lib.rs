#![allow(warnings)]
#![allow(clippy::all)]
//! # aida-core — the AIDA engine
//!
//! `aida-core` is the requirement-graph engine that every other AIDA crate is
//! built on. It owns the data model ([`Requirement`], [`RequirementsStore`]),
//! the storage backends (git-canonical [`CachedGitBackend`], the [`Cache`]
//! read-projection, legacy [`SqliteBackend`]/[`YamlBackend`]), the distributed
//! ID system ([`node`]/[`dispenser`]), the cross-spec graph queries
//! ([`graph_walk`], [`pickability`]), and the supporting subsystems (AI
//! evaluation, integrations, scaffolding, telemetry, …).
//!
//! ## Public API surface (STORY-266)
//!
//! The intended public API surface — the load-bearing types/functions that the
//! in-tree consumers depend on — is documented item-by-item in
//! [`docs/internal/api/aida-core.md`](https://github.com/joemooney/aida/blob/main/docs/internal/api/aida-core.md).
//! That file is the authoritative contract: it lists each consumed type/fn with
//! a one-line description and marks which modules are intended-public vs.
//! incidentally-`pub` internals.
//!
//! **Who consumes this crate as a Rust library:** `aida-cli` (the `aida` binary,
//! which also hosts the MCP server in `aida-cli/src/mcp.rs`) and `aida-server`
//! (the REST/gRPC service). Note that `aida-tui` — the PTY-hosting terminal
//! shell (EPIC-26) — does **not** link against `aida-core`; it talks to the
//! `aida` CLI subprocess + status files instead. The API contract therefore
//! serves the CLI/MCP/server consumers, not the TUI.
//!
//! ### The stable core (always-on, no feature gate)
//!
//! - [`Requirement`], [`RequirementsStore`] — the data model. A `Requirement`
//!   is a single spec node; a `RequirementsStore` is the in-memory graph of all
//!   of them plus relationships, queue entries, and config.
//! - [`models`] — the rest of the domain enums/structs: [`RequirementType`],
//!   [`RequirementStatus`], [`RequirementPriority`], [`RelationshipType`],
//!   [`Relationship`], [`Comment`], [`QueueEntry`], [`ImplementationInfo`],
//!   [`HistoryEntry`], etc.
//! - [`graph_walk`] — transitive cross-spec queries (`walk`, `walk_union`,
//!   `status_rollup`, [`graph_walk::Direction`]).
//! - [`pickability`] — "is this spec workable now?" given blocked-by edges.
//! - [`node`], [`dispenser`] — the distributed ID system (block allocation +
//!   counters) that lets multiple machines mint unique spec IDs offline.
//!
//! ### The `native` surface (default feature, filesystem + git)
//!
//! - [`db`] — the storage backends and the [`DatabaseBackend`] trait they
//!   implement. [`CachedGitBackend`] (git-canonical + SQLite cache) is the
//!   default; [`create_backend`]/[`open_or_create`] are the entry points.
//! - [`storage`], [`object_store`] — the lower-level YAML object store and the
//!   higher-level [`Storage`] facade (locking, save/add results).
//! - [`scaffolding`], [`templates`], [`registry`], [`project`] — `aida init`
//!   machinery and embedded templates.
//! - [`report`], [`workspace`], [`user_prefs`] — reporting + per-user config.
//!
//! ### Feature-gated surfaces
//!
//! - `github` / `gitlab` / `jira` — issue-tracker [`integrations`] (clients +
//!   config types).
//! - `postgres` — `db::PostgresBackend` and its migration helpers.
//!
//! ## What is NOT public API
//!
//! Many modules are `pub` only because `aida-cli` reaches into them as a
//! same-workspace sibling; they are **internal** and may change without notice.
//! See `docs/internal/api/aida-core.md` for the explicit internal-vs-public split. As a
//! rule of thumb: anything not re-exported at the crate root and not listed in
//! that doc should be treated as internal.
//!
//! trace:STORY-266 | ai:claude

// The advisor's standing goal. trace:STORY-2243 | ai:claude
#[cfg(feature = "native")]
pub mod advisor_goal;
pub mod agents_config;
pub mod ai;
pub mod alias;
// Dry-run inventory of tracked AIDA scaffolding for adoption. trace:STORY-1741 | ai:claude
#[cfg(all(unix, feature = "native"))]
pub mod adoption_migration;
// Shared non-executable adoption settings on the store plane. trace:STORY-1741 | ai:claude
#[cfg(all(unix, feature = "native"))]
pub mod adoption_plane;
// Its ignored local projection. trace:STORY-1741 | ai:claude
#[cfg(all(unix, feature = "native"))]
pub mod adoption_projection;
pub mod analytics;
pub mod block_allocation;
// trace:BUG-2017 | ai:codex
#[cfg(all(unix, feature = "native"))]
pub mod allocation_authority;
// trace:BUG-2017 | ai:claude
#[cfg(feature = "native")]
pub mod allocation_conflicts;
// trace:STORY-B6B1278890774EF993D2EBC327862470-095 | ai:claude
#[cfg(feature = "native")]
pub mod allocation_lineage;
// trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
#[cfg(feature = "native")]
pub mod store_hubs;
// Typed conditions for deferral, handoffs and recurrence escalation.
// trace:STORY-2402 | ai:claude
pub mod condition;
// trace:BUG-2017 | ai:codex
pub mod conflict;
#[cfg(all(unix, feature = "native"))]
pub mod work_binding;
// Explicit, data-only host constraint checks. trace:STORY-1673 | ai:codex
pub mod constraints;
#[cfg(all(unix, feature = "native"))]
pub mod daemon;
pub mod db;
pub mod deps_sweep;
pub mod dispatch_routing;
pub mod dispenser;
// Driver registry + derived per-spec driver. trace:STORY-1653 | ai:claude
pub mod docs_review;
pub mod driver_registry;
// trace:TASK-0417 | ai:claude
pub mod ears_lint;
// trace:STORY-1427 | ai:claude
pub mod export;
pub mod gates;
// trace:STORY-476 | ai:claude
pub mod external_refs;
pub mod external_tool_output;
#[cfg(feature = "native")]
pub mod file_lock;
pub mod fs_atomic;
#[cfg(feature = "native")]
pub mod git_ops;
pub mod graph_walk;
// trace:BUG-2192 | ai:claude
mod host_git_cache;
mod hypothesis;
mod store_hooks;
// trace:TASK-1513 | ai:claude
pub mod home;
pub mod typescript;
// trace:BUG-1535 | ai:claude
pub mod id_collisions;
// trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — numeric ID identity.
pub mod id_identity;
// trace:STORY-1644 | ai:claude — natural numeric requirement-ID ordering.
pub mod id_order;
pub mod idle;
pub mod import;
pub mod integrations;
// Disk-saturation evidence for lock waits. trace:BUG-HOME-041 | ai:claude
pub mod io_pressure;
pub mod project_manifest;
// trace:TASK-737 | ai:claude
pub mod lifecycle;
// Shared /proc process-liveness probe + lease/spec liveness classifiers, lifted
// out of aida-cli so aida-tui can compute per-spec liveness in-process (BUG-677).
// Native-gated: the probe leans on `sysinfo` + `dirs`.
// trace:BUG-677 | ai:claude
#[cfg(feature = "native")]
pub mod liveness;
// Pure agent-launch policy. trace:STORY-2326 | ai:claude
pub mod launch_policy;
// Injected execution inputs. trace:STORY-2538 | ai:codex
pub mod exec_context;
// trace:STORY-2539 | ai:codex
pub mod vendors;
// Pure advisor-directed worktree-lock verifier (STORY-711 slice 1). No
// dependencies beyond std, so unlike `liveness` it needs no feature gate.
// trace:STORY-711 | ai:claude
pub mod lock;
pub mod mailbox;
// Mail-source permits and the retention barrier. trace:STORY-1843 | ai:claude
#[cfg(all(unix, feature = "native"))]
pub mod mailbox_lifecycle;
#[cfg(all(not(unix), feature = "native"))]
#[path = "mailbox_lifecycle_stub.rs"]
pub mod mailbox_lifecycle;
// trace:STORY-1843 | ai:claude
#[cfg(feature = "native")]
pub mod mailbox_identity;
// trace:STORY-1843 | ai:claude
pub mod mailbox_logical;
// Role-cohort delivery ownership (slice D1). trace:STORY-1843 | ai:claude
pub mod mailbox_delivery;
pub mod meta;
pub mod models;
pub mod node;
pub mod node_alias;
pub mod object_store;
pub mod oplog;
#[cfg(feature = "native")]
pub mod origin_prompt;
/// trace:STORY-333 | ai:claude
pub mod pickability;
#[cfg(feature = "native")]
pub mod pid_observer;
/// The primary-checkout delete guard. trace:BUG-2844 | ai:claude
pub mod primary_checkout;
#[cfg(feature = "native")]
pub mod proc_identity;
#[cfg(feature = "native")]
pub mod process_probe;
#[cfg(feature = "native")]
pub mod project;
#[cfg(feature = "native")]
pub mod provenance;
#[cfg(feature = "native")]
pub mod rebase;
#[cfg(feature = "native")]
pub mod registry;
#[cfg(feature = "native")]
pub mod report;
pub mod review_config;
// trace:STORY-3076 | ai:antigravity
pub mod review_engine;
pub mod secret_screen;
// trace:BUG-626 | ai:claude
pub mod rollup;
#[cfg(feature = "native")]
pub mod scaffolding;
// trace:BUG-2169 | ai:claude — file-only detection of a contained seat's private clone.
pub mod seat_clone_detect;
#[cfg(feature = "native")]
pub mod storage;
// trace:TASK-1141 | ai:claude
pub mod store_locate;
// trace:STORY-648 | ai:claude
pub mod team;
pub mod telemetry;
#[cfg(feature = "native")]
pub mod templates;
// TOML string quoting for hand-built config files. trace:BUG-1649 | ai:claude
// trace:BUG-1650 | ai:claude
pub mod toml_quote;
// Shared transport admission precedes store/counter locks. trace:STORY-1742 | ai:codex
#[cfg(all(unix, feature = "native"))]
pub mod transport_policy;
// Shared refusal-only content grammar; no intake adapter authority. trace:STORY-1742 | ai:codex
pub mod transport_sanitization;
#[cfg(feature = "native")]
pub mod user_prefs;
#[cfg(feature = "native")]
pub mod workspace;
// Worktree warm-pool (STORY-714): registry + tiered destroy + lifecycle hooks.
// Live-process guard before any worktree removal (BUG-1947).
pub mod worktree_holders;
pub mod worktree_hooks;
pub mod worktree_pool;
#[cfg(feature = "native")]
pub mod worktree_registration;
// Migration of pre-pool sibling worktrees into the registry (TASK-1009).
pub mod worktree_pool_adopt;
pub mod worktree_pool_destroy;
pub mod yaml_helpers;

/// The ONE process-wide lock for aida-core tests that mutate the process
/// environment. `std::env::set_var` is not thread-safe across keys (a
/// `setenv` can realloc `environ` while another thread reads an unrelated
/// key, or while a spawned `git` child copies it), so every env-mutating test
/// in this crate must serialise on the same mutex, not a module-local one.
// trace:BUG-1666 | ai:claude
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
// trace:TASK-1532 | ai:agy
#[cfg(test)]
pub(crate) mod test_env;
// trace:BUG-2573 | ai:codex
#[cfg(test)]
mod test_umask;
// trace:BUG-2191 | ai:claude — fixture git without detached auto-maintenance.
#[cfg(test)]
pub(crate) mod test_git;

// Re-export commonly used types
pub use ai::{
    AiClient, AiMode, BackgroundEvaluator, DraftSpecResponse, EvaluationResponse, EvaluationResult,
    EvaluatorConfig, EvaluatorStatus, IssueReport, StoredAiEvaluation, SuggestedImprovement,
};
pub use alias::AliasRegistry;
pub use block_allocation::{BlockAllocationConfig, BlockAllocationTypeConfig};
#[cfg(feature = "postgres")]
pub use db::PostgresBackend;
#[cfg(feature = "native")]
pub use db::{
    cache_lock_info_path, cache_sidecar_path, classify_lock_owner, compute_blocked,
    compute_degrees, create_backend, edge_weight, export_to_json, import_from_json, local_boot_id,
    local_pid_ns, migrate_sqlite_to_yaml, migrate_yaml_to_sqlite, observe_cache_lock,
    observe_lock_info_file, open_or_create, read_cache_lock_info, reclaim_dead_lock_info,
    shared_cache_path, sort_summaries_natural_id, stray_cache_lock_info_path, ArchiveFilter,
    BulkAtomicReport, Cache, CacheLockInfo, CacheLockObservation, CachedGitBackend, DeferFilter,
    Degrees, GitBackend, ListFilter, LockInfoReclaim, LockOwnerState, RequirementSummary,
    SortOrder, SqliteBackend, StoreConflictError, YamlBackend,
};
#[cfg(all(feature = "native", feature = "postgres"))]
pub use db::{migrate_from_postgres, migrate_to_postgres};
pub use db::{BackendType, DatabaseBackend, DatabaseConfig, UpdateResult, VersionConflict};
pub use dispenser::{Dispenser, DispenserState, IdMode, MemoryDispenser};
#[cfg(feature = "native")]
pub use dispenser::{FileDispenser, SqliteDispenser};
pub use fs_atomic::{
    read_atomic, write_atomic, write_atomic_mode, write_atomic_mode_owner, write_config_atomic,
    OWNER_WRITABLE_MODE,
};
pub use import::{
    create_backup, execute_import, validate_import_content, validate_import_file, ImportConfig,
    ImportIssue, ImportIssueType, ImportMergeMode, ImportSummary, ImportValidation,
    IssueResolution, RawImportStore,
};
#[cfg(feature = "github")]
pub use integrations::github::{
    ClientError as GitHubClientError, ConfigError as GitHubConfigError,
    CreateIssueRequest as GitHubCreateIssueRequest, GitHubClient, GitHubConfig, GitHubIssue,
    GitHubLabel, GitHubRepo, GitHubUser, IssueFilter as GitHubIssueFilter,
    LabelConfig as GitHubLabelConfig, UpdateIssueRequest as GitHubUpdateIssueRequest,
};
#[cfg(feature = "gitlab")]
pub use integrations::gitlab::{
    ClientError as GitLabClientError, ConfigError as GitLabConfigError, ConflictStrategy,
    CreateIssueRequest, CreateNoteRequest, FieldSyncDirection, FieldSyncRules, GitLabClient,
    GitLabConfig, GitLabIssue, GitLabLabel, GitLabMilestone, GitLabProject, GitLabUser,
    IssueFilter, IssueState, LabelConfig, PollingConfig, SyncConfig, SyncMode, UpdateIssueRequest,
};
#[cfg(feature = "jira")]
pub use integrations::jira::{
    text_to_adf, ClientError as JiraClientError, ConfigError as JiraConfigError,
    CreateIssueFields as JiraCreateIssueFields, CreateIssueRequest as JiraCreateIssueRequest,
    FieldMapping as JiraFieldMapping, IssueTypeRef as JiraIssueTypeRef, JiraClient, JiraConfig,
    JiraIssue, JiraProject, JiraSearchResults, PriorityRef as JiraPriorityRef,
    ProjectRef as JiraProjectRef,
};
pub use meta::{
    get_lane_protocol, get_prompt_template, get_type_protocol, needs_meta_seeding,
    resolve_protocol, seed_meta_requirements, seed_missing_type_protocols, ResolvedProtocol,
    TypeProtocol, DEFAULT_DUPLICATES_PROMPT, DEFAULT_EVALUATION_PROMPT,
    DEFAULT_GENERATE_CHILDREN_PROMPT, DEFAULT_IMPROVE_PROMPT, DEFAULT_RELATIONSHIPS_PROMPT,
    PROTOCOL_PICKUP_LINE_CAP,
};
pub use models::{
    default_reaction_definitions,
    default_type_definitions,
    // Status-transition rules (STORY-332)
    forbidden_attention_transition,
    // AI prompt configuration types
    AiActionPromptConfig,
    AiPromptConfig,
    AiTypePromptConfig,
    // Traceability types
    ArtifactType,
    // Punt / attention types (STORY-332)
    AttentionReason,
    // Baseline types
    Baseline,
    BaselineComparison,
    BaselineRequirementDiff,
    Cardinality,
    Comment,
    // Comment reaction types
    CommentReaction,
    ConfidenceLevel,
    CustomFieldDefinition,
    // Custom type definition types
    CustomFieldType,
    CustomTypeDefinition,
    // Async decision-inbox types (STORY-522)
    DecisionChoice,
    DecisionRequest,
    // Execution-mode dispatch (STORY-776)
    ExecutionMode,
    FailureReason,
    FeatureDefinition,
    FieldChange,
    // Filing provenance (CR-8)
    FilingProvenance,
    // GitLab integration types
    GitLabIssueLink,
    GitLabLinkType,
    GitLabSyncState,
    HistoryEntry,
    IdConfigValidation,
    IdConfiguration,
    // New ID system types
    IdFormat,
    ImplementationInfo,
    // Interface-change capture for the operator digest (STORY-542)
    InterfaceChanges,
    LinkOrigin,
    MetaSubtype,
    NumberingStrategy,
    // Multi-repo origin dimension (ADR-12)
    Origin,
    ParkBinding,
    // Durable processing-record audit trail (STORY-582)
    ProcessingRecord,
    PuntCategory,
    // Queue types
    QueueEntry,
    ReactionDefinition,
    Relationship,
    // Relationship definition types
    RelationshipDefinition,
    RelationshipType,
    RelationshipValidation,
    Requirement,
    RequirementPriority,
    RequirementSnapshot,
    RequirementStatus,
    // Lightweight web-DTO projection (BUG-571)
    RequirementSummaryDto,
    RequirementType,
    RequirementTypeDefinition,
    RequirementsStore,
    // AI-generated WHY-comprehension cached on a spec (STORY-631)
    SpecIntent,
    SyncStatus,
    // Team type
    Team,
    TraceLink,
    // URL link types
    UrlLink,
    UrlOpenMode,
    User,
    META_PREFIX_FEATURE,
    META_PREFIX_TEAM,
    // Meta-type prefixes
    META_PREFIX_USER,
    META_PREFIX_VIEW,
};
pub use node::{
    AgreedCounters, AgreedIdBlock, BlockRegistry, DeploymentMode, IdCounterScope, IdFormatPolicy,
    NodeConfig, NodeRegistry, NodeRegistryEntry, UserRegistry, UserRegistryEntry, WorkspaceConfig,
};
#[cfg(feature = "native")]
pub use project::{
    check_migration_status, determine_requirements_path, resolve_requirements_path_in,
    MigrationCheck, NoProjectFound,
};
#[cfg(feature = "native")]
pub use registry::{get_config_dir, get_registry_path, get_templates_dir, Registry};
#[cfg(feature = "native")]
pub use report::{
    check_scaffold_status, AiIntegrationReport, AiPromptsSection, FileStatus, PromptCustomization,
    ReportFormat, ReportGenerator, ScaffoldStatus, TraceabilityStats, TypePromptCustomization,
};
#[cfg(feature = "native")]
pub use scaffolding::{
    aida_managed_diff_slice, merge_agents_md_aida_block, slot_merge, slots_for_file,
    wrap_with_aida_header, AgentsMdBlockMerge, DiffSlice, FileCategory, ProjectType,
    ScaffoldArtifact, ScaffoldConfig, ScaffoldError, ScaffoldPreview, Scaffolder, SlotChange,
    SlotChangeKind,
};
#[cfg(feature = "native")]
pub use storage::{
    AddResult, ConflictInfo, ConflictResolution, EditLock, FieldConflict, LockFileInfo, SaveResult,
    SessionInfo, Storage, StorageError,
};
#[cfg(feature = "native")]
pub use templates::{
    get_embedded_templates, get_template_categories, get_templates_by_category, TemplateInfo,
    TemplateLoader, TemplateSource,
};
#[cfg(feature = "native")]
pub use user_prefs::UserPreferences;

/// Observational gate-ledger API; never creates files, locks or caches.
pub mod gate_ledger_read;

// trace:STORY-2704 | ai:codex
pub mod output_format;

// trace:BUG-2597 | ai:codex
pub mod terminal_timestamps;
