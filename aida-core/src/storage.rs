// trace:FR-0153 | ai:claude:high
use anyhow::{Context, Result};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

use crate::file_lock::is_lock_contended;
use crate::models::{Requirement, RequirementsStore};

/// Error type for storage operations
#[derive(Debug)]
pub enum StorageError {
    /// File is locked by another process
    FileLocked,
    /// Other IO error
    IoError(std::io::Error),
    /// Parse error
    ParseError(String),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageError::FileLocked => write!(f, "File is locked by another user/process"),
            StorageError::IoError(e) => write!(f, "IO error: {}", e),
            StorageError::ParseError(s) => write!(f, "Parse error: {}", s),
        }
    }
}

impl std::error::Error for StorageError {}

/// Handles saving and loading requirements from disk with file locking
/// for rudimentary multi-user support
pub struct Storage {
    file_path: PathBuf,
    lock_file_path: PathBuf,
    /// Dispenser to attach to any `GitBackend` this `Storage` constructs for
    /// a directory (git-canonical) path. `None` keeps the historical default
    /// (a fresh `GitBackend` with no dispenser, which stamps oplog entries
    /// with node_id "0"). A caller resolving a real node identity — the CLI's
    /// distributed-store dispatch — attaches it via [`Storage::with_dispenser`]
    /// so writes carry the right node id, same as every other write path.
    // trace:TASK-1487 | ai:claude
    dispenser: Option<crate::models::DispenserHandle>,
}

impl Storage {
    /// Creates a new Storage instance
    pub fn new<P: AsRef<Path>>(file_path: P) -> Self {
        let file_path = file_path.as_ref().to_path_buf();
        let lock_file_path = file_path.with_extension("yaml.lock");
        Self {
            file_path,
            lock_file_path,
            dispenser: None,
        }
    }

    /// Attach a dispenser so any `GitBackend` this `Storage` builds internally
    /// (for a directory/git-canonical path) issues ids and stamps oplog
    /// entries under its node id, instead of defaulting to node_id "0".
    // trace:TASK-1487 | ai:claude
    pub fn with_dispenser(mut self, dispenser: crate::models::DispenserHandle) -> Self {
        self.dispenser = Some(dispenser);
        self
    }

    /// The dispenser this `Storage` was built with, if any. Exposed so a
    /// caller that constructs its own `GitBackend` from [`Storage::path`]
    /// (e.g. a bulk-import writer) can attach the same dispenser rather than
    /// defaulting to node_id "0".
    // trace:TASK-1487 | ai:claude
    pub fn dispenser(&self) -> Option<&crate::models::DispenserHandle> {
        self.dispenser.as_ref()
    }

    /// Build a `GitBackend` for `path`, attaching this `Storage`'s dispenser
    /// when one is set. Centralizes the dispenser-attach so every internal
    /// directory-path branch stays in lockstep.
    // trace:TASK-1487 | ai:claude
    fn git_backend_for(&self, path: &Path) -> Result<crate::db::GitBackend> {
        let backend = crate::db::GitBackend::new(path)?;
        Ok(match &self.dispenser {
            Some(d) => backend.with_dispenser(d.clone()),
            None => backend,
        })
    }

    // trace:STORY-1468 | ai:codex
    pub fn check_origin_prompt_support(&self) -> Result<()> {
        if !self.file_path.is_dir() {
            anyhow::bail!("Originating prompt capture requires the git-canonical store; SQLite, PostgreSQL and YAML backends are unsupported");
        }
        #[cfg(unix)]
        crate::transport_policy::refuse_unsupported(&self.file_path)?;
        Ok(())
    }

    pub fn add_with_origin_prompt(
        &self,
        req: Requirement,
        prompt: &crate::origin_prompt::OriginPrompt,
    ) -> Result<Requirement> {
        self.check_origin_prompt_support()?;
        self.git_backend_for(&self.file_path)?
            .add_requirement_with_origin_prompt(req, Some(prompt))
    }

    pub fn read_origin_prompt(
        &self,
        id: Uuid,
    ) -> Result<Option<crate::origin_prompt::OriginPrompt>> {
        if !self.file_path.is_dir() {
            anyhow::bail!("Originating prompt retrieval requires the git-canonical store");
        }
        crate::origin_prompt::OriginPrompt::read(&self.file_path, id)
    }

    /// Returns the path to the storage file
    pub fn path(&self) -> &Path {
        &self.file_path
    }

    /// Returns the path to the lock file
    pub fn lock_file_path(&self) -> &Path {
        &self.lock_file_path
    }

    /// Returns true if the storage file is a SQLite database (based on extension)
    pub fn is_sqlite(&self) -> bool {
        matches!(
            self.file_path.extension().and_then(|e| e.to_str()),
            Some("db") | Some("sqlite") | Some("sqlite3")
        )
    }

