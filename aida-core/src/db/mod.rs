//! Database abstraction layer for AIDA requirements management
//!
//! This module provides a trait-based abstraction for storage backends,
//! allowing the system to use different databases (YAML files, SQLite, the git store)
//! while maintaining a consistent interface.

#[cfg(feature = "native")]
mod cache;
// trace:BUG-1984 | ai:claude
#[cfg(feature = "native")]
mod cache_binding;
#[cfg(feature = "native")]
mod cache_lock;
// trace:TASK-2707 | ai:claude
#[cfg(feature = "native")]
mod cache_location;
#[cfg(feature = "native")]
pub mod cache_refresh;
#[cfg(feature = "native")]
mod cached_git_backend;
#[cfg(feature = "native")]
mod git_backend;
#[cfg(feature = "native")]
mod migration;
// trace:TASK-1527 | ai:claude
#[cfg(feature = "native")]
pub mod refresh_request;
// trace:TASK-1527 | ai:claude
#[cfg(feature = "native")]
pub mod canonical_mutation;
#[cfg(feature = "native")]
pub mod redo;
#[cfg(feature = "native")]
pub mod refresh_worker;
#[cfg(feature = "native")]
mod sqlite_backend;
#[cfg(feature = "native")]
mod store_lock;
mod traits;
#[cfg(feature = "native")]
mod yaml_backend;

#[cfg(feature = "native")]
pub use cache::{
    cache_lock_info_path, compute_blocked, compute_degrees, edge_weight, expected_cache_status,
    fast_fail_cache_enabled, is_cache_corruption_error, is_cache_lock_error,
    prune_quarantined_cache_files, quarantine_cache_files, read_cache_lock_info,
    set_fast_fail_cache, sort_summaries_natural_id, status_divergences, tag_cache_corruption,
    ArchiveFilter, Cache, CacheCorruption, CacheLockInfo, DeferFilter, Degrees, ListFilter,
    RequirementSummary, SortOrder, StatusDivergence, QUARANTINE_KEEP,
};
#[cfg(feature = "native")]
pub use cache_location::{
    aida_dir_of_cache_path, cache_dir_in, ensure_project_cache_dir, migrate_legacy_cache_layout,
    migrated_project_cache_path, project_cache_path, CacheLayoutMigration, CACHE_DIR_NAME,
    CACHE_FILE_NAME, LEGACY_CACHE_ENTRIES, LEGACY_QUARANTINE_PREFIX,
};
#[cfg(feature = "native")]
pub use cache_lock::{
    cache_sidecar_path, classify_lock_owner, local_boot_id, local_pid_ns, observe_cache_lock,
    observe_lock_info_file, reclaim_dead_lock_info, shared_cache_path, stray_cache_lock_info_path,
    CacheLockObservation, LockInfoReclaim, LockOwnerState,
};
#[cfg(feature = "native")]
pub use cached_git_backend::{CacheRebuildOutcome, CachedGitBackend};
#[cfg(feature = "native")]
pub use git_backend::{BulkAtomicReport, GitBackend, StoreConflictError};
// BUG-675: the queue-user case-fold resolver, exposed so the aida-cli statusline
// `queue_depth` path can resolve identity IDENTICALLY to `aida queue list`.
#[cfg(feature = "native")]
pub use git_backend::{read_user_queue, resolve_queue_user};
#[cfg(feature = "native")]
pub use migration::{
    export_to_json, import_from_json, migrate_sqlite_to_yaml, migrate_yaml_to_sqlite,
};
#[cfg(feature = "native")]
pub use sqlite_backend::SqliteBackend;
// trace:TASK-1955 | ai:claude (TASK-2224: the roster primitive takes the lock itself)
#[cfg(feature = "native")]
pub(crate) use store_lock::acquire as acquire_store_write_lock;
// trace:BUG-2840 | ai:claude
#[cfg(all(unix, feature = "native"))]
pub(crate) use store_lock::held_store_write_lock;
// trace:TASK-1717 | ai:claude
#[cfg(feature = "native")]
pub use store_lock::{
    any_store_write_lock_held, hold_store_write, set_store_writer_operation,
    store_write_lock_contended_count, store_write_lock_contended_for, store_write_lock_held,
    store_write_lock_path, with_store_write_lock, with_store_write_lock_bounded, StoreWriteHold,
};
pub use traits::{BackendType, DatabaseBackend, DatabaseConfig, UpdateResult, VersionConflict};
#[cfg(feature = "native")]
pub use yaml_backend::YamlBackend;

#[cfg(feature = "native")]
use anyhow::Result;
#[cfg(feature = "native")]
use std::path::Path;

/// The answer to anyone who still asks for the removed PostgreSQL backend.
/// It never contains the address, which can hold a user and a password.
// trace:TASK-4420 | ai:claude
pub const POSTGRES_REMOVED: &str = "PostgreSQL support was removed from AIDA; v0.17.0 is the \
last release with it. To keep data that is still in a PostgreSQL database, export it once with \
v0.17.0 through a project registry entry that names the database; giving v0.17.0 the address \
with --file does not work for this. The steps are in docs/advanced/storage-modes.md, section \
\"PostgreSQL (removed)\".";

/// True for a `postgres://` or `postgresql://` address (any letter case).
/// Such an address is refused everywhere a store path is read, so it is
/// never taken for a file or a folder name.
// trace:TASK-4420 | ai:claude
pub fn is_postgres_address(path: &str) -> bool {
    let lower = path.trim_start().to_ascii_lowercase();
    lower.starts_with("postgres://") || lower.starts_with("postgresql://")
}

/// Creates a database backend based on the file extension or explicit type
#[cfg(feature = "native")]
pub fn create_backend(
    path: &Path,
    backend_type: Option<BackendType>,
) -> Result<Box<dyn DatabaseBackend>> {
    if is_postgres_address(&path.to_string_lossy()) {
        anyhow::bail!(POSTGRES_REMOVED);
    }

    let bt = backend_type.unwrap_or_else(|| {
        // Check if path is a directory — use git backend
        // This covers both existing stores (with metadata.yaml) and fresh directories
        if path.is_dir() || (path.extension().is_none() && !path.exists()) {
            return BackendType::Git;
        }
        // Infer from file extension
        match path.extension().and_then(|e| e.to_str()) {
            Some("yaml") | Some("yml") => BackendType::Yaml,
            Some("db") | Some("sqlite") | Some("sqlite3") => BackendType::Sqlite,
            _ => BackendType::Yaml, // Default to YAML
        }
    });

    match bt {
        BackendType::Yaml => Ok(Box::new(YamlBackend::new(path))),
        BackendType::Sqlite => Ok(Box::new(SqliteBackend::new(path)?)),
        BackendType::Git => {
            // Git paths get the cache wrapper automatically (EPIC-1-001).
            // Cache lives at the project's .aida/cache-db/cache.db; if probe fails to
            // locate one, falls back to a sibling file next to the store.
            let cache_path = CachedGitBackend::default_cache_path(path);
            Ok(Box::new(CachedGitBackend::open(path, &cache_path)?))
        }
    }
}

/// Opens an existing database or creates a new one
#[cfg(feature = "native")]
pub fn open_or_create(
    path: &Path,
    backend_type: Option<BackendType>,
) -> Result<Box<dyn DatabaseBackend>> {
    create_backend(path, backend_type)
}

// trace:STORY-1675 | ai:codex
#[cfg(all(test, feature = "native"))]
#[path = "tests/hypothesis_tests.rs"]
mod hypothesis_tests;