    /// Acquire an exclusive lock on the file for writing
    /// Returns the lock file handle which must be held during the operation
    fn acquire_write_lock(&self) -> Result<File> {
        // Create parent directories if needed
        if let Some(parent) = self.lock_file_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.lock_file_path)
            .with_context(|| format!("Failed to create lock file: {:?}", self.lock_file_path))?;

        // Try to acquire exclusive lock with timeout
        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(5);

        loop {
            match lock_file.try_lock_exclusive() {
                Ok(()) => return Ok(lock_file),
                Err(e) if is_lock_contended(&e) => {
                    if start.elapsed() > timeout {
                        anyhow::bail!(
                            "Timeout waiting for file lock - another user may be editing: {:?}",
                            self.file_path
                        );
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("Failed to acquire lock on {:?}", self.lock_file_path)
                    })
                }
            }
        }
    }

    /// Acquire a shared lock on the file for reading
    fn acquire_read_lock(&self) -> Result<Option<File>> {
        if !self.lock_file_path.exists() {
            return Ok(None);
        }

        let lock_file = OpenOptions::new()
            .read(true)
            .open(&self.lock_file_path)
            .with_context(|| format!("Failed to open lock file: {:?}", self.lock_file_path))?;

        // Try to acquire shared lock with timeout
        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(5);

        loop {
            // Use fs2's try_lock_shared explicitly to avoid conflict with std::fs::File method
            match fs2::FileExt::try_lock_shared(&lock_file) {
                Ok(()) => return Ok(Some(lock_file)),
                Err(e) if is_lock_contended(&e) => {
                    if start.elapsed() > timeout {
                        anyhow::bail!(
                            "Timeout waiting for file lock - another user may be editing: {:?}",
                            self.file_path
                        );
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("Failed to acquire lock on {:?}", self.lock_file_path)
                    })
                }
            }
        }
    }

    /// Loads requirements from file with file locking
    /// Automatically detects file type from extension (.db/.sqlite for SQLite, otherwise YAML)
    pub fn load_for_read(&self) -> Result<RequirementsStore> {
        let is_sqlite = matches!(
            self.file_path.extension().and_then(|e| e.to_str()),
            Some("db") | Some("sqlite") | Some("sqlite3")
        );
        if is_sqlite {
            return self.load_sqlite();
        }
        if self.file_path.is_dir() {
            use crate::db::DatabaseBackend;
            let backend = self.git_backend_for(&self.file_path)?;
            return backend.load_for_read();
        }
        // fallback to standard load (YAML)
        self.load()
    }

    pub fn load(&self) -> Result<RequirementsStore> {
        #[cfg(unix)]
        if !self.file_path.is_dir() {
            crate::transport_policy::refuse_unsupported(&self.file_path)?;
        }
        // Check if this is a SQLite database by extension
        let is_sqlite = matches!(
            self.file_path.extension().and_then(|e| e.to_str()),
            Some("db") | Some("sqlite") | Some("sqlite3")
        );

        if is_sqlite {
            // Use SQLite backend for .db files
            return self.load_sqlite();
        }

        // Directory paths → git-canonical store (EPIC-1-001).
        // Lets the Storage façade work transparently for `aida queue` and
        // any other handler that takes a Storage but the storage path is
        // pointing at .aida-store/.
        if self.file_path.is_dir() {
            use crate::db::DatabaseBackend;
            let backend = self.git_backend_for(&self.file_path)?;
            return backend.load();
        }

        // Create the file if it doesn't exist
        if !self.file_path.exists() {
            let parent = self
                .file_path
                .parent()
                .context("Failed to get parent directory")?;
            fs::create_dir_all(parent)?;
            let default_store = RequirementsStore::new();
            self.save(&default_store)?;
            return Ok(default_store);
        }

        // Acquire shared lock for reading
        let _lock = self.acquire_read_lock()?;

        // Open and read the file
        let file = File::open(&self.file_path)
            .with_context(|| format!("Failed to open file: {:?}", self.file_path))?;
        let reader = BufReader::new(file);

        // Parse the YAML content
        let mut store: crate::models::RequirementsStore = serde_yaml::from_reader(reader)
            .map_err(|e| {
                eprintln!("YAML parse error details: {}", e);
                e
            })
            .with_context(|| format!("Failed to parse YAML from {:?}", self.file_path))?;

        // Migrate existing features to numbered format if needed
        store.migrate_features();

        // Assign SPEC-IDs to requirements that don't have them
        let had_missing_spec_ids = store.requirements.iter().any(|r| r.spec_id.is_none());
        store.assign_spec_ids();

        // Migrate existing users to have $USER-XXX spec_ids
        let had_missing_user_spec_ids = store.users.iter().any(|u| u.spec_id.is_none());
        store.migrate_users_to_spec_ids();

        // Add any missing built-in type definitions
        let had_missing_types = store.migrate_type_definitions();

        // Add any missing built-in types to id_config.requirement_types
        // trace:FR-0309 | ai:claude:high
        let had_missing_id_config_types = store.migrate_id_config_types();

        // Repair any duplicate SPEC-IDs (auto-fix corruption)
        let repaired_duplicates = store.repair_duplicate_spec_ids();

        // Drop read lock before acquiring write lock for migration save
        drop(_lock);

        // Save back if we assigned any SPEC-IDs, added missing types, or repaired duplicates
        if had_missing_spec_ids
            || had_missing_user_spec_ids
            || had_missing_types
            || had_missing_id_config_types
            || repaired_duplicates > 0
        {
            // A read's migration is nobody's write: no write events.
            // trace:STORY-1674 | ai:claude
            self.save_unstamped(&store)?;
        }

        // Validate SPEC-ID uniqueness (should pass after repair, but let's be safe)
        store.validate_unique_spec_ids()?;

        Ok(store)
    }

    /// Loads requirements from a SQLite database file
    fn load_sqlite(&self) -> Result<RequirementsStore> {
        use crate::db::{DatabaseBackend, SqliteBackend};

        let backend = SqliteBackend::new(&self.file_path)?;
        let mut store = backend.load()?;

        // Run migrations just like YAML loading
        store.migrate_features();
        let had_missing_spec_ids = store.requirements.iter().any(|r| r.spec_id.is_none());
        store.assign_spec_ids();
        let had_missing_user_spec_ids = store.users.iter().any(|u| u.spec_id.is_none());
        store.migrate_users_to_spec_ids();
        let had_missing_types = store.migrate_type_definitions();
        // trace:FR-0309 | ai:claude:high
        let had_missing_id_config_types = store.migrate_id_config_types();
        let repaired_duplicates = store.repair_duplicate_spec_ids();

        // Save back if we made any changes
        if had_missing_spec_ids
            || had_missing_user_spec_ids
            || had_missing_types
            || had_missing_id_config_types
            || repaired_duplicates > 0
        {
            // A read's migration is nobody's write: no write events.
            // trace:STORY-1674 | ai:claude
            backend.save_with_origin(&store, crate::provenance::SaveOrigin::Unstamped)?;
        }

        store.validate_unique_spec_ids()?;
        Ok(store)
    }

    /// Saves requirements to file with file locking
    /// Automatically detects file type from extension (.db/.sqlite for SQLite, otherwise YAML)
    pub fn save(&self, store: &RequirementsStore) -> Result<()> {
        self.save_with_origin(store, crate::provenance::SaveOrigin::Write)
    }

    /// Transfer historical context without retro-attributing unknown events.
    // trace:STORY-1674 | ai:codex
    pub fn save_imported(&self, store: &RequirementsStore) -> Result<()> {
        self.save_with_origin(store, crate::provenance::SaveOrigin::Import)
    }

    /// Save exactly as given, with no provenance stamping: for a load-time
    /// migration (no one wrote anything) or a derived copy such as the cache.
    /// Legacy file stores only.
    // trace:STORY-1674 | ai:claude
    pub fn save_unstamped(&self, store: &RequirementsStore) -> Result<()> {
        self.save_with_origin(store, crate::provenance::SaveOrigin::Unstamped)
    }

    fn save_with_origin(
        &self,
        store: &RequirementsStore,
        origin: crate::provenance::SaveOrigin,
    ) -> Result<()> {
        use crate::provenance::SaveOrigin;
        #[cfg(unix)]
        if !self.file_path.is_dir() {
            crate::transport_policy::refuse_unsupported(&self.file_path)?;
        }
        // Check if this is a SQLite database by extension
        let is_sqlite = matches!(
            self.file_path.extension().and_then(|e| e.to_str()),
            Some("db") | Some("sqlite") | Some("sqlite3")
        );

        if is_sqlite {
            use crate::db::{DatabaseBackend, SqliteBackend};
            let backend = SqliteBackend::new(&self.file_path)?;
            return backend.save_with_origin(store, origin);
        }

        // Directory paths → git-canonical store (EPIC-1-001). Symmetric with
        // `load()` and `update_atomically()`. Without this, an MCP server
        // handed a `Storage::new(.aida-store/)` would silently overwrite the
        // directory entry as a YAML file (or fail), and the canonical store
        // would never receive the write.
        // trace:BUG-310 | ai:claude
        if self.file_path.is_dir() {
            use crate::db::DatabaseBackend;
            let backend = self.git_backend_for(&self.file_path)?;
            return match origin {
                SaveOrigin::Write => backend.save(store),
                SaveOrigin::Import => backend.save_imported(store),
                // trace:STORY-1674 | ai:claude
                SaveOrigin::Unstamped => {
                    anyhow::bail!("an unstamped save is only for legacy file stores")
                }
            };
        }

        // Create parent directories if they don't exist
        if let Some(parent) = self.file_path.parent() {
            fs::create_dir_all(parent)?;
        }

        // Acquire exclusive lock for writing
        let mut lock_file = self.acquire_write_lock()?;

        // Write lock holder info (optional, for debugging)
        let _ = writeln!(
            lock_file,
            "Locked by PID {} at {}",
            std::process::id(),
            chrono::Utc::now().to_rfc3339()
        );

        // Serialize and write to file
        // trace:STORY-1674 | ai:codex — snapshot under the existing write lock.
        let disk: RequirementsStore = if self.file_path.exists() {
            let text = fs::read_to_string(&self.file_path)?;
            if text.trim().is_empty() {
                RequirementsStore::new()
            } else {
                serde_yaml::from_str(&text)?
            }
        } else {
            RequirementsStore::new()
        };
        let mut stamped = store.clone();
        crate::provenance::stamp_store_for(origin, &mut stamped, &disk.requirements)?;
        let yaml = serde_yaml::to_string(&stamped)?;
        fs::write(&self.file_path, yaml)?;

        // Lock is automatically released when lock_file is dropped
        Ok(())
    }

    /// Save a mutation with an explicit audit subject when the canonical store
    /// is git-backed. Non-git stores retain their normal save semantics.
    // trace:BUG-1252 | ai:codex
    pub fn save_with_commit_subject(
        &self,
        store: &RequirementsStore,
        commit_subject: &str,
    ) -> Result<()> {
        if self.file_path.is_dir() {
            let backend = self.git_backend_for(&self.file_path)?;
            backend.bulk_update(&store.requirements, commit_subject)?;
            return Ok(());
        }
        self.save(store)
    }

    /// Perform an atomic update operation with proper locking
    /// This reloads the file, applies changes, and saves atomically
    pub fn update_atomically<F>(&self, update_fn: F) -> Result<RequirementsStore>
    where
        F: FnOnce(&mut RequirementsStore),
    {
        // Check if this is a SQLite database by extension
        let is_sqlite = matches!(
            self.file_path.extension().and_then(|e| e.to_str()),
            Some("db") | Some("sqlite") | Some("sqlite3")
        );

        // For SQLite, use the existing load/save methods which handle SQLite properly
        if is_sqlite {
            let mut store = self.load()?;
            update_fn(&mut store);
            self.save(&store)?;
            return self.load();
        }

        // Directory paths → git-canonical store (EPIC-1-001). Same pattern
        // as Storage::load() — delegate to GitBackend so any handler that
        // takes a Storage façade can mutate the canonical store.
        // trace:EPIC-1-001 | ai:claude
        //
        // BUG-1612: not load + whole-store save. `GitBackend::update_atomically`
        // runs the closure under the store write lock and writes only the specs
        // it changed, added or removed, so a spec another writer added is never
        // deleted and a concurrent edit is never silently reverted.
        // trace:BUG-1612 | ai:claude
        if self.file_path.is_dir() {
            use crate::db::DatabaseBackend;
            let backend = self.git_backend_for(&self.file_path)?;
            return backend.update_atomically(update_fn);
        }

        // YAML path: Acquire exclusive lock
        let mut lock_file = self.acquire_write_lock()?;

        // Write lock holder info
        let _ = writeln!(
            lock_file,
            "Locked by PID {} at {}",
            std::process::id(),
            chrono::Utc::now().to_rfc3339()
        );

        // Load latest version from disk (YAML)
        let file = File::open(&self.file_path)
            .with_context(|| format!("Failed to open file: {:?}", self.file_path))?;
        let reader = BufReader::new(file);
        let mut store: RequirementsStore = serde_yaml::from_reader(reader)
            .with_context(|| format!("Failed to parse YAML from {:?}", self.file_path))?;

        let disk = store.requirements.clone();
        // Apply the update
        update_fn(&mut store);
        crate::provenance::stamp_store_write(&mut store, &disk)?;

        // Save back
        let yaml = serde_yaml::to_string(&store)?;
        fs::write(&self.file_path, yaml)?;

        // Lock is released when lock_file is dropped
        Ok(store)
    }

    /// Atomically update ONE requirement (see
    /// [`DatabaseBackend::update_spec_atomically`]). On a git-canonical
    /// directory store this is a per-spec compare-and-swap under the store
    /// write lock that reads and writes only `target`'s object; YAML and
    /// SQLite stores go through their locked whole-file update. Returns the
    /// updated requirement, or `None` when it no longer exists.
    ///
    /// [`DatabaseBackend::update_spec_atomically`]: crate::db::DatabaseBackend::update_spec_atomically
    // trace:BUG-1612 | ai:claude
    pub fn update_spec_atomically<F>(
        &self,
        target: &crate::models::Requirement,
        update_fn: F,
    ) -> Result<Option<crate::models::Requirement>>
    where
        F: FnOnce(&mut crate::models::Requirement),
    {
        if self.file_path.is_dir() {
            let backend = self.git_backend_for(&self.file_path)?;
            return backend.update_spec_atomically(target, update_fn);
        }
        let mut updated = None;
        self.update_atomically(|store| {
            if let Some(r) = store.requirements.iter_mut().find(|r| r.id == target.id) {
                update_fn(r);
                updated = Some(r.clone());
            }
        })?;
        Ok(updated)
    }

    // --- GitLab Sync State Methods (STORY-0325) ---

    /// Save a GitLab sync state record
    /// trace:STORY-0325 | ai:claude
    pub fn save_sync_state(&self, state: &crate::models::GitLabSyncState) -> Result<()> {
        if !self.is_sqlite() {
            anyhow::bail!("GitLab sync state is only supported for SQLite databases");
        }

        use crate::db::SqliteBackend;
        let backend = SqliteBackend::new(&self.file_path)?;
        backend.save_sync_state(state)
    }

    /// Load a GitLab sync state by requirement ID and issue IID
    /// trace:STORY-0325 | ai:claude
    pub fn load_sync_state(
        &self,
        requirement_id: uuid::Uuid,
        issue_iid: u64,
    ) -> Result<Option<crate::models::GitLabSyncState>> {
        if !self.is_sqlite() {
            anyhow::bail!("GitLab sync state is only supported for SQLite databases");
        }

        use crate::db::SqliteBackend;
        let backend = SqliteBackend::new(&self.file_path)?;
        backend.load_sync_state(requirement_id, issue_iid)
    }

    /// Load all GitLab sync states for a requirement
    /// trace:STORY-0325 | ai:claude
    pub fn load_sync_states_for_requirement(
        &self,
        requirement_id: uuid::Uuid,
    ) -> Result<Vec<crate::models::GitLabSyncState>> {
        if !self.is_sqlite() {
            anyhow::bail!("GitLab sync state is only supported for SQLite databases");
        }

        use crate::db::SqliteBackend;
        let backend = SqliteBackend::new(&self.file_path)?;
        backend.load_sync_states_for_requirement(requirement_id)
    }

    /// Load all GitLab sync states
    /// trace:STORY-0325 | ai:claude
    pub fn load_all_sync_states(&self) -> Result<Vec<crate::models::GitLabSyncState>> {
        if !self.is_sqlite() {
            anyhow::bail!("GitLab sync state is only supported for SQLite databases");
        }

        use crate::db::SqliteBackend;
        let backend = SqliteBackend::new(&self.file_path)?;
        backend.load_all_sync_states()
    }

    /// Load GitLab sync states by status
    /// trace:STORY-0325 | ai:claude
    pub fn load_sync_states_by_status(
        &self,
        status: crate::models::SyncStatus,
    ) -> Result<Vec<crate::models::GitLabSyncState>> {
        if !self.is_sqlite() {
            anyhow::bail!("GitLab sync state is only supported for SQLite databases");
        }

        use crate::db::SqliteBackend;
        let backend = SqliteBackend::new(&self.file_path)?;
        backend.load_sync_states_by_status(status)
    }

    /// Delete a GitLab sync state
    /// trace:STORY-0325 | ai:claude
    pub fn delete_sync_state(&self, requirement_id: uuid::Uuid, issue_iid: u64) -> Result<bool> {
        if !self.is_sqlite() {
            anyhow::bail!("GitLab sync state is only supported for SQLite databases");
        }

        use crate::db::SqliteBackend;
        let backend = SqliteBackend::new(&self.file_path)?;
        backend.delete_sync_state(requirement_id, issue_iid)
    }

    // =========================================================================
    // Queue Operations (STORY-0366)
    // =========================================================================
    // trace:STORY-0366 | ai:claude

    /// Whether this is a git store owned by a clone with an enabled WORK
    /// transport profile. Such a store files new requirements only through
    /// [`Self::add_prepared`].
    // trace:STORY-1742 | ai:claude
    #[cfg(unix)]
    pub fn work_enrolled(&self) -> Result<bool> {
        Ok(self.file_path.is_dir() && crate::transport_policy::enrolled(&self.file_path)?)
    }

    /// File one new requirement through the git backend's prepared add, which
    /// allocates its identifier inside the admitted write. A caller-side
    /// allocation followed by a whole-store save is refused in WORK mode.
    // trace:STORY-1742 | ai:claude
    #[cfg(unix)]
    pub fn add_prepared(&self, req: Requirement) -> Result<Requirement> {
        use crate::db::DatabaseBackend;
        self.git_backend_for(&self.file_path)?.add_requirement(req)
    }

    /// Pick the right backend for queue operations: SQLite for .db paths,
    /// GitBackend for directory paths. Returns an error for YAML files (no
    /// queue support there). Per EPIC-1-001 the canonical path is git.
    fn queue_backend(&self) -> Result<Box<dyn crate::db::DatabaseBackend>> {
        if self.is_sqlite() {
            return Ok(Box::new(crate::db::SqliteBackend::new(&self.file_path)?));
        }
        if self.file_path.is_dir() {
            return Ok(Box::new(self.git_backend_for(&self.file_path)?));
        }
        anyhow::bail!(
            "Queue is only supported for SQLite or git-canonical (directory) backends — \
             got {:?}",
            self.file_path
        )
    }

    /// Resolve a queued requirement by stable UUID through the targeted
    /// backend lookup. Git-canonical projects use the cache-backed resolver,
    /// which maps UUID to the embedded spec id before locating the YAML and
    /// retains an authoritative full-scan fallback for legacy aliases.
    // trace:BUG-1264 | ai:codex
    pub fn resolve_queued_requirement(
        &self,
        requirement_id: &uuid::Uuid,
    ) -> Result<Option<crate::models::Requirement>> {
        use crate::db::DatabaseBackend;

        if self.is_sqlite() {
            return crate::db::SqliteBackend::new(&self.file_path)?.get_requirement(requirement_id);
        }
        if self.file_path.is_dir() {
            let cache_path = crate::db::CachedGitBackend::default_cache_path(&self.file_path);
            return crate::db::CachedGitBackend::open(&self.file_path, &cache_path)?
                .get_requirement(requirement_id);
        }
        anyhow::bail!(
            "queued requirement resolution requires SQLite or git-canonical storage — got {:?}",
            self.file_path
        )
    }

    /// List queue entries for a user
    pub fn queue_list(
        &self,
        user_id: &str,
        include_completed: bool,
    ) -> Result<Vec<crate::models::QueueEntry>> {
        self.queue_backend()?.queue_list(user_id, include_completed)
    }

    /// List every user id with a persisted queue (read-only). Powers the
    /// fleet-wide `aida queue list --all-users` aggregate view.
    // trace:STORY-672
    pub fn queue_users(&self) -> Result<Vec<String>> {
        self.queue_backend()?.queue_users()
    }

    /// Find a requirement's routing row in each queue using one backend.
    // trace:STORY-2690 | ai:codex
    pub fn queue_entries_for_requirement(
        &self,
        requirement_id: &uuid::Uuid,
    ) -> Result<Vec<(String, crate::models::QueueEntry)>> {
        let backend = self.queue_backend()?;
        let mut matches = Vec::new();
        for user in backend.queue_users()? {
            if let Some(entry) = backend
                .queue_list(&user, true)?
                .into_iter()
                .find(|entry| entry.requirement_id == *requirement_id)
            {
                matches.push((user, entry));
            }
        }
        Ok(matches)
    }

    /// Transform existing matching notes under the writer lock. Returns the number matched.
    // trace:TASK-3155 | ai:codex
    pub fn queue_update_notes(
        &self,
        requirement_ids: &std::collections::HashSet<uuid::Uuid>,
        update: &dyn Fn(Option<&str>) -> String,
    ) -> Result<usize> {
        self.queue_backend()?
            .queue_update_notes(requirement_ids, update)
    }

    /// Add an entry to a user's queue
    pub fn queue_add(&self, entry: crate::models::QueueEntry) -> Result<()> {
        self.queue_backend()?.queue_add(entry)
    }

    // trace:TASK-4395 | ai:codex
    pub fn advisor_stamped_implementer_queue(&self) -> Result<Vec<crate::models::QueueEntry>> {
        if self.is_sqlite() || !self.file_path.is_dir() {
            return Ok(Vec::new());
        }
        self.git_backend_for(&self.file_path)?
            .advisor_stamped_implementer_queue()
    }

    /// Remove an entry from a user's queue
    pub fn queue_remove(&self, user_id: &str, requirement_id: &uuid::Uuid) -> Result<()> {
        self.queue_backend()?.queue_remove(user_id, requirement_id)
    }

    /// Remove an entry from a user's queue, optionally scoped to a single
    /// routing role. `role == None` is role-blind (same as `queue_remove`);
    /// `role == Some(r)` removes only the entry whose `for_role` matches `r`.
    /// trace:BUG-529 | ai:claude
    pub fn queue_remove_for_role(
        &self,
        user_id: &str,
        requirement_id: &uuid::Uuid,
        role: Option<&str>,
    ) -> Result<()> {
        self.queue_backend()?
            .queue_remove_for_role(user_id, requirement_id, role)
    }

    /// Reorder queue entries
    pub fn queue_reorder(&self, user_id: &str, items: &[(uuid::Uuid, i64)]) -> Result<()> {
        self.queue_backend()?.queue_reorder(user_id, items)
    }

    /// Clear queue entries
    pub fn queue_clear(&self, user_id: &str, completed_only: bool) -> Result<()> {
        self.queue_backend()?.queue_clear(user_id, completed_only)
    }

    /// Bulk-remove the given requirement ids from a user's queue in one
    /// write + commit; returns the removed entries. Powers queue-GC.
    // trace:TASK-1052 | ai:claude
    pub fn queue_remove_many(
        &self,
        user_id: &str,
        ids: &[uuid::Uuid],
    ) -> Result<Vec<crate::models::QueueEntry>> {
        self.queue_backend()?.queue_remove_many(user_id, ids)
    }

    /// [`Self::queue_remove_many`] with the caller's "still dead?" predicate
    /// re-run under the store write lock, immediately before the removal, so a
    /// spec reopened after the sweep selected its entry keeps that entry.
    // trace:BUG-1671 | ai:claude
    pub fn queue_remove_many_if(
        &self,
        user_id: &str,
        ids: &[uuid::Uuid],
        still_dead: &dyn Fn(&uuid::Uuid) -> bool,
    ) -> Result<Vec<crate::models::QueueEntry>> {
        self.queue_backend()?
            .queue_remove_many_if(user_id, ids, still_dead)
    }

    /// [`Self::queue_remove_for_role`] with the same in-lock re-check as
    /// [`Self::queue_remove_many_if`]. Returns whether the entry was removed.
    // trace:BUG-1671 | ai:claude
    pub fn queue_remove_for_role_if(
        &self,
        user_id: &str,
        requirement_id: &uuid::Uuid,
        role: Option<&str>,
        still_dead: &dyn Fn(&uuid::Uuid) -> bool,
    ) -> Result<bool> {
        self.queue_backend()?
            .queue_remove_for_role_if(user_id, requirement_id, role, still_dead)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_store() -> RequirementsStore {
        let mut store = RequirementsStore::new();
        store.name = "test".to_string();
        store
    }

    fn create_test_requirement(title: &str) -> Requirement {
        Requirement::new(title.to_string(), format!("Description for {}", title))
    }

    // A read's load-time migration (here: assigning a missing SPEC-ID) saves
    // the file back, but records no write event and no filing provenance.
    // trace:STORY-1674 | ai:claude
    #[test]
    fn story1674_yaml_load_migration_is_unstamped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requirements.yaml");
        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(create_test_requirement("no spec id"));
        std::fs::write(&path, serde_yaml::to_string(&store).unwrap()).unwrap();
        let loaded = Storage::new(&path).load().unwrap();
        assert!(
            loaded.requirements[0].spec_id.is_some(),
            "the migration ran"
        );
        let on_disk: RequirementsStore =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(on_disk.requirements[0].spec_id.is_some(), "and was saved");
        assert!(on_disk.requirements[0].history.is_empty());
        assert!(on_disk.requirements[0].filed_at.is_none());
    }

    // trace:STORY-1674 | ai:claude
    #[test]
    fn story1674_sqlite_load_migration_is_unstamped() {
        use crate::db::{DatabaseBackend, SqliteBackend};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archived.db");
        let backend = SqliteBackend::new(&path).unwrap();
        let mut store = RequirementsStore::new();
        store
            .requirements
            .push(create_test_requirement("no spec id"));
        backend
            .save_with_origin(&store, crate::provenance::SaveOrigin::Unstamped)
            .unwrap();
        drop(backend);
        let loaded = Storage::new(&path).load().unwrap();
        assert!(
            loaded.requirements[0].spec_id.is_some(),
            "the migration ran"
        );
        let persisted = SqliteBackend::new(&path).unwrap().load().unwrap();
        assert!(persisted.requirements[0].spec_id.is_some(), "and was saved");
        assert!(persisted.requirements[0].history.is_empty());
    }

    // trace:STORY-1674 | ai:codex
    #[test]
    fn story1674_yaml_initial_empty_file_and_invalid_nonempty_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requirements.yaml");
        std::fs::write(&path, "  \n\t").unwrap();
        let storage = Storage::new(&path);
        storage.save(&RequirementsStore::new()).unwrap();
        assert!(serde_yaml::from_str::<RequirementsStore>(
            &std::fs::read_to_string(&path).unwrap()
        )
        .is_ok());
        let malformed = "name: leave-me-alone\n";
        std::fs::write(&path, malformed).unwrap();
        assert!(storage.save(&RequirementsStore::new()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
    }

    #[test]
    fn story1674_yaml_writes_stamp_new_context_and_preserve_legacy_rows() {
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_SESSION_ID", "yaml-session"),
            ("AIDA_HARNESS_VERSION", "yaml-harness"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.yaml");
        let storage = Storage::new(&path);
        let mut store = RequirementsStore::new();
        let mut old = Requirement::new("old".into(), "body".into());
        old.spec_id = Some("TASK-1".into());
        old.history.push(crate::models::HistoryEntry::new(
            "old author".into(),
            Vec::new(),
        ));
        store.requirements.push(old.clone());
        std::fs::write(&path, serde_yaml::to_string(&store).unwrap()).unwrap();
        let mut new = Requirement::new("new".into(), "body".into());
        new.spec_id = Some("TASK-2".into());
        store.requirements.push(new);
        store.requirements[0].title = "edited".into();
        storage.save(&store).unwrap();
        let persisted: RequirementsStore =
            serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(persisted.requirements[0].filed_at.is_none());
        assert!(persisted.requirements[0].history[0].session_id.is_none());
        assert_eq!(
            persisted.requirements[0].history[1]
                .harness_version
                .as_deref(),
            Some("yaml-harness")
        );
        assert_eq!(
            persisted.requirements[1]
                .filed_at
                .as_ref()
                .unwrap()
                .session
                .as_deref(),
            Some("yaml-session")
        );
        // Repeat a pre-stamp full save: no duplicated write event.
        let before = std::fs::read_to_string(&path).unwrap();
        storage.save(&store).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let result = storage
            .update_atomically(|s| s.requirements[0].title = "atomic".into())
            .unwrap();
        assert_eq!(
            result.requirements[0]
                .history
                .last()
                .unwrap()
                .session_id
                .as_deref(),
            Some("yaml-session")
        );
    }

    #[test]
    fn test_save_and_load() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.yaml");
        let storage = Storage::new(&file_path);

        let mut store = create_test_store();
        store.requirements.push(create_test_requirement("Test Req"));

        // Save
        storage.save(&store).unwrap();

        // Load
        let loaded = storage.load().unwrap();
        assert_eq!(loaded.requirements.len(), 1);
        assert_eq!(loaded.requirements[0].title, "Test Req");
    }

    // trace:BUG-310 | ai:claude
    //
    // Regression: pointing Storage at a git-canonical store directory must
    // round-trip writes through GitBackend so that a *different* GitBackend
    // (e.g. the CLI's CachedGitBackend) sees the new requirement on the next
    // load. Before BUG-310 was fixed, `Storage::save` ignored the directory
    // case and wrote a YAML file at the directory path, which either failed
    // or corrupted the store — so MCP-served writes never reached the
    // canonical store the CLI reads.
    #[test]
    fn storage_save_on_directory_writes_through_git_backend() {
        use crate::db::DatabaseBackend;
        let temp_dir = TempDir::new().unwrap();
        let store_dir = temp_dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();

        // Seed the directory as a real GitBackend (sets up `objects/`).
        let backend = crate::allocation_authority::home_fixture_backend(&store_dir).unwrap();
        backend.save(&create_test_store()).unwrap();

        // Use the Storage façade — the same surface the MCP server uses.
        let storage = Storage::new(&store_dir);
        let mut store = storage.load().unwrap();
        let mut req = create_test_requirement("MCP-written req");
        req.spec_id = Some("SPEC-001".to_string());
        store.requirements.push(req);
        storage.save(&store).unwrap();

        // A fresh GitBackend (mirroring an independent CLI invocation) must
        // see the requirement that Storage wrote.
        let cli_view = crate::allocation_authority::home_fixture_backend(&store_dir).unwrap();
        let loaded = cli_view.load().unwrap();
        assert!(
            loaded
                .requirements
                .iter()
                .any(|r| r.title == "MCP-written req"),
            "GitBackend reload did not see the requirement Storage wrote — \
             Storage::save likely fell through to the YAML path on a directory"
        );
    }

    /// TASK-1487: `Storage::with_dispenser` must reach the `GitBackend` it
    /// builds internally for a directory path, so a caller that attaches a
    /// real node identity (the CLI's distributed-store dispatch) gets it
    /// honored on `save_with_commit_subject`, not silently dropped in favor
    /// of a fresh, dispenser-less `GitBackend::new`.
    ///
    /// Uses `save_with_commit_subject` (→ `GitBackend::bulk_update`) rather
    /// than plain `save()`/`update_atomically()`, which never call
    /// `record_op` at all for a whole-store save — only a per-field update to
    /// an *existing* requirement stages an oplog entry, so this seeds one
    /// first and then changes its title.
    // trace:TASK-1487 | ai:claude
    #[test]
    fn storage_with_dispenser_reaches_the_git_backend_on_save_with_commit_subject() {
        use crate::db::DatabaseBackend;
        use crate::dispenser::{IdMode, MemoryDispenser};
        use crate::models::DispenserHandle;
        use crate::oplog::OpLog;
        use std::sync::Arc;

        let temp_dir = TempDir::new().unwrap();
        let store_dir = temp_dir.path().join("store");
        std::fs::create_dir_all(&store_dir).unwrap();

        // Seed one existing requirement directly through a plain GitBackend.
        let mut req = create_test_requirement("Before");
        req.spec_id = Some("SPEC-001".to_string());
        let mut seed_store = create_test_store();
        seed_store.requirements.push(req.clone());
        crate::allocation_authority::home_fixture_backend(&store_dir)
            .unwrap()
            .save(&seed_store)
            .unwrap();
        // Seed an existing oplog at the unregistered default node id — the
        // realistic starting state `record_op` only ever upgrades away from.
        OpLog::new("0".to_string())
            .save(&store_dir.join("oplog.yaml"))
            .unwrap();

        let dispenser = Arc::new(MemoryDispenser::new(IdMode::Distributed {
            node_id: "9".to_string(),
        }));
        let storage = Storage::new(&store_dir).with_dispenser(DispenserHandle(dispenser));

        req.title = "After".to_string();
        let mut changed_store = seed_store;
        changed_store.requirements = vec![req];
        storage
            .save_with_commit_subject(&changed_store, "test")
            .unwrap();

        let log = OpLog::load(&store_dir.join("oplog.yaml")).unwrap();
        assert_eq!(
            log.node_id, "9",
            "Storage::with_dispenser must be honored by the directory-path \
             GitBackend that Storage::save_with_commit_subject builds internally"
        );
    }
}
