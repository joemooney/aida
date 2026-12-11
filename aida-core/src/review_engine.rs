// trace:STORY-3076 | ai:antigravity
//! Clean-room deterministic review preparation, path-scoped playbooks,
//! semantic file batching, file-coverage verification, and snippet-anchored
//! line positioning.
//!
//! This module provides deterministic engineering constraints for AIDA's
//! review pipeline so host reviewer agents operate over complete file
//! inventories, focused domain playbooks, token-bounded batches, and
//! verifiable line spans and observation citations.

use anyhow::Context;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Default token budget per review batch (~12,000 tokens, estimated at 4 bytes/token).
pub const DEFAULT_BATCH_TOKEN_BUDGET: usize = 12_000;

/// Default maximum files placed into a single review batch.
pub const DEFAULT_MAX_FILES_PER_BATCH: usize = 8;

/// Change status of a file in a git diff or workspace inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
    Scanned,
}

impl FileChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Untracked => "untracked",
            Self::Scanned => "scanned",
        }
    }
}

/// Lossless, injective text form of a raw git path: printable UTF-8 is kept,
/// `\` becomes `\\` and each control or invalid UTF-8 byte becomes `\xHH`.
/// `decode_path` returns the exact bytes. trace:TASK-3869 | ai:claude
pub fn encode_path(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            if ch.is_control() {
                for b in ch.encode_utf8(&mut [0; 4]).bytes() {
                    write!(out, "\\x{b:02X}").unwrap();
                }
            } else if ch == '\\' {
                out.push_str("\\\\");
            } else {
                out.push(ch);
            }
        }
        for b in chunk.invalid() {
            write!(out, "\\x{b:02X}").unwrap();
        }
    }
    out
}

/// The raw bytes `encode_path` encoded. A `\` starting no escape stays
/// literal, so a hand-written path such as `a\b` keeps its bytes.
// trace:TASK-3869 | ai:claude
pub fn decode_path(text: &str) -> Vec<u8> {
    let (bytes, mut out, mut i) = (text.as_bytes(), Vec::with_capacity(text.len()), 0);
    while i < bytes.len() {
        let hex = bytes
            .get(i + 2..i + 4)
            .and_then(|h| std::str::from_utf8(h).ok());
        let byte = hex.filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()));
        match (bytes[i], bytes.get(i + 1), byte) {
            (b'\\', Some(b'\\'), _) => (out.push(b'\\'), i += 2),
            (b'\\', Some(b'x'), Some(h)) => (out.push(u8::from_str_radix(h, 16).unwrap()), i += 4),
            (b, ..) => (out.push(b), i += 1),
        };
    }
    out
}

/// Git forbids NUL in paths. Represent each invalid byte by one NUL for
/// character globbing, preserving separators and valid Unicode literally.
/// Display escapes must never participate in policy matching.
fn policy_path(raw: &[u8]) -> std::borrow::Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.into();
    }
    let mut text = String::with_capacity(raw.len());
    for chunk in raw.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(chunk.invalid().iter().map(|_| '\0'));
    }
    text.into()
}

/// Raw entry describing one changed path discovered from git.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawDiffEntry {
    pub path: String,
    pub old_path: Option<String>,
    pub kind: FileChangeKind,
    pub additions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    /// Approximate byte size of the diff patch or new file content.
    pub patch_bytes: usize,
    /// Set when the entry is not a regular file; it is skipped, never read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_regular: Option<NonRegularKind>,
}

/// A git entry that is not a regular file. Review skips it and never follows
/// or reads through it. trace:TASK-3869 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NonRegularKind {
    /// A symbolic link, or a path reached through a symlinked directory.
    Symlink,
    /// A gitlink: a submodule or nested repository.
    Gitlink,
    /// Any other non-regular entry (FIFO, socket, device).
    Other,
}

impl NonRegularKind {
    /// The kind for a git tree mode (`100644`, `120000`, `160000`, ...);
    /// `None` for a regular file or an absent side (`000000`).
    pub fn from_git_mode(mode: &str) -> Option<Self> {
        match mode {
            "100644" | "100755" | "100664" | "000000" => None,
            "120000" => Some(Self::Symlink),
            "160000" => Some(Self::Gitlink),
            _ => Some(Self::Other),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Symlink => "symlink",
            Self::Gitlink => "gitlink",
            Self::Other => "other",
        }
    }
}

/// Explicit reason why a changed path was excluded from active defect review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
    NonRegular(NonRegularKind),
    BinaryFile,
    PureDeletion,
    GeneratedOrLockfile,
    AidaSubstrate,
    SecretSensitivePath,
    UserExcludedPattern(String),
}

impl ExclusionReason {
    pub fn label(&self) -> String {
        match self {
            Self::NonRegular(kind) => format!("non_regular:{}", kind.as_str()),
            Self::BinaryFile => "binary_file".to_string(),
            Self::PureDeletion => "pure_deletion".to_string(),
            Self::GeneratedOrLockfile => "generated_or_lockfile".to_string(),
            Self::AidaSubstrate => "aida_substrate".to_string(),
            Self::SecretSensitivePath => "secret_sensitive_path".to_string(),
            Self::UserExcludedPattern(p) => format!("user_excluded:{p}"),
        }
    }
}

/// A file selected for active code review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewableFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub kind: FileChangeKind,
    pub additions: usize,
    pub deletions: usize,
    pub estimated_tokens: usize,
    pub playbook_id: String,
    pub has_trace_comment: bool,
}

/// A file excluded from active code review along with its deterministic reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedFile {
    pub path: String,
    pub kind: FileChangeKind,
    pub reason: String,
}

impl ExcludedFile {
    /// True when the file is left out because it could not be reviewed
    /// (too large for a batch, binary, or not a regular file), not because
    /// a policy says it needs no review. Such a file counts as reviewable
    /// but NOT REVIEWED: it keeps coverage below 100% and the result from
    /// reading as a pass. Policy exclusions (generated, lockfile, substrate,
    /// secret, user pattern, pure deletion) need no review.
    // trace:BUG-2793 | ai:claude
    // trace:TASK-3668 | ai:codex
    pub fn is_unreviewed(&self) -> bool {
        self.reason.starts_with("oversize: ")
            || self.reason == ExclusionReason::BinaryFile.label()
            || (self.reason.starts_with("non_regular:") && !self.is_inspected_link())
            || self.reason.starts_with("unreadable")
    }

    /// A changed symlink whose old and new targets were read and recorded in
    /// the reason: it counts as REVIEWED. One without that evidence does not.
    // trace:BUG-2832 | ai:codex
    pub fn is_inspected_link(&self) -> bool {
        self.reason.starts_with("non_regular:symlink: ") && self.kind != FileChangeKind::Scanned
    }
}

/// Complete classified inventory of a diff or workspace change set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedInventory {
    pub reviewable_files: Vec<ReviewableFile>,
    #[serde(default)]
    pub unreviewed_files: Vec<ExcludedFile>,
    pub excluded_files: Vec<ExcludedFile>,
    pub inventory_sha256: String,
}

/// Project-customizable review rules loaded from `.aida/review-rules.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectReviewRulesConfig {
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub batch_token_budget: Option<usize>,
    #[serde(default)]
    pub max_files_per_batch: Option<usize>,
    #[serde(default)]
    pub rules: Vec<CustomPathRule>,
    /// Review-runner defaults; the CLI validates both against its allowlists
    /// and reads them only from the trusted base.
    // trace:STORY-3120 | ai:claude
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    /// Effort for the `--adversarial` challenger pass, validated the same way.
    #[serde(default)]
    pub challenger_effort: Option<String>,
    /// Optional telemetry recording toggle from `.aida/review-rules.toml`.
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub record_telemetry: Option<bool>,
    /// Automatically save a timestamped SARIF 2.1.0 file on `--run-review` into
    /// the configured review SARIF directory (default: `true`).
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub save_sarif: Option<bool>,
    /// Keep auto-saved `.aida/reviews/` SARIF files git-ignored via `.git/info/exclude`
    /// by default (`true`). Set to `false` if your team tracks reviews in Git for posterity.
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub sarif_git_ignored: Option<bool>,
    /// Optional default A/B arm label from `.aida/review-rules.toml`.
    #[serde(default)]
    pub ab_arm: Option<String>,
    /// Optional sibling-defect propagation follow-up pass toggle from `.aida/review-rules.toml`.
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub follow_up_pass: Option<bool>,
    /// Optional Pass-0 host-brokered lookup toggle from trusted `.aida/review-rules.toml`
    /// (defaults to `true`; set `false` to skip the extra low-effort lookup call).
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub pass0_lookup: Option<bool>,
    /// Maximum number of batches allowed to run Pass-0 lookup per review (clamped to `1..=8`,
    /// default `4`), read only from the trusted base.
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub max_pass0_batches: Option<usize>,
    /// Optional secondary finder agent (`claude`, `codex`, `agy`, `opencode`, `pi`, or `auto`)
    /// for multi-vendor dual-finder discovery, read only from the trusted base.
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub second_finder: Option<String>,
    /// Optional effort tier for the secondary finder pass, read only from the trusted base.
    // trace:STORY-3120 | ai:antigravity
    #[serde(default)]
    pub second_finder_effort: Option<String>,
    // Interpret this table only at the author handoff.
    // trace:TASK-HOME-2100 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_pr_review: Option<toml::Value>,
    /// Optional read-only work-item tracker configuration (`[work_items]`: Jira,
    /// GitHub/GitLab Issues, key extraction), read strictly from the trusted base.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_items: Option<toml::Value>,
}

/// A single path-scoped rule entry in `.aida/review-rules.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomPathRule {
    pub id: String,
    pub pattern: String,
    pub checklist: String,
    #[serde(default = "default_true")]
    pub merge_builtin: bool,
}

fn default_true() -> bool {
    true
}

impl ProjectReviewRulesConfig {
    /// Load `.aida/review-rules.toml` if present, otherwise return default config.
    // trace:TASK-3866 | ai:codex
    pub fn load_from_root(project_root: &Path) -> anyhow::Result<Self> {
        let path = project_root.join(".aida").join("review-rules.toml");
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        {
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(Self::default())
            }
            result => result.with_context(|| format!("open {}", path.display()))?,
        };
        let metadata = file
            .metadata()
            .with_context(|| format!("inspect {}", path.display()))?;
        anyhow::ensure!(
            metadata.is_file(),
            "{} is not a regular file",
            path.display()
        );
        let mut raw = String::new();
        file.read_to_string(&mut raw)
            .with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))
    }
}

/// Resolved review playbook for a path or group of paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPlaybook {
    pub id: String,
    pub title: String,
    pub pattern: String,
    pub checklist: String,
    /// Optional diff-triggered conditional facet IDs activated by the target file contents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_facets: Vec<String>,
}

/// Conditional review facet appended to a language playbook only when the
/// reviewed file content or diff contains relevant constructs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybookFacet {
    pub id: String,
    pub title: String,
    pub checklist: String,
}

/// Clean-room registry of built-in and project-defined path-scoped review playbooks.
#[derive(Debug, Clone)]
pub struct PlaybookRegistry {
    custom_rules: Vec<(CompiledGlob, CustomPathRule)>,
    builtin_rules: Vec<(CompiledGlob, ResolvedPlaybook)>,
    default_playbook: ResolvedPlaybook,
}

impl Default for PlaybookRegistry {
    fn default() -> Self {
        Self::new(Vec::new()).expect("built-in playbook globs compile")
    }
}

impl PlaybookRegistry {
    /// Construct a registry with built-in Rust-first + polyglot review playbooks
    /// layered beneath optional project-specific rules.
    pub fn new(custom_rules: Vec<CustomPathRule>) -> anyhow::Result<Self> {
        let builtin_rules = vec![
            ResolvedPlaybook {
                id: "rust".to_string(),
                title: "Rust Safety, Ownership, Error Handling & Traceability (Rust API / ANSSI / Tokio / Google Eng)".to_string(),
                pattern: "**/*.rs".to_string(),
                checklist: concat!(
                    "- **Anti-noise & evidence floor**: Do not duplicate diagnostics that `rustc`, the borrow checker, `cargo clippy`, or `rustfmt` catch reliably. Before flagging a non-local defect, verify call sites, trait bounds, and input boundaries.\n",
                    "- **Fail-closed error semantics (`fail-open`, `absent-evidence-reads-as-good`)**: Flag any `.unwrap()`, uncontextualized `.expect(\"\")`, or `panic!` in production paths. Flag `Result` or `Option` values silently mapped to empty/success defaults (`unwrap_or_default`, `if let Ok(...)`) where an I/O, git, or parse failure is misread as '0 items'.\n",
                    "- **Ownership, allocations & algorithmic complexity (`perf`)**: Flag `O(n^2)` nested scans where a `BTreeMap`/`HashMap`/`HashSet` or sorted index suffices, repeated `Regex::new` or collection rebuilds inside loops, and avoidable `.clone()`s where borrowing or `Cow` is cleaner.\n",
                    "- **UTF-8, integer casts & slice bounds (`portability`)**: Flag byte-index string slicing (`&s[a..b]`) not proven to lie on UTF-8 character boundaries, unchecked slice indexing (`arr[i]`), and lossy `as` numeric casts (`u64 as usize`, `usize as u32`) without overflow/truncation guards.\n",
                    "- **Caller contract & AIDA traceability (`contract-drift`, `incomplete-fix`, `untested-path`)**: When a signature or behavior changes, verify every call site and public CLI/MCP contract. Confirm non-trivial items carry `// trace:<SPEC-ID> | ai:<tool>` and tests falsify failure/edge paths, not just the happy path."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "cargo_toml".to_string(),
                title: "Cargo Manifest & Dependency Hygiene".to_string(),
                pattern: "**/Cargo.toml".to_string(),
                checklist: concat!(
                    "- **Feature gates**: Ensure optional native or network dependencies remain behind explicit Cargo features.\n",
                    "- **Workspace consistency**: Prefer `workspace = true` for shared dependencies and check for duplicate crate versions."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "go".to_string(),
                title: "Go Concurrency, Error Propagation & Resource Cleanup".to_string(),
                pattern: "**/*.go".to_string(),
                checklist: concat!(
                    "- **Error handling**: Check that returned errors are inspected and wrapped with context rather than silently discarded.\n",
                    "- **Resource lifecycle**: Verify `defer` cleanup on files, subprocesses, and HTTP response bodies.\n",
                    "- **Concurrency**: Check goroutine termination, `context.Context` cancellation propagation, and shared-map/slice synchronization."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "typescript_js".to_string(),
                title: "TypeScript & JavaScript Type Safety and Async Boundaries".to_string(),
                pattern: "**/*.{ts,tsx,js,jsx,mjs,cjs}".to_string(),
                checklist: concat!(
                    "- **Unhandled promises**: Verify `async` calls are awaited or have explicit error handling.\n",
                    "- **Injection & XSS**: Flag unsanitized shell interpolation, `eval`, or raw HTML injection.\n",
                    "- **Nullability & schema bounds**: Ensure external JSON payloads are validated before property access."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "python".to_string(),
                title: "Python Exception Safety, Subprocess Hygiene & Typing".to_string(),
                pattern: "**/*.py".to_string(),
                checklist: concat!(
                    "- **Subprocess & shell safety**: Flag `shell=True` with untrusted inputs and missing timeouts on external calls.\n",
                    "- **Exception handling**: Avoid bare `except:` blocks that swallow system or cancellation signals.\n",
                    "- **Mutable defaults**: Flag mutable default arguments (`def fn(items=[])`)."
                ).to_string(),
                active_facets: Vec::new(),
            },
            // trace:STORY-3120 | ai:claude
            ResolvedPlaybook {
                id: "c_cpp".to_string(),
                title: "C & C++ Memory Lifetime, Buffer/Integer UB & Thread Safety (CERT / C++ Core Guidelines)".to_string(),
                pattern: "**/*.{c,cc,cpp,cxx,h,hh,hpp,hxx}".to_string(),
                checklist: concat!(
                    "- **Memory lifetime & RAII**: Flag raw owning pointers, missing cleanup on error paths, use-after-free, double-free, and references, iterators or `std::string_view`/`std::span` outliving their storage.\n",
                    "- **Buffer bounds & integer UB**: Flag unchecked indexing, `memcpy`/`strcpy`/`sprintf` without bounds, signed overflow, shift-by-width, and uninitialized locals or struct fields.\n",
                    "- **Concurrency & contracts**: Verify lock ordering, atomic memory ordering, `errno`/return-code checks on OS calls, and header/implementation signature and `noexcept` parity."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "java_kotlin".to_string(),
                title: "Java & Kotlin Resource Lifecycle, Concurrency, Nullability & Injection Safety".to_string(),
                pattern: "**/*.{java,kt,kts}".to_string(),
                checklist: concat!(
                    "- **Resource lifecycle**: Ensure `AutoCloseable` streams, JDBC connections, statements and sockets close on every path (`try-with-resources` in Java, `use {}` in Kotlin).\n",
                    "- **Concurrency & equality**: Flag unsynchronized mutation of shared collections or fields, locks held while calling external code, and broken `equals`/`hashCode` contracts.\n",
                    "- **Nullability, exceptions & injection**: Flag swallowed exceptions, unchecked nulls (including Kotlin `!!` and platform types) across API boundaries, and unparameterized SQL, LDAP, command or deserialization inputs."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "matlab".to_string(),
                title: "MATLAB Matrix Dimensions, Numerical Conditioning & Workspace Hygiene".to_string(),
                pattern: "**/*.m".to_string(),
                checklist: concat!(
                    "- **Dimensions & 1-based indexing**: Verify row-vs-column orientation, unintended implicit expansion on mismatched dimensions, and off-by-one bounds under 1-based indexing.\n",
                    "- **Numerical conditioning**: Flag explicit inversion (`inv(A)*b` instead of `A\\b`), unguarded division by near-zero values, and silent `NaN`/`Inf` propagation.\n",
                    "- **Preallocation & workspace hygiene**: Flag arrays grown inside loops without preallocation, `eval`/`feval` on built strings, and variables shadowing built-in functions."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "hdl_rtl".to_string(),
                title: "Verilog, SystemVerilog & VHDL RTL Latches, CDC, Reset & Width Safety".to_string(),
                pattern: "**/*.{v,vh,sv,svh,vhd,vhdl}".to_string(),
                checklist: concat!(
                    "- **Inferred latches**: Flag `always @(*)`, `always_comb` or combinational `process` blocks whose `if`/`case` paths leave an output unassigned (no default).\n",
                    "- **Assignments & drivers**: Verify clocked logic uses non-blocking `<=` and combinational logic blocking `=`, and flag signals driven from more than one `always`/`process` block.\n",
                    "- **CDC, resets & widths**: Flag signals crossing asynchronous clock domains without a synchronizer or FIFO, registers missing reset initialization, and silent width truncation or signed/unsigned mismatch."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "shell".to_string(),
                title: "Shell Script Quoting, Exit Traps & Portability".to_string(),
                pattern: "**/*.sh".to_string(),
                checklist: concat!(
                    "- **Strict mode**: Verify `set -euo pipefail` (or explicit error handling) and safe temporary file cleanup traps.\n",
                    "- **Variable quoting**: Ensure variable expansions and file paths are quoted to prevent word-splitting and glob injection."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "sql".to_string(),
                title: "SQL Parameterization, Transactions & Migration Safety".to_string(),
                pattern: "**/*.sql".to_string(),
                checklist: concat!(
                    "- **Parameterization**: Ensure queries use bound parameters rather than string concatenation.\n",
                    "- **Schema compatibility**: Verify migrations are idempotent or reversible and index foreign-key lookups."
                ).to_string(),
                active_facets: Vec::new(),
            },
            ResolvedPlaybook {
                id: "config_data".to_string(),
                title: "Configuration & Schema Integrity (TOML / YAML / JSON)".to_string(),
                pattern: "**/*.{toml,yaml,yml,json}".to_string(),
                checklist: concat!(
                    "- **Backward compatibility**: Verify renamed or removed config keys have serde aliases or migration fallbacks.\n",
                    "- **Secrets & environment**: Ensure no credentials, private tokens, or machine-local paths are hardcoded."
                ).to_string(),
                active_facets: Vec::new(),
            },
        ];

        let default_playbook = ResolvedPlaybook {
            id: "general".to_string(),
            title: "General Correctness, Security & AIDA Acceptance Review".to_string(),
            pattern: "**/*".to_string(),
            checklist: concat!(
                "- **Behavioral correctness**: Verify edge cases, boundary conditions, and backward compatibility for existing callers.\n",
                "- **Security**: Check for path traversal, command injection, and unintended authority bypasses.\n",
                "- **AIDA acceptance**: Confirm every linked requirement acceptance criterion touched by this file is satisfied.\n",
                "- **Documentation & Markdown noise gate (`*.md`)**: On documentation, README, or prompt/skill Markdown files, report ONLY concrete broken paths/links, syntax errors in embedded code or YAML/shell blocks, or direct factual contradictions; do not emit speculative 'what-if' requests for additional prose rules."
            )
            .to_string(),
            active_facets: Vec::new(),
        };

        Ok(Self {
            custom_rules: custom_rules
                .into_iter()
                .map(|rule| {
                    let glob = CompiledGlob::new(&rule.pattern).with_context(|| {
                        format!("invalid playbook {} pattern {:?}", rule.id, rule.pattern)
                    })?;
                    Ok((glob, rule))
                })
                .collect::<anyhow::Result<_>>()?,
            builtin_rules: builtin_rules
                .into_iter()
                .map(|rule| {
                    let glob = CompiledGlob::new(&rule.pattern).with_context(|| {
                        format!("invalid playbook {} pattern {:?}", rule.id, rule.pattern)
                    })?;
                    Ok((glob, rule))
                })
                .collect::<anyhow::Result<_>>()?,
            default_playbook,
        })
    }

    /// Resolve the effective base playbook for a relative repository path.
    pub fn resolve(&self, rel_path: &str) -> ResolvedPlaybook {
        let raw = decode_path(rel_path);
        let rel_path = policy_path(&raw);
        let builtin = self
            .builtin_rules
            .iter()
            .find(|(glob, _)| glob.matches(&rel_path))
            .map(|(_, rule)| rule)
            .unwrap_or(&self.default_playbook);

        for (index, (glob, custom)) in self.custom_rules.iter().enumerate() {
            if glob.matches(&rel_path) {
                if custom.merge_builtin {
                    return ResolvedPlaybook {
                        id: format!("{}+{}", builtin.id, custom.id),
                        title: format!("{} + Custom ({})", builtin.title, custom.id),
                        pattern: custom.pattern.clone(),
                        checklist: format!(
                            "{}\n\n### Project Rule ({})\n{}",
                            builtin.checklist,
                            custom.id,
                            custom.checklist.trim()
                        ),
                        active_facets: Vec::new(),
                    };
                } else {
                    return ResolvedPlaybook {
                        id: format!("rule:{index}:{}", custom.id),
                        title: format!("Project Rule ({})", custom.id),
                        pattern: custom.pattern.clone(),
                        checklist: custom.checklist.trim().to_string(),
                        active_facets: vec![custom.id.clone()],
                    };
                }
            }
        }

        builtin.clone()
    }

    /// Enrich a resolved playbook with zero-overhead conditional facets triggered
    /// only when the target file corpus contains matching constructs (e.g. `unsafe`,
    /// async/locks, subprocess/filesystem/serde boundaries, or macro definitions).
    // trace:STORY-3076 | ai:antigravity
    pub fn enrich_with_content_facets(
        &self,
        mut playbook: ResolvedPlaybook,
        corpus_samples: &[(&str, &str)],
    ) -> ResolvedPlaybook {
        // trace:TASK-3880 | ai:codex
        let rust_samples: Vec<_> = corpus_samples
            .iter()
            .filter_map(|&(path, body)| {
                Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
                    .then_some(body)
            })
            .collect();
        if rust_samples.is_empty() {
            return playbook;
        }
        let facets = detect_rust_content_facets(&rust_samples);
        for facet in facets {
            playbook.active_facets.push(facet.id.clone());
            playbook.checklist.push_str(&format!(
                "\n\n#### Conditional Facet: {} (`{}`)\n{}",
                facet.title, facet.id, facet.checklist
            ));
        }
        playbook
    }
}

/// Inspect Rust source/diff samples and return only the specialized review facets
/// whose constructs actually appear in the code under review.
// trace:STORY-3076 | ai:antigravity
pub fn detect_rust_content_facets(samples: &[&str]) -> Vec<PlaybookFacet> {
    let has_any = |needles: &[&str]| -> bool {
        samples
            .iter()
            .any(|text| needles.iter().any(|n| text.contains(n)))
    };

    let mut facets = Vec::new();

    // 1. ANSSI / Rustonomicon Unsafe & FFI facet
    if has_any(&[
        "unsafe ",
        "unsafe{",
        "extern \"C\"",
        "MaybeUninit",
        "transmute",
        "from_raw_parts",
        "libc::",
    ]) {
        facets.push(PlaybookFacet {
            id: "rust_unsafe_ffi".to_string(),
            title: "Unsafe Blocks, Pointer Aliasing & FFI Boundaries (ANSSI / Rustonomicon)"
                .to_string(),
            checklist: concat!(
                "- **Minimality & proof**: Every `unsafe` block, `unsafe fn`, or `unsafe impl Send/Sync` must be as narrow as possible and carry an explicit `// SAFETY:` comment proving the invariant.\n",
                "- **Pointer & slice soundness**: Verify non-null, alignment, initialization, lifetime bounds, and absence of mutable aliasing (`&mut T` overlap) before `from_raw_parts` or raw pointer dereference.\n",
                "- **FFI & descriptor hygiene**: Check `libc` return codes (`-1` / `errno`), prevent Rust panics from unwinding across FFI boundaries, and verify file-descriptor / allocation ownership transfer."
            )
            .to_string(),
        });
    }

    // 2. Tokio / Concurrency & Lock-Safety facet
    if has_any(&[
        "async fn",
        ".await",
        "tokio::",
        "Mutex",
        "RwLock",
        "Atomic",
        "std::thread",
        "select!",
    ]) {
        facets.push(PlaybookFacet {
            id: "rust_async_concurrency".to_string(),
            title: "Async Cancellation, Lock Ordering & Shared State (`race` / Tokio Guidelines)"
                .to_string(),
            checklist: concat!(
                "- **Locks across `.await` & blocking in async**: Never hold a synchronous `std::sync::Mutex`/`RwLock` guard across `.await`, and do not run blocking filesystem/subprocess I/O on async worker threads.\n",
                "- **Cancellation safety**: In `tokio::select!` loops or cancellable futures, ensure dropping a future mid-flight cannot lose buffered data, leave partial writes, or leak a lock/permit.\n",
                "- **Lock ordering & atomics**: Verify consistent lock acquisition order across call paths, check-then-act TOCTOU races around shared caches/files, and justify `Atomic` memory orderings (`Ordering::Relaxed` vs `Acquire`/`Release`)."
            )
            .to_string(),
        });
    }

    // 3. ANSSI / Secure I/O, Subprocess & Deserialization facet
    if has_any(&[
        "Command::new",
        "std::fs::",
        "OpenOptions",
        "Path::new",
        "PathBuf",
        "serde_json::",
        "serde_yaml::",
        "toml::",
    ]) {
        facets.push(PlaybookFacet {
            id: "rust_io_subprocess_security".to_string(),
            title: "Subprocess Option Injection, Path Traversal & Deserialization Bounds (ANSSI)"
                .to_string(),
            checklist: concat!(
                "- **Subprocess option injection**: Never build commands via shell string interpolation; validate user/ref inputs with `reject_option_like` and pass `--end-of-options` (`END_OF_OPTIONS`) or `--` before positional refs/paths.\n",
                "- **Path traversal & TOCTOU**: Reject `Component::ParentDir` (`..`) and unexpected `RootDir` on external relative paths, verify symlink/containment boundaries, and check that revision-pinned reads never silently fall back to the live working tree.\n",
                "- **Schema & deserialization hygiene**: Bound untrusted input sizes before parsing, use `#[serde(deny_unknown_fields)]` on authority/verdict payloads, and preserve `#[serde(default)]` backward compatibility on config files."
            )
            .to_string(),
        });
    }

    // 4. Rust Macro Hygiene facet
    if has_any(&[
        "macro_rules!",
        "proc_macro",
        "proc_macro_attribute",
        "proc_macro_derive",
    ]) {
        facets.push(PlaybookFacet {
            id: "rust_macros".to_string(),
            title: "Macro Hygiene, Single Evaluation & Crate Resolution".to_string(),
            checklist: concat!(
                "- **Single evaluation**: Bind `$x:expr` arguments to a `let` once inside the macro expansion so caller side effects do not execute multiple times.\n",
                "- **Hygiene & precedence**: Prefix internal path references with `$crate::`, wrap re-emitted `$t:tt` fragments in parentheses, and emit `syn::Error`/`compile_error!` instead of panicking in proc macros."
            )
            .to_string(),
        });
    }

    facets
}

/// Clean-room glob matcher supporting `**`, `*`, `?`, and single-level `{a,b,c}` brace expansion.
/// Matching is case-insensitive on ASCII path characters and normalizes path separators to `/`.
// trace:STORY-3076 | ai:antigravity
pub fn glob_matches(pattern: &str, candidate: &str) -> bool {
    CompiledGlob::new(pattern).is_ok_and(|glob| glob.matches(candidate))
}

// trace:TASK-3872 | ai:codex
#[derive(Debug, Clone)]
pub struct CompiledGlob(Regex);

#[cfg(test)]
thread_local! { static GLOB_COMPILES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

impl CompiledGlob {
    fn new(pattern: &str) -> anyhow::Result<Self> {
        #[cfg(test)]
        GLOB_COMPILES.set(GLOB_COMPILES.get() + 1);
        let alternatives = expand_braces(pattern)
            .into_iter()
            .map(|pat| glob_to_regex(&pat.replace('\\', "/").to_ascii_lowercase()))
            .collect::<Vec<_>>();
        if alternatives.is_empty() {
            anyhow::bail!("brace expansion exceeds compilation limits");
        }
        Ok(Self(Regex::new(&alternatives.join("|"))?))
    }

    pub fn matches(&self, candidate: &str) -> bool {
        self.0
            .is_match(&candidate.replace('\\', "/").to_ascii_lowercase())
    }
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let Some(rel_close) = pattern[open..].find('}') else {
        return vec![pattern.to_string()];
    };
    let close = open + rel_close;
    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    let count = pattern[open + 1..close].split(',').count();
    if count > 256
        || (prefix.len() + suffix.len())
            .saturating_mul(count)
            .saturating_add(close - open)
            > 1024 * 1024
    {
        return Vec::new();
    }
    pattern[open + 1..close]
        .split(',')
        .map(|alt| format!("{prefix}{}{suffix}", alt.trim()))
        .collect()
}

fn glob_to_regex(pat: &str) -> String {
    let mut out = String::from("(?s)^");
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
            if i + 2 < chars.len() && chars[i + 2] == '/' {
                out.push_str("(?:.*/)?");
                i += 3;
            } else {
                out.push_str(".*");
                i += 2;
            }
        } else if chars[i] == '*' {
            out.push_str("[^/]*");
            i += 1;
        } else if chars[i] == '?' {
            out.push_str("[^/]");
            i += 1;
        } else {
            let c = chars[i];
            if ".+^$()[]{}|\\".contains(c) {
                out.push('\\');
            }
            out.push(c);
            i += 1;
        }
    }
    out.push('$');
    out
}

/// Estimate review token weight from patch byte count and line churn.
pub fn estimate_file_tokens(patch_bytes: usize, additions: usize, deletions: usize) -> usize {
    let from_bytes = patch_bytes.div_ceil(4);
    let from_lines = additions.saturating_add(deletions).saturating_mul(12);
    from_bytes.max(from_lines).max(32)
}

/// Deterministic path exclusion check for generated, lockfile, substrate, and secret paths.
pub fn classify_exclusion(
    entry: &RawDiffEntry,
    user_excludes: &[String],
) -> anyhow::Result<Option<ExclusionReason>> {
    Ok(classify_compiled(
        entry,
        &compile_exclusions(user_excludes)?,
    ))
}

pub fn compile_exclusions(patterns: &[String]) -> anyhow::Result<Vec<(&str, CompiledGlob)>> {
    patterns
        .iter()
        .map(|p| {
            Ok((
                p.as_str(),
                CompiledGlob::new(p).with_context(|| format!("invalid exclusion pattern {p:?}"))?,
            ))
        })
        .collect()
}

pub fn classify_compiled(
    entry: &RawDiffEntry,
    user_excludes: &[(&str, CompiledGlob)],
) -> Option<ExclusionReason> {
    if entry.is_binary {
        return Some(ExclusionReason::BinaryFile);
    }
    if entry.kind == FileChangeKind::Deleted {
        return Some(ExclusionReason::PureDeletion);
    }

    // trace:TASK-3866 | ai:codex
    // A path reason outranks the non-regular label, so a secret-named
    // symlink or FIFO still reads `secret_sensitive_path`; either way the
    // entry is excluded and never read. trace:TASK-3869 | ai:claude
    std::iter::once(entry.path.as_str())
        .chain(entry.old_path.as_deref())
        .find_map(|path| classify_raw_path_exclusion(&decode_path(path), user_excludes))
        .or(entry.non_regular.map(ExclusionReason::NonRegular))
}

/// The exclusion `path` alone hits: secret, substrate, generated or user
/// pattern. A rename's old path must pass it too.
// trace:STORY-3120 | ai:claude
pub fn classify_path_exclusion(
    path: &str,
    user_excludes: &[(&str, CompiledGlob)],
) -> Option<ExclusionReason> {
    classify_raw_path_exclusion(path.as_bytes(), user_excludes)
}

pub fn classify_raw_path_exclusion(
    raw: &[u8],
    user_excludes: &[(&str, CompiledGlob)],
) -> Option<ExclusionReason> {
    let path = policy_path(raw);
    let norm = path.replace('\\', "/");
    let file_name = Path::new(&norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&norm);

    // Check secret-sensitive paths first.
    if is_secret_sensitive_path(&norm, file_name) {
        return Some(ExclusionReason::SecretSensitivePath);
    }

    // Check AIDA runtime substrate paths.
    let path = Path::new(&norm);
    if [
        ".aida-store",
        ".aida/cache",
        ".aida/cache-db",
        ".aida/sessions",
        ".aida/review-verdicts",
        ".aida/locks",
        ".aida/mailbox",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
    {
        return Some(ExclusionReason::AidaSubstrate);
    }

    // Check lockfiles, vendored/build output directories (root or nested), and
    // generated/minified assets. Keep `target/` root-anchored so source modules
    // like `src/target/mod.rs` are still reviewed.
    // trace:STORY-3120 | ai:antigravity
    let dir_parts: Vec<&str> = norm.split('/').collect();
    let parent_dirs = if dir_parts.len() > 1 {
        &dir_parts[..dir_parts.len() - 1]
    } else {
        &[][..]
    };
    if matches!(
        file_name,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "go.sum"
            | "uv.lock"
            | "poetry.lock"
            | "Gemfile.lock"
            | "composer.lock"
            | "flake.lock"
            | "Podfile.lock"
            | "bun.lock"
            | "bun.lockb"
            | "packages.lock.json"
    ) || norm.starts_with("target/")
        || parent_dirs
            .iter()
            .any(|dir| matches!(*dir, "node_modules" | "dist" | "vendor" | "__pycache__"))
        || norm.contains(".generated.")
        || file_name.starts_with("zz_generated.")
        || file_name.ends_with("_generated.go")
        || file_name.ends_with(".g.dart")
        || file_name.ends_with(".freezed.dart")
        || file_name.ends_with(".min.js")
        || file_name.ends_with(".min.css")
        || file_name.ends_with(".js.map")
        || file_name.ends_with(".css.map")
        || file_name.ends_with(".pb.go")
    {
        return Some(ExclusionReason::GeneratedOrLockfile);
    }

    // Check user/project configured exclusion patterns.
    for (pat, glob) in user_excludes {
        if glob.matches(&norm) {
            return Some(ExclusionReason::UserExcludedPattern((*pat).to_owned()));
        }
    }

    None
}

/// True when `path` (repository-relative, `/` or `\` separated) names a
/// credential file or lies under a credential directory, at the repository
/// root or nested at any depth. Such paths are never read into a review
/// prompt, and findings that cite them are refused.
// trace:TASK-3320 | ai:claude
pub fn is_credential_path(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    let file_name = norm.rsplit('/').next().unwrap_or(&norm);
    is_secret_sensitive_path(&norm, file_name)
}

fn is_secret_sensitive_path(norm_path: &str, file_name: &str) -> bool {
    let lower_name = file_name.to_ascii_lowercase();
    if lower_name == ".env"
        || (lower_name.starts_with(".env.") && lower_name != ".env.example")
        || lower_name.ends_with(".pem")
        || lower_name.ends_with(".key")
        || lower_name.ends_with(".p12")
        || lower_name.ends_with(".pfx")
        || matches!(
            lower_name.as_str(),
            "id_rsa"
                | "id_dsa"
                | "id_ecdsa"
                | "id_ed25519"
                | "credentials.json"
                | ".netrc"
                | "_netrc"
                | ".git-credentials"
                | ".pgpass"
                | ".pypirc"
                // trace:TASK-3914 | ai:claude
                | ".npmrc"
                | ".vault-token"
                | ".terraformrc"
                | "terraform.rc"
                | ".dockercfg"
        )
    {
        return true;
    }
    // trace:TASK-3320 | ai:claude
    // Component matching, ASCII case-insensitive (a case-insensitive checkout
    // resolves `.AWS/credentials` to the same directory as `.aws/credentials`).
    let parts: Vec<String> = norm_path
        .split('/')
        .map(|part| part.to_ascii_lowercase())
        .collect();
    parts
        .iter()
        .any(|part| matches!(part.as_str(), ".aws" | ".ssh" | ".gnupg" | ".azure"))
        || parts.windows(2).any(|w| {
            matches!(
                (w[0].as_str(), w[1].as_str()),
                (".config", "gcloud")
                    | (".config", "gh")
                    | (".docker", "config.json")
                    | (".kube", "config")
                    // trace:TASK-3914 | ai:claude
                    | (".config", "hub")
                    | (".cargo", "credentials")
                    | (".cargo", "credentials.toml")
                    | (".terraform.d", "credentials.tfrc.json")
                    | (".gem", "credentials")
            )
        })
}

/// Classify raw diff entries into reviewable and excluded lists, resolving each
/// reviewable file's playbook ID and computing a canonical SHA-256 inventory digest.
// trace:STORY-3076 | ai:antigravity
pub fn classify_diff_inventory<F>(
    entries: &[RawDiffEntry],
    registry: &PlaybookRegistry,
    user_excludes: &[String],
    token_cap: usize,
    trace_detector: F,
) -> anyhow::Result<ClassifiedInventory>
where
    F: FnMut(&str) -> bool,
{
    let excludes = compile_exclusions(user_excludes)?;
    Ok(classify_with_exclusions(
        entries,
        registry,
        &excludes,
        token_cap,
        trace_detector,
    ))
}

pub fn classify_with_exclusions(
    entries: &[RawDiffEntry],
    registry: &PlaybookRegistry,
    excludes: &[(&str, CompiledGlob)],
    token_cap: usize,
    mut trace_detector: impl FnMut(&str) -> bool,
) -> ClassifiedInventory {
    let limit = |_: &str| token_cap;
    let trace = |path: &str| Ok(trace_detector(path));
    classify_with_limits(entries, registry, excludes, limit, trace)
}

// trace:BUG-2793 | ai:codex
pub fn classify_with_limits(
    entries: &[RawDiffEntry],
    registry: &PlaybookRegistry,
    excludes: &[(&str, CompiledGlob)],
    limit: impl Fn(&str) -> usize,
    mut trace_detector: impl FnMut(&str) -> Result<bool, String>,
) -> ClassifiedInventory {
    let mut reviewable_files = Vec::new();
    let mut excluded_files = Vec::new();

    let mut sorted_entries = entries.to_vec();
    sorted_entries.sort_by(|a, b| a.path.cmp(&b.path));

    let mut hasher = Sha256::new();

    // trace:TASK-3867 | ai:codex
    let mut frame = |fields: &[&str]| {
        for field in fields {
            hasher.update((field.len() as u64).to_be_bytes());
            hasher.update(field.as_bytes());
        }
    };
    for entry in &sorted_entries {
        let estimated_tokens =
            estimate_file_tokens(entry.patch_bytes, entry.additions, entry.deletions);
        let token_cap = limit(&entry.path);
        let reason = classify_compiled(entry, excludes)
            .map(|r| r.label())
            .or_else(|| {
                (estimated_tokens > token_cap).then(|| {
                    format!("oversize: {estimated_tokens} estimated tokens > cap {token_cap}")
                })
            });
        let trace = reason.map_or_else(|| trace_detector(&entry.path), Err);
        if let Err(reason_str) = trace {
            frame(&["excluded", &entry.path, &reason_str]);
            excluded_files.push(ExcludedFile {
                path: entry.path.clone(),
                kind: entry.kind,
                reason: reason_str,
            });
        } else if let Ok(has_trace_comment) = trace {
            let playbook = registry.resolve(&entry.path);
            frame(&["reviewable", &entry.path, entry.kind.as_str(), &playbook.id]);
            reviewable_files.push(ReviewableFile {
                path: entry.path.clone(),
                old_path: entry.old_path.clone(),
                kind: entry.kind,
                additions: entry.additions,
                deletions: entry.deletions,
                estimated_tokens,
                playbook_id: playbook.id,
                has_trace_comment,
            });
        }
    }

    let inventory_sha256 = format!("{:x}", hasher.finalize());
    let (unreviewed_files, excluded_files) = excluded_files
        .into_iter()
        .partition(ExcludedFile::is_unreviewed);
    ClassifiedInventory {
        reviewable_files,
        unreviewed_files,
        excluded_files,
        inventory_sha256,
    }
}

// trace:BUG-2793 | ai:codex
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PatchWindow {
    pub target_lines: Vec<usize>,
    pub start: usize,
    pub end: usize,
    pub body: String,
    pub tokens: usize,
}

/// One token-bounded review batch produced by [`bundle_review_batches`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewBatch {
    #[serde(skip)]
    pub chunk: Option<PatchWindow>,
    pub batch_index: usize,
    pub label: String,
    pub playbook_ids: Vec<String>,
    pub files: Vec<String>,
    pub estimated_tokens: usize,
}

/// Normalize a file stem so implementation files and their sibling/companion test
/// files (`foo.rs` + `foo_test.rs` + `foo_tests.rs` + `foo.test.ts`) share a stem key.
/// Keep repository directories case-sensitive when identifying companions.
// trace:TASK-3880 | ai:codex
pub fn canonical_module_stem(path: &str) -> String {
    let raw_name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path);
    let raw_stem = match raw_name.rfind('.') {
        Some(idx) if idx > 0 => &raw_name[..idx],
        _ => raw_name,
    };
    // JUnit-style `FooTest`/`FooTests` pair with `Foo`. Case-sensitive, before
    // lowercasing, so `contest`/`Latest` keep their stems. trace:STORY-3120 | ai:claude
    let raw_stem = raw_stem
        .strip_suffix("Tests")
        .or_else(|| raw_stem.strip_suffix("Test"))
        .filter(|prefix| {
            prefix.starts_with(|c: char| c.is_ascii_uppercase())
                && prefix.ends_with(|c: char| c.is_ascii_alphanumeric())
        })
        .unwrap_or(raw_stem);
    let lowered = raw_stem.to_ascii_lowercase();
    let without_ext = lowered.as_str();

    let mut core_stem = without_ext;
    // `_tb` / `tb_` are HDL testbench conventions. trace:STORY-3120 | ai:claude
    for suffix in ["_tests", "_test", ".test", ".spec", "_tb"] {
        if let Some(stripped) = without_ext.strip_suffix(suffix) {
            if !stripped.is_empty() {
                core_stem = stripped;
                break;
            }
        }
    }
    if core_stem == without_ext {
        if let Some(stripped) = ["test_", "tb_"]
            .iter()
            .find_map(|prefix| without_ext.strip_prefix(prefix))
            .filter(|stripped| !stripped.is_empty())
        {
            core_stem = stripped;
        }
    }

    let mut dir = Path::new(path).parent().unwrap_or(Path::new(""));
    if dir.ends_with("tests") || dir.ends_with("test") {
        dir = dir.parent().unwrap_or(dir);
    }
    // Maven/Gradle: `src/test/<lang>/…` mirrors `src/main/<lang>/…`.
    // trace:STORY-3120 | ai:claude
    let parts: Vec<_> = dir.components().collect();
    let mirrored = parts
        .windows(2)
        .position(|w| w[0].as_os_str() == "src" && w[1].as_os_str() == "test");
    let dir = match mirrored {
        Some(at) => parts
            .iter()
            .enumerate()
            .map(|(i, c)| {
                if i == at + 1 {
                    std::ffi::OsStr::new("main")
                } else {
                    c.as_os_str()
                }
            })
            .collect::<std::path::PathBuf>(),
        None => dir.to_path_buf(),
    };
    dir.join(core_stem).to_string_lossy().into_owned()
}

/// Bundle reviewable files into semantic, token-bounded batches:
/// 1. Files sharing a canonical module stem (e.g. `foo.rs` and `foo_test.rs`)
///    are paired first so implementation and test changes are reviewed together.
/// 2. Unpaired files are grouped by shared `playbook_id`, packing into batches
///    that respect `max_tokens_per_batch` and `max_files_per_batch`.
/// Returns an error when a single file exceeds the token budget.
// trace:STORY-3076 | ai:antigravity
pub fn bundle_review_batches(
    files: &[ReviewableFile],
    max_tokens_per_batch: usize,
    max_files_per_batch: usize,
) -> anyhow::Result<Vec<ReviewBatch>> {
    bundle_review_batches_with_coupling(files, max_tokens_per_batch, max_files_per_batch, &[])
}

/// Bundle reviewable files into semantic, token-bounded batches, keeping files
/// linked by `coupling_edges` (CodeGraph call/import edges, header/impl pairs, or
/// cross-file diff references) together inside the same `<= max_files_per_batch` batch
/// whenever they fit within budget.
// trace:STORY-3076 | ai:antigravity
pub fn bundle_review_batches_with_coupling(
    files: &[ReviewableFile],
    max_tokens_per_batch: usize,
    max_files_per_batch: usize,
    coupling_edges: &[(String, String)],
) -> anyhow::Result<Vec<ReviewBatch>> {
    let token_cap = max_tokens_per_batch;
    if let Some(file) = files.iter().find(|f| f.estimated_tokens > token_cap) {
        anyhow::bail!(
            "{} requires {} tokens, exceeding batch budget {token_cap}",
            file.path,
            file.estimated_tokens
        );
    }
    let file_cap = max_files_per_batch.max(1);

    // Group by canonical module stem first to detect source+test companions.
    let mut by_stem: BTreeMap<String, Vec<&ReviewableFile>> = BTreeMap::new();
    let keys: BTreeSet<_> = files
        .iter()
        .map(|f| canonical_module_stem(&f.path))
        .collect();
    for f in files {
        let mut key = canonical_module_stem(&f.path);
        if matches!(
            Path::new(&f.path).parent().and_then(Path::to_str),
            Some("tests" | "test")
        ) && keys.contains(&format!("src/{key}"))
        {
            key = format!("src/{key}");
        }
        by_stem.entry(key).or_default().push(f);
    }

    let mut raw_batches: Vec<(String, Vec<&ReviewableFile>)> = Vec::new();
    let mut unpaired: Vec<&ReviewableFile> = Vec::new();

    for (stem, group) in by_stem {
        if group.len() > 1 && group.len() <= file_cap {
            let sum_tokens = group
                .iter()
                .try_fold(0usize, |sum, f| sum.checked_add(f.estimated_tokens));
            if sum_tokens.is_some_and(|sum| sum <= token_cap) {
                raw_batches.push((format!("module:{stem}"), group));
                continue;
            }
        }
        unpaired.extend(group);
    }

    // Coupling-aware clustering: absorb coupled unpaired files into existing companion
    // batches with room, then greedily cluster remaining coupled files up to `file_cap`.
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    if !coupling_edges.is_empty() && !unpaired.is_empty() {
        let by_path: BTreeMap<&str, &ReviewableFile> =
            unpaired.iter().map(|f| (f.path.as_str(), *f)).collect();
        let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (a, b) in coupling_edges {
            if a != b {
                adj.entry(a.as_str()).or_default().insert(b.as_str());
                adj.entry(b.as_str()).or_default().insert(a.as_str());
            }
        }
        // Pass 1: pull coupled unpaired files into companion `module:*` batches that have room.
        for (_, group) in &mut raw_batches {
            let mut sum_tokens: usize = group.iter().map(|f| f.estimated_tokens).sum();
            let mut idx = 0usize;
            while idx < group.len() && group.len() < file_cap {
                let path = group[idx].path.as_str();
                if let Some(nbrs) = adj.get(path) {
                    let cands: Vec<&ReviewableFile> = nbrs
                        .iter()
                        .filter(|n| !placed.contains(**n))
                        .filter_map(|n| by_path.get(*n).copied())
                        .collect();
                    for cand in cands {
                        if group.len() >= file_cap {
                            break;
                        }
                        if cand.estimated_tokens <= token_cap.saturating_sub(sum_tokens) {
                            sum_tokens = sum_tokens.saturating_add(cand.estimated_tokens);
                            placed.insert(cand.path.as_str());
                            group.push(cand);
                        }
                    }
                }
                idx += 1;
            }
        }
        // Pass 2: cluster remaining coupled unpaired files (highest degree first, deterministic).
        let mut seeds: Vec<&ReviewableFile> = unpaired
            .iter()
            .copied()
            .filter(|f| {
                !placed.contains(f.path.as_str())
                    && adj.get(f.path.as_str()).is_some_and(|nbrs| {
                        nbrs.iter()
                            .any(|n| !placed.contains(*n) && by_path.contains_key(*n))
                    })
            })
            .collect();
        seeds.sort_by(|a, b| {
            let da = adj.get(a.path.as_str()).map_or(0, BTreeSet::len);
            let db = adj.get(b.path.as_str()).map_or(0, BTreeSet::len);
            db.cmp(&da).then_with(|| a.path.cmp(&b.path))
        });
        for seed in seeds {
            if placed.contains(seed.path.as_str()) {
                continue;
            }
            let mut cluster = vec![seed];
            let mut sum_tokens = seed.estimated_tokens;
            let mut cursor = 0usize;
            while cursor < cluster.len() && cluster.len() < file_cap {
                let cur = cluster[cursor].path.as_str();
                if let Some(nbrs) = adj.get(cur) {
                    for nbr in nbrs {
                        if cluster.len() >= file_cap {
                            break;
                        }
                        if placed.contains(*nbr) || cluster.iter().any(|x| x.path == *nbr) {
                            continue;
                        }
                        if let Some(&cand) = by_path.get(*nbr) {
                            if cand.estimated_tokens <= token_cap.saturating_sub(sum_tokens) {
                                sum_tokens = sum_tokens.saturating_add(cand.estimated_tokens);
                                cluster.push(cand);
                            }
                        }
                    }
                }
                cursor += 1;
            }
            if cluster.len() > 1 {
                for f in &cluster {
                    placed.insert(f.path.as_str());
                }
                let stem = canonical_module_stem(&seed.path);
                raw_batches.push((format!("coupled:{stem}"), cluster));
            }
        }
    }

    let mut unpaired_by_playbook: BTreeMap<String, Vec<&ReviewableFile>> = BTreeMap::new();
    for f in unpaired {
        if !placed.contains(f.path.as_str()) {
            unpaired_by_playbook
                .entry(f.playbook_id.clone())
                .or_default()
                .push(f);
        }
    }

    // Pack remaining files by playbook_id within token and file count budgets.
    for (playbook_id, group) in unpaired_by_playbook {
        let mut current: Vec<&ReviewableFile> = Vec::new();
        let mut current_tokens = 0usize;
        let mut current_stems = BTreeMap::new();
        let mut part = 1usize;

        for f in group {
            let would_exceed_files = current.len() >= file_cap;
            let would_exceed_tokens = !current.is_empty()
                && f.estimated_tokens > token_cap.saturating_sub(current_tokens);
            let key = canonical_module_stem(&f.path);
            let (dir, stem) = key.rsplit_once('/').unwrap_or(("", &key));
            let other_directory = current_stems.get(stem).is_some_and(|seen| seen != dir);
            if would_exceed_files || would_exceed_tokens || other_directory {
                raw_batches.push((
                    format!("playbook:{playbook_id}#{}", part),
                    std::mem::take(&mut current),
                ));
                current_tokens = 0;
                current_stems.clear();
                part += 1;
            }
            current_tokens = current_tokens.saturating_add(f.estimated_tokens);
            current_stems.insert(stem.to_owned(), dir.to_owned());
            current.push(f);
        }
        if !current.is_empty() {
            let label = if part == 1 {
                format!("playbook:{playbook_id}")
            } else {
                format!("playbook:{playbook_id}#{}", part)
            };
            raw_batches.push((label, current));
        }
    }

    Ok(raw_batches
        .into_iter()
        .enumerate()
        .map(|(idx, (label, members))| {
            let mut playbooks: BTreeSet<String> = BTreeSet::new();
            let mut paths = Vec::with_capacity(members.len());
            let mut estimated_tokens = 0usize;
            for m in members {
                playbooks.insert(m.playbook_id.clone());
                paths.push(m.path.clone());
                estimated_tokens = estimated_tokens.saturating_add(m.estimated_tokens);
            }
            ReviewBatch {
                chunk: None,
                batch_index: idx + 1,
                label,
                playbook_ids: playbooks.into_iter().collect(),
                files: paths,
                estimated_tokens,
            }
        })
        .collect())
}

/// Disposition recorded by a reviewer for one file in the coverage ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileCoverageStatus {
    Reviewed,
    Skipped,
    /// Any other status in a runner's answer. Only [`parse_runner_findings_json`]
    /// makes it; a ledger file cannot name it. trace:BUG-2929 | ai:claude
    #[serde(skip_deserializing)]
    NotUnderstood,
}

/// Entry in a reviewer's submitted coverage ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCoverageEntry {
    pub path: String,
    pub status: FileCoverageStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Reviewer coverage ledger verified by [`verify_coverage_ledger`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageLedger {
    pub files: Vec<FileCoverageEntry>,
}

/// Result of deterministic file-coverage verification against a [`ClassifiedInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageVerificationReport {
    pub passed: bool,
    #[serde(default)]
    pub not_reviewable_by_batch: Vec<ExcludedFile>,
    pub total_reviewable: usize,
    pub reviewed_count: usize,
    pub skipped_count: usize,
    #[serde(default)]
    pub ambiguous_files: Vec<String>,
    pub unaccounted_files: Vec<String>,
    pub skipped_without_reason: Vec<String>,
    pub coverage_rate_pct: usize,
}

/// Verify that every reviewable file in `inventory` is explicitly accounted for
/// in `ledger` (either `reviewed`, or `skipped` with a non-empty reason).
// trace:STORY-3076 | ai:antigravity
pub fn verify_coverage_ledger(
    inventory: &ClassifiedInventory,
    ledger: &CoverageLedger,
) -> CoverageVerificationReport {
    let mut by_path: BTreeMap<&str, &FileCoverageEntry> = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    for entry in &ledger.files {
        if by_path.insert(entry.path.as_str(), entry).is_some() {
            ambiguous.insert(entry.path.clone());
        }
    }

    let mut reviewed_count = 0usize;
    let mut skipped_count = 0usize;
    let mut unaccounted_files = Vec::new();
    let mut skipped_without_reason = Vec::new();

    for req_file in &inventory.reviewable_files {
        if ambiguous.contains(&req_file.path) {
            continue;
        }
        match by_path.get(req_file.path.as_str()) {
            Some(entry) => match entry.status {
                FileCoverageStatus::Reviewed => {
                    reviewed_count += 1;
                }
                FileCoverageStatus::Skipped => {
                    skipped_count += 1;
                    let has_reason = entry
                        .reason
                        .as_deref()
                        .map(|r| !r.trim().is_empty())
                        .unwrap_or(false);
                    if !has_reason {
                        skipped_without_reason.push(req_file.path.clone());
                    }
                }
                // trace:BUG-2929 | ai:claude
                FileCoverageStatus::NotUnderstood => {
                    unaccounted_files.push(req_file.path.clone());
                }
            },
            None => {
                unaccounted_files.push(req_file.path.clone());
            }
        }
    }

    // Files that could not be reviewed are reviewable files nobody reviewed:
    // they sit in the denominator and fail the pass. trace:BUG-2793 | ai:claude
    let not_reviewable_by_batch: Vec<ExcludedFile> = inventory
        .excluded_files
        .iter()
        .filter(|f| f.is_unreviewed())
        .chain(&inventory.unreviewed_files)
        .cloned()
        .collect();
    // An inspected link is a reviewed file, in both counts. trace:BUG-2832 | ai:codex
    let links = inventory.excluded_files.iter();
    let links = links.filter(|f| f.is_inspected_link()).count();
    reviewed_count += links;
    let total_reviewable = inventory.reviewable_files.len() + not_reviewable_by_batch.len() + links;
    let accounted = reviewed_count + skipped_count.saturating_sub(skipped_without_reason.len());
    let coverage_rate_pct = if total_reviewable == 0 {
        100
    } else {
        (accounted * 100) / total_reviewable
    };

    let passed = ambiguous.is_empty()
        && unaccounted_files.is_empty()
        && skipped_without_reason.is_empty()
        && not_reviewable_by_batch.is_empty();

    CoverageVerificationReport {
        passed,
        not_reviewable_by_batch,
        total_reviewable,
        reviewed_count,
        skipped_count,
        ambiguous_files: ambiguous.into_iter().collect(),
        unaccounted_files,
        skipped_without_reason,
        coverage_rate_pct,
    }
}

/// Resolved 1-based inclusive line span for a quoted code snippet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AnchoredSpan {
    pub start_line: usize,
    pub end_line: usize,
    /// `"exact"` or `"trimmed_whitespace"`
    pub match_kind: String,
}

/// Deterministically resolve a quoted `existing_code` snippet to its 1-based
/// inclusive `(start_line, end_line)` in `file_content`.
///
/// If `hint_line` is provided and multiple matches exist, the match closest to
/// `hint_line` wins. First tries exact line matching, then falls back to
/// trimmed-whitespace matching (ignoring leading/trailing indentation drift).
// trace:STORY-3076 | ai:antigravity
pub fn anchor_snippet_lines(
    file_content: &str,
    snippet: &str,
    hint_line: Option<usize>,
) -> Option<AnchoredSpan> {
    let snippet_trimmed = snippet.trim_matches(['\r', '\n']);
    if snippet_trimmed.trim().is_empty() {
        return None;
    }

    let file_lines: Vec<&str> = file_content.lines().collect();
    let needle_lines: Vec<&str> = snippet_trimmed.lines().collect();
    if needle_lines.is_empty() || needle_lines.len() > file_lines.len() {
        return None;
    }

    // Pass 1: exact line-by-line match.
    let exact_candidates = matching_spans(&needle_lines, &file_lines, |s| s.trim_end_matches('\r'));

    if let Some((start_line, end_line)) = pick_closest_span(&exact_candidates, hint_line) {
        return Some(AnchoredSpan {
            start_line,
            end_line,
            match_kind: "exact".to_string(),
        });
    }

    // Pass 2: whitespace-normalized match (skipping leading/trailing whitespace differences).
    let norm_needle: Vec<&str> = needle_lines.iter().map(|l| l.trim()).collect();
    // Guard against matching a single blank or brace-only line everywhere.
    if norm_needle.iter().all(|l| l.is_empty()) {
        return None;
    }

    let trimmed_candidates = matching_spans(&norm_needle, &file_lines, str::trim);

    pick_closest_span(&trimmed_candidates, hint_line).map(|(start_line, end_line)| AnchoredSpan {
        start_line,
        end_line,
        match_kind: "trimmed_whitespace".to_string(),
    })
}

// trace:TASK-3872 | ai:codex
#[cfg(test)]
thread_local! { static LINE_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn matching_spans(
    needle: &[&str],
    lines: &[&str],
    normalize: fn(&str) -> &str,
) -> Vec<(usize, usize)> {
    let needle: Vec<_> = needle.iter().map(|line| normalize(line)).collect();
    let mut prefix = vec![0; needle.len()];
    let advance = |mut n: usize, line: &str, prefix: &[usize]| {
        let equals = |n: usize| {
            #[cfg(test)]
            LINE_COMPARISONS.set(LINE_COMPARISONS.get() + 1);
            needle[n] == line
        };
        while n > 0 && !equals(n) {
            n = prefix[n - 1];
        }
        n + usize::from(equals(n))
    };
    for i in 1..needle.len() {
        prefix[i] = advance(prefix[i - 1], needle[i], &prefix);
    }
    let mut spans = Vec::new();
    let mut matched = 0;
    for (i, line) in lines.iter().enumerate() {
        matched = advance(matched, normalize(line), &prefix);
        if matched == needle.len() {
            spans.push((i + 2 - matched, i + 1));
            matched = prefix[matched - 1];
        }
    }
    spans
}

fn pick_closest_span(
    candidates: &[(usize, usize)],
    hint_line: Option<usize>,
) -> Option<(usize, usize)> {
    if candidates.is_empty() {
        return None;
    }
    let Some(hint) = hint_line else {
        return Some(candidates[0]);
    };
    candidates
        .iter()
        .copied()
        .min_by_key(|(start, _)| start.abs_diff(hint))
}

/// Recorded tool or diff observation during a review investigation (`[[obs-000001]]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewObservation {
    pub id: String,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub content_sha256: String,
    #[serde(default)]
    pub has_error: bool,
}

/// Validation result for observation citations inside a review report or verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitationVerification {
    pub valid: bool,
    pub cited_ids: Vec<String>,
    pub unknown_ids: Vec<String>,
    #[serde(default)]
    pub ambiguous_ids: Vec<String>,
    pub errored_ids: Vec<String>,
}

/// Parse single- and double-bracket observation markers in `markdown_text` and verify that each cited
/// observation exists in `observations` and did not record an error.
// trace:STORY-3076 | ai:antigravity
pub fn verify_observation_citations(
    markdown_text: &str,
    observations: &[ReviewObservation],
) -> CitationVerification {
    static OBS_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
        Regex::new(r"\[\[(obs-[A-Za-z0-9_-]+)\]\]|\[(obs-[A-Za-z0-9_-]+)\]")
            .expect("static obs citation regex is valid")
    });
    let mut cited_set = BTreeSet::new();
    for cap in OBS_RE.captures_iter(markdown_text) {
        if let Some(m) = cap.get(1).or_else(|| cap.get(2)) {
            cited_set.insert(m.as_str().to_string());
        }
    }

    let mut obs_map = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    for obs in observations {
        if obs_map.insert(obs.id.as_str(), obs).is_some() {
            ambiguous.insert(obs.id.clone());
        }
    }

    let mut cited_ids = Vec::new();
    let mut unknown_ids = Vec::new();
    let mut errored_ids = Vec::new();

    for id in cited_set {
        cited_ids.push(id.clone());
        if ambiguous.contains(&id) {
            continue;
        }
        match obs_map.get(id.as_str()) {
            None => unknown_ids.push(id),
            Some(obs) if obs.has_error => errored_ids.push(id),
            Some(_) => {}
        }
    }

    let valid = ambiguous.is_empty() && unknown_ids.is_empty() && errored_ids.is_empty();
    CitationVerification {
        valid,
        cited_ids,
        unknown_ids,
        ambiguous_ids: ambiguous.into_iter().collect(),
        errored_ids,
    }
}

/// A review finding with an optional `existing_code` snippet to be line-anchored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawReviewFinding {
    pub path: String,
    pub severity: String,
    pub category: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_span: Option<AnchoredSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_status: Option<String>,
}

/// Anchor a batch of findings against a file-content provider, updating `resolved_span` and `anchor_status` (`"exact"`, `"trimmed_whitespace"`, `"unanchored"`, or `"no_snippet"`).
// trace:STORY-3076 | ai:antigravity
pub fn anchor_findings_with<F>(
    findings: &[RawReviewFinding],
    mut read_file: F,
) -> Vec<RawReviewFinding>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut out = Vec::with_capacity(findings.len());
    for f in findings {
        let mut cloned = f.clone();
        cloned.resolved_span = None;
        if let Some(snippet) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Some(content) = read_file(&f.path) {
                if let Some(span) = anchor_snippet_lines(&content, snippet, f.start_line) {
                    cloned.anchor_status = Some(span.match_kind.clone());
                    cloned.resolved_span = Some(span);
                } else {
                    cloned.anchor_status = Some("unanchored".to_string());
                }
            } else {
                cloned.anchor_status = Some("file_unreadable".to_string());
            }
        } else if let Some(content) = read_file(&f.path) {
            if let Some((start_line, end_line, fallback_snippet)) =
                infer_doc_or_omission_anchor(&f.path, &content, &f.message)
            {
                if cloned.start_line.is_none() {
                    cloned.start_line = Some(start_line);
                }
                if cloned.end_line.is_none() {
                    cloned.end_line = Some(end_line);
                }
                cloned.existing_code = Some(fallback_snippet);
                cloned.anchor_status = Some("inferred_doc".to_string());
                cloned.resolved_span = Some(AnchoredSpan {
                    start_line,
                    end_line,
                    match_kind: "inferred_doc".to_string(),
                });
            } else {
                cloned.anchor_status = Some("no_snippet".to_string());
            }
        } else {
            cloned.anchor_status = Some("no_snippet".to_string());
        }
        out.push(cloned);
    }
    out
}

/// When an omission or documentation finding omits `existing_code` (or provides an empty snippet),
/// attempt to deterministically locate the line its message actually names: a `#NNN` issue entry
/// or a backticked identifier present in `file_content`. Only for Markdown documents does it fall
/// back to the first heading (a file-level anchor for a doc finding). Otherwise it returns `None`
/// and the finding stays unlocated rather than receiving an invented line.
// trace:STORY-3120 TASK-3618 | ai:claude
// trace:TASK-3696 | ai:codex
pub fn infer_doc_or_omission_anchor(
    path: &str,
    file_content: &str,
    message: &str,
) -> Option<(usize, usize, String)> {
    let lines: Vec<&str> = file_content.lines().collect();
    if lines.is_empty() {
        return None;
    }

    static ISSUE_REF_RE: once_cell::sync::Lazy<Regex> =
        once_cell::sync::Lazy::new(|| Regex::new(r"#(\d{2,6})\b").expect("static issue ref regex"));
    for cap in ISSUE_REF_RE.captures_iter(message) {
        if let Some(m) = cap.get(0) {
            let issue = regex::escape(m.as_str());
            let reference =
                Regex::new(&format!(r"{issue}(?:\D|$)")).expect("issue reference regex");
            if let Some((idx, line)) = lines
                .iter()
                .enumerate()
                .find(|(_, l)| reference.is_match(l))
            {
                return Some((idx + 1, idx + 1, (*line).to_string()));
            }
        }
    }

    static BACKTICK_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
        Regex::new(r"`([A-Za-z0-9_./:-]{3,64})`").expect("static backtick regex")
    });
    for cap in BACKTICK_RE.captures_iter(message) {
        if let Some(m) = cap.get(1) {
            let token = regex::escape(m.as_str());
            let identifier = Regex::new(&format!(r"(?:^|\W){token}(?:\W|$)"))
                .expect("identifier boundary regex");
            if let Some((idx, line)) = lines
                .iter()
                .enumerate()
                .find(|(_, l)| identifier.is_match(l))
            {
                return Some((idx + 1, idx + 1, (*line).to_string()));
            }
        }
    }

    // No real match. A code file's first `#` line (`#[derive]`, `#include`) or
    // first non-empty line says nothing about where the finding is, so only a
    // Markdown document gets its first heading as a file-level anchor.
    // trace:TASK-3618 | ai:claude
    if !is_markdown_doc_path(path) {
        return None;
    }
    first_markdown_heading(&lines).map(|idx| (idx + 1, idx + 1, lines[idx].to_string()))
}

/// Whether `path` names a Markdown document, where a leading `#` marks a heading.
// trace:TASK-3618 | ai:claude
fn is_markdown_doc_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ["md", "markdown", "mdx"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        })
}

/// Index of the first ATX heading (`#`..`######` then a space or end of line)
/// outside fenced code blocks, with at most three leading spaces.
// trace:TASK-3618 | ai:claude
// trace:TASK-3689 | ai:codex
// trace:TASK-3695 | ai:codex
// trace:TASK-4019 | ai:codex
fn first_markdown_heading(lines: &[&str]) -> Option<usize> {
    let mut open_fence = None;
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim_start_matches(' ');
        if line.len() - t.len() > 3 {
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            let marker = t.as_bytes()[0];
            let length = t.bytes().take_while(|&byte| byte == marker).count();
            match open_fence {
                None if marker == b'~' || !t[length..].contains('`') => {
                    open_fence = Some((marker, length));
                }
                None => {}
                Some((opening_marker, opening_length)) => {
                    if marker == opening_marker
                        && length >= opening_length
                        && t[length..].bytes().all(|byte| matches!(byte, b' ' | b'\t'))
                    {
                        open_fence = None;
                    }
                }
            }
            continue;
        }
        if open_fence.is_some() {
            continue;
        }
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].chars().next().is_none_or(char::is_whitespace) {
            return Some(idx);
        }
    }
    None
}

/// The SARIF `artifactLocation.uri` for a repo-relative path, relative to
/// `%SRCROOT%`: every byte but `[A-Za-z0-9/-._~]` is percent-encoded, so a
/// space, `#`, `%`, `\` or a non-ASCII byte stays part of the filename.
// trace:STORY-3120 BUG-2793 | ai:claude
pub fn sarif_artifact_uri(path: impl AsRef<[u8]>) -> String {
    let mut uri = String::new();
    for &byte in path.as_ref() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            use std::fmt::Write;
            write!(uri, "%{byte:02X}").unwrap();
        }
    }
    uri
}

/// SARIF 2.1 §3.11.5: literal braces in a message string are doubled.
// trace:STORY-3120 BUG-2793 | ai:claude
pub fn sarif_message_text(text: &str) -> String {
    text.replace('{', "{{").replace('}', "}}")
}

/// Convert anchored review findings into a SARIF 2.1.0 JSON document suitable for
/// GitHub Code Scanning (`github/codeql-action/upload-sarif`).
// trace:STORY-3120 | ai:codex
pub fn findings_to_sarif_json(findings: &[RawReviewFinding]) -> serde_json::Value {
    findings_to_sarif_json_with_suppressed(findings, &[])
}

/// As [`findings_to_sarif_json`], plus `suppressed` findings, each with its
/// justification, emitted as SARIF results carrying an `external` suppression
/// rather than dropped.
// trace:STORY-3120 | ai:claude
pub fn findings_to_sarif_json_with_suppressed(
    findings: &[RawReviewFinding],
    suppressed: &[(RawReviewFinding, String)],
) -> serde_json::Value {
    let mut rules_map: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let mut results: Vec<serde_json::Value> = Vec::with_capacity(findings.len());
    let rows = (findings.iter().map(|f| (f, None)))
        .chain(suppressed.iter().map(|(f, why)| (f, Some(why))));

    for (f, justification) in rows {
        let cat_clean = if f.category.trim().is_empty() {
            "general"
        } else {
            f.category.trim()
        };
        let rule_id = format!("aida.review.{cat_clean}");
        rules_map.entry(rule_id.clone()).or_insert_with(|| {
            serde_json::json!({
                "id": rule_id,
                "name": format!("AidaReview{}", cat_clean),
                "shortDescription": {
                    "text": format!("AIDA deterministic review finding ({cat_clean})")
                }
            })
        });

        let level = match effective_severity_rank(f) {
            3..=4 => "error",
            2 => "warning",
            _ => "note",
        };

        let (start, end) = match &f.resolved_span {
            Some(span) => (span.start_line, span.end_line),
            None => (f.start_line.unwrap_or(1), f.end_line.unwrap_or(1)),
        };
        let start_line = start.max(1);
        let end_line = end.max(start_line);

        let uri = sarif_artifact_uri(decode_path(&f.path));

        let mut message_text = f.message.clone();
        let non_empty_suggestion = f
            .suggestion_code
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        if let Some(suggestion) = non_empty_suggestion {
            message_text.push_str("\n\nSuggested fix:\n");
            message_text.push_str(suggestion.trim());
        }

        let message_text = sarif_message_text(&message_text);
        let mut props = serde_json::json!({
            "category": cat_clean,
            "severity": f.severity.trim().to_ascii_lowercase(),
            "anchorStatus": f.anchor_status.as_deref().unwrap_or("unanchored"),
        });
        if let Some(existing) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
            props["existingCode"] = serde_json::Value::String(existing.to_string());
        }
        if let Some(suggestion) = non_empty_suggestion {
            props["suggestionCode"] = serde_json::Value::String(suggestion.to_string());
        }
        let mut result = serde_json::json!({
            "ruleId": rule_id,
            "level": level,
            "message": {
                "text": message_text
            },
            "locations": [
                {
                    "physicalLocation": {
                        "artifactLocation": {
                            "uri": uri,
                            "uriBaseId": "%SRCROOT%"
                        },
                        "region": {
                            "startLine": start_line,
                            "endLine": end_line
                        }
                    }
                }
            ],
            "properties": props
        });
        if let Some(suggestion) = non_empty_suggestion {
            result["fixes"] =
                sarif_fixes_for_finding(&uri, start_line, end_line, cat_clean, suggestion);
        }
        if let Some(why) = justification {
            result["suppressions"] =
                serde_json::json!([{"kind": "external", "justification": why}]);
        }
        results.push(result);
    }

    let rules: Vec<serde_json::Value> = rules_map.into_values().collect();
    serde_json::json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [
            {
                "tool": {
                    "driver": {
                        "name": "aida-review-engine",
                        "informationUri": "https://github.com/joemooney/aida",
                        "rules": rules
                    }
                },
                "originalUriBaseIds": {
                    "%SRCROOT%": {"description": {"text": "Repository root"}}
                },
                "results": results
            }
        ]
    })
}

/// Envelope parsed from an automated batch review runner's stdout.
#[derive(Deserialize)]
struct BatchRunnerOutput {
    findings: Vec<RawReviewFinding>,
    #[serde(default)]
    files: Vec<RunnerCoverageEntry>,
}

/// A runner's coverage entry with any JSON status. A bad one stays as a marked
/// entry: without it, a valid second entry would count the file as reviewed.
// trace:BUG-2929 | ai:claude
#[derive(Deserialize)]
struct RunnerCoverageEntry {
    path: String,
    #[serde(default)]
    status: serde_json::Value,
    reason: Option<String>,
}

impl From<RunnerCoverageEntry> for FileCoverageEntry {
    fn from(entry: RunnerCoverageEntry) -> Self {
        Self {
            path: entry.path,
            // Accept known statuses in any ASCII letter case; unknown statuses
            // still become NotUnderstood per BUG-2929. trace:BUG-2931 | ai:antigravity
            status: match entry.status.as_str() {
                Some(s) if s.eq_ignore_ascii_case("reviewed") => FileCoverageStatus::Reviewed,
                Some(s) if s.eq_ignore_ascii_case("skipped") => FileCoverageStatus::Skipped,
                _ => FileCoverageStatus::NotUnderstood,
            },
            reason: entry.reason,
        }
    }
}

fn parse_runner_object(text: &str) -> Result<(Vec<RawReviewFinding>, CoverageLedger), String> {
    let env: BatchRunnerOutput = serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&sanitize_unescaped_json_inner_quotes(text)))
        .map_err(|e| format!("failed to parse runner output object: {e}"))?;
    let files = env.files.into_iter().map(Into::into).collect();
    Ok((env.findings, CoverageLedger { files }))
}

// Exclusive end byte of a balanced `{...}` object starting at `start`. trace:BUG-2931 | ai:antigravity
fn balanced_json_object_end(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    for (i, &b) in bytes[start..].iter().enumerate() {
        match (in_str, esc, b) {
            (true, true, _) => esc = false,
            (true, false, b'\\') => esc = true,
            (true, false, b'"') => in_str = false,
            (false, _, b'"') => in_str = true,
            (false, _, b'{') => depth += 1,
            (false, _, b'}') => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse JSON output from an automated batch review runner (`claude --print` or
/// `AIDA_REVIEW_RUNNER_CMD`). Accepts either a `{ "findings": [...], "files": [...] }`
/// object or a bare `[ RawReviewFinding, ... ]` array, stripping surrounding markdown
/// code fences if present. If prose surrounds the answer, extracts an embedded object
/// only when the text holds exactly one complete object matching the answer schema.
// trace:STORY-3120 BUG-2931 | ai:antigravity
pub fn parse_runner_findings_json(
    raw: &str,
) -> Result<(Vec<RawReviewFinding>, CoverageLedger), String> {
    let raw = raw.trim();
    let trimmed = if let Some(fenced) = raw.strip_prefix("```") {
        fenced
            .split_once('\n')
            .filter(|(l, _)| l.trim().is_empty() || l.trim().eq_ignore_ascii_case("json"))
            .and_then(|(_, body)| body.trim_end().strip_suffix("```").map(str::trim))
            .unwrap_or(raw)
    } else {
        raw
    };
    if trimmed.starts_with('[') {
        let findings: Vec<RawReviewFinding> = serde_json::from_str(trimmed)
            .or_else(|_| serde_json::from_str(&sanitize_unescaped_json_inner_quotes(trimmed)))
            .map_err(|e| format!("failed to parse runner findings array: {e}"))?;
        return Ok((findings, CoverageLedger::default()));
    }
    let direct_err = match parse_runner_object(trimmed) {
        Ok(parsed) => return Ok(parsed),
        Err(err) => err,
    };
    let (mut found, mut cursor) = (None, 0usize);
    while let Some(rel) = raw[cursor..].find('{') {
        let start = cursor + rel;
        if let Some(end) = balanced_json_object_end(raw, start) {
            if let Ok(parsed) = parse_runner_object(&raw[start..end]) {
                if found.is_some() {
                    return Err("runner output contains multiple JSON answer objects".into());
                }
                found = Some(parsed);
                cursor = end;
                continue;
            }
        }
        cursor = start + 1;
    }
    found.ok_or(direct_err)
}

/// Numeric rank for a review finding severity (`critical`=4, `high`=3, `medium`=2, `low`=1).
// trace:STORY-3120 | ai:codex
pub fn severity_rank(severity: &str) -> Option<u8> {
    match severity.trim().to_ascii_lowercase().as_str() {
        "critical" => Some(4),
        "high" | "error" => Some(3),
        "medium" | "warning" | "warn" => Some(2),
        "low" | "info" | "note" => Some(1),
        _ => None,
    }
}

/// Rank a finding, treating unknown severity labels as critical.
// trace:TASK-3715 | ai:codex
pub fn effective_severity_rank(finding: &RawReviewFinding) -> u8 {
    severity_rank(&finding.severity).unwrap_or(4)
}

/// Return all findings whose severity meets or exceeds `threshold` (`critical`, `high`, `medium`, `low`).
// trace:STORY-3120 | ai:codex
pub fn findings_exceeding_threshold<'a>(
    findings: &'a [RawReviewFinding],
    threshold: &str,
) -> Result<Vec<&'a RawReviewFinding>, String> {
    let min_rank = severity_rank(threshold).ok_or_else(|| {
        format!(
            "invalid --fail-on severity `{threshold}` (expected `critical`, `high`, `medium`, or `low`)"
        )
    })?;
    Ok(findings
        .iter()
        .filter(|f| effective_severity_rank(f) >= min_rank)
        .collect())
}

/// A Pass-1 candidate finding that was dismissed/refuted by the Pass-2 Challenger or folded
/// during cross-batch consolidation.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissedReviewFinding {
    pub finding: RawReviewFinding,
    pub dismissal_reason: String,
}

/// Comprehensive telemetry record for a single `aida review prepare` execution.
/// Stored in `.aida/review-telemetry/reviews.jsonl` (and embedded in SARIF 2.1.0
/// `runs[0].properties.aidaTelemetry`) for A/B testing, latency/cost analysis,
/// and false-positive tracking. Contains IDs, counts, and timings only — never file
/// contents, secrets, or raw finding messages.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewTelemetryRecord {
    pub review_id: String,
    pub timestamp: String,
    pub ab_arm: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
    /// The exact commit the reviewed head was compared with.
    // trace:STORY-3559 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    pub inventory_sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_specs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detected_author_agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_agent: Option<String>,
    /// Canonical resolved binary path executed for the finder pass.
    // trace:TASK-3972 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_agent: Option<String>,
    /// Canonical resolved binary path executed for the challenger pass.
    // trace:TASK-3972 | ai:antigravity
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_effort: Option<String>,
    pub reviewable_files: usize,
    pub excluded_files: usize,
    pub batch_count: usize,
    pub total_added_lines: usize,
    pub total_removed_lines: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_playbooks: Vec<String>,
    pub prepare_elapsed_ms: u64,
    pub finder_elapsed_ms: u64,
    pub challenger_elapsed_ms: u64,
    pub verify_elapsed_ms: u64,
    pub total_elapsed_ms: u64,
    pub finder_prompt_bytes: usize,
    pub finder_response_bytes: usize,
    /// Estimate of bytes charged for prepared Challenger prompts.
    pub challenger_prompt_bytes: usize,
    /// Estimate of Challenger output bytes, excluding stdout lost on runner errors.
    pub challenger_response_bytes: usize,
    #[serde(default = "challenger_byte_counts_are_estimates")]
    pub challenger_byte_counts_are_estimates: bool,
    pub estimated_input_tokens: usize,
    pub estimated_output_tokens: usize,
    pub estimated_cost_usd: f64,
    pub pass1_candidate_findings: usize,
    pub confirmed_findings: usize,
    pub dismissed_findings: usize,
    pub false_positive_suppression_pct: u8,
    pub critical_count: usize,
    pub high_count: usize,
    pub medium_count: usize,
    pub low_count: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counts_by_category: BTreeMap<String, usize>,
    pub exact_anchor_count: usize,
    pub shifted_anchor_count: usize,
    pub unanchored_count: usize,
    pub exact_anchor_rate_pct: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_rate_pct: Option<u8>,
    pub gate_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sarif_archive_path: Option<String>,
    #[serde(default)]
    pub severity_weighted_score: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addressed_findings: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addressed_rate_pct: Option<u8>,
}

fn challenger_byte_counts_are_estimates() -> bool {
    true
}

/// One external caller or callee edge discovered in the operator's trusted CodeGraph index.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodegraphCrossFileEdge {
    pub file_path: String,
    pub symbol_name: String,
    pub symbol_kind: String,
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub is_untouched_in_diff: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_snippet: Option<String>,
}

/// CodeGraph impact analysis for a single modified function, method, struct, trait, or enum.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodegraphTouchedSymbol {
    pub file_path: String,
    pub name: String,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    pub total_external_callers: usize,
    pub untouched_external_callers: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_callers: Vec<CodegraphCrossFileEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_callees: Vec<CodegraphCrossFileEdge>,
}

/// File-level fan-in hub statistics from the trusted CodeGraph index.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodegraphFileFanIn {
    pub file_path: String,
    pub distinct_caller_files: usize,
    pub inbound_edges: usize,
    pub is_high_fan_in_hub: bool,
}

/// Complete CodeGraph AST blast-radius & cross-file caller/callee enrichment report
/// attached to `aida review prepare` when a trusted CodeGraph index is available.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodegraphReviewContext {
    pub index_path: String,
    pub total_touched_symbols: usize,
    pub total_untouched_external_callers: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_fan_in: Vec<CodegraphFileFanIn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched_symbols: Vec<CodegraphTouchedSymbol>,
}

/// Parse unified diff (`@@ -old_start,old_len +new_start,new_len @@`) headers and return
/// 1-based inclusive `(start_line, end_line)` spans in the new/target file.
// trace:STORY-3120 | ai:antigravity
pub fn parse_unified_diff_new_line_ranges(patch: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for line in patch.lines() {
        if !line.starts_with("@@") {
            continue;
        }
        let Some(plus_idx) = line.find('+') else {
            continue;
        };
        let after_plus = &line[plus_idx + 1..];
        let token = after_plus.split_whitespace().next().unwrap_or("");
        let (start_str, count_str) = match token.split_once(',') {
            Some((s, c)) => (s, Some(c)),
            None => (token, None),
        };
        let Ok(start) = start_str.parse::<usize>() else {
            continue;
        };
        let count = count_str.and_then(|c| c.parse::<usize>().ok()).unwrap_or(1);
        if start == 0 && count == 0 {
            continue;
        }
        let s = start.max(1);
        let e = if count <= 1 { s } else { s + count - 1 };
        ranges.push((s, e));
    }
    ranges
}

fn cg_longest_backtick_run(text: &str) -> usize {
    let mut run = 0;
    text.chars()
        .map(|c| {
            run = if c == '`' { run + 1 } else { 0 };
            run
        })
        .max()
        .unwrap_or(0)
}

fn cg_code_span(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let ticks = "`".repeat(cg_longest_backtick_run(&flat) + 1);
    format!("{ticks} {flat} {ticks}")
}

fn cg_fenced_block(indent: &str, text: &str) -> String {
    let fence = "`".repeat(cg_longest_backtick_run(text).max(2) + 1);
    let mut out = format!("{indent}{fence}text\n");
    for line in text.replace('\r', "").lines() {
        out.push_str(indent);
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(indent);
    out.push_str(&fence);
    out.push('\n');
    out
}

/// Format the CodeGraph cross-file caller/callee impact section for a specific batch of files
/// (or all files when `filter_files` is `None`). Every symbol name, path, signature, and
/// body snippet is code-spanned or fenced inert so untrusted identifier strings cannot inject
/// Markdown or HTML.
// trace:STORY-3120 | ai:antigravity
pub fn format_codegraph_batch_context_markdown(
    cg: &CodegraphReviewContext,
    filter_files: Option<&[String]>,
) -> String {
    let matches_file = |path: &str| match filter_files {
        Some(list) => list.iter().any(|f| f == path),
        None => true,
    };

    let matching_hubs: Vec<&CodegraphFileFanIn> = cg
        .file_fan_in
        .iter()
        .filter(|h| matches_file(&h.file_path) && h.distinct_caller_files > 0)
        .collect();
    let matching_syms: Vec<&CodegraphTouchedSymbol> = cg
        .touched_symbols
        .iter()
        .filter(|s| matches_file(&s.file_path))
        .collect();

    if matching_hubs.is_empty() && matching_syms.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    out.push_str("## CodeGraph AST Blast-Radius & Cross-File Caller/Callee Context\n\n");
    out.push_str("Use this deterministic AST dependency context from the trusted CodeGraph index to detect `contract-drift` and `incomplete-fix` across untouched callers, and to verify real callee signatures before flagging speculative false positives:\n\n");

    if !matching_hubs.is_empty() {
        out.push_str("### File-Level Inbound Fan-In\n");
        for h in matching_hubs {
            let hub_badge = if h.is_high_fan_in_hub {
                " **[HIGH BLAST-RADIUS HUB]**"
            } else {
                ""
            };
            out.push_str(&format!(
                "- {}: referenced by **{}** distinct caller file(s) ({} inbound AST edges){}\n",
                cg_code_span(&h.file_path),
                h.distinct_caller_files,
                h.inbound_edges,
                hub_badge
            ));
        }
        out.push('\n');
    }

    if !matching_syms.is_empty() {
        out.push_str("### Modified Symbols & Cross-File Call Graph\n");
        for sym in matching_syms {
            let sig_suffix = sym
                .signature
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {}", cg_code_span(s)))
                .unwrap_or_default();
            out.push_str(&format!(
                "- **{}** ({} in {} lines {}-{}){}\n",
                cg_code_span(&sym.name),
                cg_code_span(&sym.kind),
                cg_code_span(&sym.file_path),
                sym.start_line,
                sym.end_line,
                sig_suffix
            ));
            if sym.total_external_callers > 0 {
                out.push_str(&format!(
                    "  - **Inbound External Callers**: {} total (**{} untouched in this diff**)\n",
                    sym.total_external_callers, sym.untouched_external_callers
                ));
                for caller in &sym.sample_callers {
                    let status = if caller.is_untouched_in_diff {
                        "UNTOUCHED in diff"
                    } else {
                        "in diff"
                    };
                    out.push_str(&format!(
                        "    - {} line {} in {} ({}) [{}]\n",
                        cg_code_span(&caller.file_path),
                        caller.line,
                        cg_code_span(&caller.symbol_name),
                        cg_code_span(&caller.symbol_kind),
                        status
                    ));
                    if let Some(body) = caller
                        .body_snippet
                        .as_deref()
                        .filter(|b| !b.trim().is_empty())
                    {
                        out.push_str(&cg_fenced_block("      ", body));
                    }
                }
            } else {
                out.push_str(
                    "  - **Inbound External Callers**: 0 (no source-code AST call sites found in CodeGraph index — verify whether this symbol is unused/deprecated or whether an active sibling implementation also needs this change; note CodeGraph does not index XML/MSBuild targets, YAML/JSON config, DI containers, or reflection)\n",
                );
            }
            if !sym.sample_callees.is_empty() {
                out.push_str("  - **Outbound External Callees**:\n");
                for callee in &sym.sample_callees {
                    let callee_sig = callee
                        .signature
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!(": {}", cg_code_span(s)))
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "    - {} ({} line {}){}\n",
                        cg_code_span(&callee.symbol_name),
                        cg_code_span(&callee.file_path),
                        callee.line,
                        callee_sig
                    ));
                    if let Some(body) = callee
                        .body_snippet
                        .as_deref()
                        .filter(|b| !b.trim().is_empty())
                    {
                        out.push_str(&cg_fenced_block("      ", body));
                    }
                }
            }
        }
        out.push('\n');
    }

    out
}

/// Aggregated statistics for a single A/B experiment arm across recorded reviews.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewArmSummary {
    pub ab_arm: String,
    pub runs: usize,
    pub avg_total_ms: u64,
    pub avg_prepare_ms: u64,
    pub avg_finder_ms: u64,
    pub avg_challenger_ms: u64,
    pub avg_input_tokens: usize,
    pub avg_output_tokens: usize,
    pub total_cost_usd: f64,
    pub avg_cost_usd: f64,
    pub total_pass1_candidates: usize,
    pub total_confirmed_findings: usize,
    pub total_dismissed_findings: usize,
    pub overall_suppression_pct: u8,
    pub avg_exact_anchor_rate_pct: u8,
    pub avg_coverage_rate_pct: u8,
    pub gate_failures: usize,
    pub total_severity_weighted_score: usize,
    pub avg_severity_weighted_score: f64,
    pub total_addressed_findings: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall_addressed_rate_pct: Option<u8>,
    pub f05_score: f64,
    pub f1_score: f64,
    pub f2_score: f64,
}

/// Summary of a Pass-1 Finder -> Pass-2 Challenger adversarial review run.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdversarialReviewSummary {
    pub finder_agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_model: Option<String>,
    pub challenger_agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger_model: Option<String>,
    pub candidate_findings: usize,
    pub confirmed_findings: usize,
    pub dismissed_findings: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detected_author_agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed_details: Vec<DismissedReviewFinding>,
}

/// Format a consolidated GitHub PR / GitLab MR Markdown review comment from the
/// classified inventory, optional coverage report, linked spec `(spec_id, title)` list,
/// and anchored findings.
// trace:STORY-3120 | ai:antigravity
pub fn format_forge_review_markdown(
    mode: &str,
    head_ref: Option<&str>,
    inventory: &ClassifiedInventory,
    coverage: Option<&CoverageVerificationReport>,
    linked_specs: &[(String, String)],
    findings: &[RawReviewFinding],
) -> String {
    format_forge_review_markdown_with_adversarial(
        mode,
        head_ref,
        inventory,
        coverage,
        linked_specs,
        findings,
        None,
    )
}

/// Format a GitHub PR / GitLab MR Markdown review comment with optional adversarial
/// Finder -> Challenger verification summary.
// trace:STORY-3120 | ai:antigravity
pub fn format_forge_review_markdown_with_adversarial(
    mode: &str,
    head_ref: Option<&str>,
    inventory: &ClassifiedInventory,
    coverage: Option<&CoverageVerificationReport>,
    linked_specs: &[(String, String)],
    findings: &[RawReviewFinding],
    adversarial: Option<&AdversarialReviewSummary>,
) -> String {
    let mut out = String::new();
    out.push_str("## AIDA Deterministic Code Review\n\n");

    let head_short = head_ref
        .map(|h| if h.len() > 12 { &h[..12] } else { h })
        .unwrap_or("workspace");
    let inv_short = if inventory.inventory_sha256.len() > 12 {
        &inventory.inventory_sha256[..12]
    } else {
        &inventory.inventory_sha256
    };

    out.push_str(&format!(
        "- **Mode**: `{mode}` | **Head**: `{head_short}` | **Inventory SHA-256**: `{inv_short}`\n"
    ));
    out.push_str(&format!(
        "- **Reviewable files**: {} | **Excluded files**: {}\n",
        inventory.reviewable_files.len(),
        inventory.excluded_files.len()
    ));

    if let Some(cov) = coverage {
        let status_label = if cov.passed { "PASSED" } else { "INCOMPLETE" };
        out.push_str(&format!(
            "- **File coverage**: **{status_label}** ({}% — {} reviewed, {} skipped of {})\n",
            cov.coverage_rate_pct, cov.reviewed_count, cov.skipped_count, cov.total_reviewable
        ));
    }

    if let Some(adv) = adversarial {
        let finder_label = match &adv.finder_model {
            Some(m) => format!("`{}` (`{m}`)", adv.finder_agent),
            None => format!("`{}`", adv.finder_agent),
        };
        let challenger_label = match &adv.challenger_model {
            Some(m) => format!("`{}` (`{m}`)", adv.challenger_agent),
            None => format!("`{}`", adv.challenger_agent),
        };
        out.push_str(&format!(
            "- **Adversarial verification**: Finder {finder_label} → Challenger {challenger_label} — **{}** candidate(s) challenged → **{}** confirmed, **{}** dismissed as false positive(s)\n",
            adv.candidate_findings, adv.confirmed_findings, adv.dismissed_findings
        ));
        if !adv.detected_author_agents.is_empty() {
            let authors: Vec<String> = adv
                .detected_author_agents
                .iter()
                .map(|a| format!("`{a}`"))
                .collect();
            out.push_str(&format!(
                "- **Authorship separation**: Detected commit/trace author(s) {} → Reviewed by `{}`\n",
                authors.join(", "),
                adv.finder_agent
            ));
        }
    }

    if !linked_specs.is_empty() {
        let specs_str: Vec<String> = linked_specs
            .iter()
            .map(|(id, title)| format!("`{id}` ({title})"))
            .collect();
        out.push_str(&format!(
            "- **Linked AIDA specs**: {}\n",
            specs_str.join(", ")
        ));
    }
    out.push('\n');

    if findings.is_empty() {
        out.push_str("### Findings\n\nNo actionable defects reported.\n");
        return out;
    }

    let mut crit_high = 0usize;
    let mut medium = 0usize;
    let mut low = 0usize;
    for f in findings {
        match f.severity.trim().to_ascii_lowercase().as_str() {
            "critical" | "high" => crit_high += 1,
            "medium" => medium += 1,
            _ => low += 1,
        }
    }

    out.push_str(&format!(
        "### Findings ({} critical/high, {} medium, {} low)\n\n",
        crit_high, medium, low
    ));

    for f in findings {
        let loc = match (f.start_line, f.end_line) {
            (Some(s), Some(e)) if s != e => format!("{}:{s}-{e}", f.path),
            (Some(s), _) => format!("{}:{s}", f.path),
            _ => f.path.clone(),
        };
        let sev = f.severity.trim().to_ascii_uppercase();
        let cat = f.category.trim();
        out.push_str(&format!(
            "- **[{}] `{}`** (`{}`) — {}\n",
            sev,
            loc,
            cat,
            f.message.trim()
        ));
        if let Some(sugg) = f.suggestion_code.as_deref() {
            if !sugg.trim().is_empty() {
                out.push_str("  ```suggestion\n");
                for line in sugg.trim_end().lines() {
                    out.push_str("  ");
                    out.push_str(line);
                    out.push('\n');
                }
                out.push_str("  ```\n");
            }
        }
    }

    out
}

/// Convert confirmed and Pass-2 suppressed review findings plus optional review telemetry
/// into a SARIF 2.1.0 JSON document, preserving `findings_to_sarif_json_with_suppressed`'s
/// URI encoding, brace escaping, and suppression structure.
// trace:STORY-3120 | ai:antigravity
pub fn findings_to_sarif_json_with_telemetry(
    findings: &[RawReviewFinding],
    dismissed: &[DismissedReviewFinding],
    telemetry: Option<&ReviewTelemetryRecord>,
) -> serde_json::Value {
    let suppressed: Vec<(RawReviewFinding, String)> = dismissed
        .iter()
        .map(|d| (d.finding.clone(), d.dismissal_reason.clone()))
        .collect();
    let mut doc = findings_to_sarif_json_with_suppressed(findings, &suppressed);
    if let Some(results) = doc["runs"][0]["results"].as_array_mut() {
        let all_rows = findings
            .iter()
            .map(|f| (f, false))
            .chain(dismissed.iter().map(|d| (&d.finding, true)));
        for (result_obj, (f, is_dismissed)) in results.iter_mut().zip(all_rows) {
            let cat_clean = if f.category.trim().is_empty() {
                "general"
            } else {
                f.category.trim()
            };
            let anchor_status = f.anchor_status.as_deref().unwrap_or("unanchored");
            let mut props = serde_json::json!({
                "category": cat_clean,
                "severity": f.severity.trim().to_ascii_lowercase(),
                "anchorStatus": anchor_status,
                "disposition": if is_dismissed { "dismissed_by_challenger" } else { "confirmed" }
            });
            if let Some(existing) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
                props["existingCode"] = serde_json::Value::String(existing.to_string());
            }
            if let Some(suggestion) = f
                .suggestion_code
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                props["suggestionCode"] = serde_json::Value::String(suggestion.to_string());
            }
            result_obj["properties"] = props;
        }
    }
    if let Some(t) = telemetry {
        doc["runs"][0]["invocations"] = serde_json::json!([
            {
                "executionSuccessful": !t.gate_failed,
                "properties": {
                    "reviewId": t.review_id,
                    "abArm": t.ab_arm,
                    "prepareElapsedMs": t.prepare_elapsed_ms,
                    "finderElapsedMs": t.finder_elapsed_ms,
                    "challengerElapsedMs": t.challenger_elapsed_ms,
                    "verifyElapsedMs": t.verify_elapsed_ms,
                    "totalElapsedMs": t.total_elapsed_ms,
                    "estimatedInputTokens": t.estimated_input_tokens,
                    "estimatedOutputTokens": t.estimated_output_tokens,
                    "estimatedCostUsd": t.estimated_cost_usd
                }
            }
        ]);
        doc["runs"][0]["properties"] = serde_json::json!({
            "aidaTelemetry": t
        });
    }
    doc
}

/// Estimate USD cost for a review invocation based on agent, model family,
/// and input/output token counts.
// trace:STORY-3120 | ai:antigravity
pub fn estimate_review_cost_usd(
    agent: Option<&str>,
    model: Option<&str>,
    input_tokens: usize,
    output_tokens: usize,
) -> f64 {
    let (in_rate, out_rate) = crate::vendors::review_vendor_token_rates_per_1m(agent, model);
    let raw = (input_tokens as f64 / 1_000_000.0) * in_rate
        + (output_tokens as f64 / 1_000_000.0) * out_rate;
    (raw * 100_000.0).round() / 100_000.0
}

/// Resolve the A/B experiment arm label and whether `--adversarial` Pass 2 should run.
/// When running a review, labels `adversarial` and `ab-adversarial` and prefixes
/// `adversarial-` and `ab-adversarial-` enable Pass 2 by name after trimming
/// whitespace and ignoring ASCII case.
// trace:STORY-3120 | ai:antigravity
pub fn resolve_ab_arm_assignment(
    requested_arm: Option<&str>,
    pr_number: Option<u64>,
    head_ref: Option<&str>,
    inventory_sha256: &str,
    run_review: bool,
    explicit_adversarial: bool,
) -> (String, bool) {
    let cleaned = requested_arm.map(str::trim).filter(|s| !s.is_empty());
    if !run_review {
        return (
            cleaned.unwrap_or("prepare-only").to_string(),
            explicit_adversarial,
        );
    }
    if let Some(arm) = cleaned {
        if arm.eq_ignore_ascii_case("auto") {
            if explicit_adversarial {
                return ("ab-adversarial".to_string(), true);
            }
            let bucket_is_odd = if let Some(pr) = pr_number {
                pr % 2 == 1
            } else {
                let seed = head_ref
                    .filter(|h| !h.is_empty())
                    .unwrap_or(inventory_sha256);
                seed.bytes().next().unwrap_or(0) % 2 == 1
            };
            return if bucket_is_odd {
                ("ab-adversarial".to_string(), true)
            } else {
                ("ab-single-pass".to_string(), false)
            };
        }
        // trace:TASK-3616 | ai:claude
        // trace:TASK-3672 | ai:codex
        // trace:BUG-2832 | ai:codex
        let normalized_arm = arm.to_ascii_lowercase();
        let named_adversarial = matches!(normalized_arm.as_str(), "adversarial" | "ab-adversarial")
            || normalized_arm.starts_with("adversarial-")
            || normalized_arm.starts_with("ab-adversarial-");
        let adv = explicit_adversarial || named_adversarial;
        return (arm.to_string(), adv);
    }
    if explicit_adversarial {
        ("adversarial".to_string(), true)
    } else {
        ("single-pass".to_string(), false)
    }
}

/// Compute ReviewBench-aligned severity-weighted defect signal (`10*critical + 5*high + 2*medium + 1*low`).
// trace:STORY-3120 | ai:antigravity
pub fn compute_severity_weighted_score(
    critical: usize,
    high: usize,
    medium: usize,
    low: usize,
) -> usize {
    critical * 10 + high * 5 + medium * 2 + low
}

/// Compute the generalized F_beta score (`beta = 0.5` for precision-weighted, `beta = 1.0` for F1,
/// `beta = 2.0` for recall-weighted) given `precision` and `recall` in `[0.0, 1.0]`.
// trace:STORY-3120 | ai:antigravity
pub fn compute_f_beta_score(precision: f64, recall: f64, beta: f64) -> f64 {
    let p = precision.clamp(0.0, 1.0);
    let r = recall.clamp(0.0, 1.0);
    if p <= 0.0 || r <= 0.0 {
        return 0.0;
    }
    let b2 = beta * beta;
    let denom = b2 * p + r;
    if denom <= 0.0 {
        return 0.0;
    }
    let raw = (1.0 + b2) * (p * r) / denom;
    (raw * 10_000.0).round() / 10_000.0
}

/// Evaluate how many snippet-bearing confirmed findings have been addressed in the current file
/// contents returned by `read_current_file`. Returns `(addressed_count, evaluable_count, addressed_rate_pct)`.
// trace:STORY-3120 | ai:antigravity
pub fn compute_addressed_findings_with<F>(
    findings: &[RawReviewFinding],
    mut read_current_file: F,
) -> (usize, usize, Option<u8>)
where
    F: FnMut(&str) -> Option<String>,
{
    let mut addressed = 0usize;
    let mut evaluable = 0usize;

    for f in findings {
        let Some(existing) = f.existing_code.as_deref() else {
            continue;
        };
        let trimmed_existing = existing.trim();
        if trimmed_existing.is_empty() {
            continue;
        }
        match read_current_file(&f.path) {
            Some(current_body) => {
                evaluable += 1;
                let still_has_defect =
                    anchor_snippet_lines(&current_body, trimmed_existing, f.start_line).is_some();
                if !still_has_defect {
                    addressed += 1;
                } else if let Some(sugg) = f.suggestion_code.as_deref() {
                    let trimmed_sugg = sugg.trim();
                    if !trimmed_sugg.is_empty()
                        && trimmed_sugg != trimmed_existing
                        && anchor_snippet_lines(&current_body, trimmed_sugg, f.start_line).is_some()
                    {
                        addressed += 1;
                    }
                }
            }
            None => continue,
        }
    }

    let rate = if evaluable > 0 {
        Some(((addressed * 100) / evaluable).min(100) as u8)
    } else {
        None
    };
    (addressed, evaluable, rate)
}

/// Extract confirmed `RawReviewFinding` entries from a SARIF 2.1.0 JSON document so
/// `--telemetry-report` can compute live Online Addressed Rate against current repository files.
// trace:STORY-3120 | ai:antigravity
pub fn extract_confirmed_findings_from_sarif(sarif: &serde_json::Value) -> Vec<RawReviewFinding> {
    let mut out = Vec::new();
    let Some(results) = sarif
        .get("runs")
        .and_then(|r| r.get(0))
        .and_then(|r0| r0.get("results"))
        .and_then(|res| res.as_array())
    else {
        return out;
    };

    for item in results {
        if item
            .get("suppressions")
            .and_then(|s| s.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            continue;
        }
        let props = item.get("properties");
        if props
            .and_then(|p| p.get("disposition"))
            .and_then(|d| d.as_str())
            == Some("dismissed_by_challenger")
        {
            continue;
        }
        let path = decode_sarif_artifact_uri(
            item.get("locations")
                .and_then(|l| l.get(0))
                .and_then(|l0| l0.get("physicalLocation"))
                .and_then(|pl| pl.get("artifactLocation"))
                .and_then(|al| al.get("uri"))
                .and_then(|u| u.as_str())
                .unwrap_or(""),
        );
        if path.is_empty() {
            continue;
        }
        let region = item
            .get("locations")
            .and_then(|l| l.get(0))
            .and_then(|l0| l0.get("physicalLocation"))
            .and_then(|pl| pl.get("region"));
        let start_line = region
            .and_then(|r| r.get("startLine"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);
        let end_line = region
            .and_then(|r| r.get("endLine"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);
        let category = props
            .and_then(|p| p.get("category"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                item.get("ruleId")
                    .and_then(|r| r.as_str())
                    .map(|r| {
                        r.strip_prefix("aida/review/")
                            .or_else(|| r.strip_prefix("aida/"))
                            .unwrap_or(r)
                    })
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("general")
            .to_string();
        let severity = props
            .and_then(|p| p.get("severity"))
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| match item.get("level").and_then(|l| l.as_str()) {
                Some("error") => "high",
                Some("warning") => "medium",
                Some("note") => "low",
                _ => "medium",
            })
            .to_string();
        let anchor_status = props
            .and_then(|p| p.get("anchorStatus"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let existing_code = props
            .and_then(|p| p.get("existingCode"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let suggestion_code = props
            .and_then(|p| p.get("suggestionCode"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                item.get("fixes")
                    .and_then(|f| f.get(0))
                    .and_then(|f0| f0.get("artifactChanges"))
                    .and_then(|ac| ac.get(0))
                    .and_then(|ac0| ac0.get("replacements"))
                    .and_then(|rp| rp.get(0))
                    .and_then(|rp0| rp0.get("insertedContent"))
                    .and_then(|ic| ic.get("text"))
                    .and_then(|t| t.as_str())
                    .map(|s| s.strip_suffix('\n').unwrap_or(s).to_string())
            });
        let message = item
            .get("message")
            .and_then(|m| m.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();

        out.push(RawReviewFinding {
            path,
            severity,
            category,
            message,
            existing_code,
            suggestion_code,
            start_line,
            end_line,
            resolved_span: match (start_line, end_line) {
                (Some(s), Some(e)) => Some(AnchoredSpan {
                    start_line: s,
                    end_line: e,
                    match_kind: anchor_status.clone().unwrap_or_else(|| "exact".to_string()),
                }),
                _ => None,
            },
            anchor_status,
        });
    }
    out
}

/// One SARIF result extracted for interactive triage (including both confirmed and
/// suppressed/refuted results, keyed by its original index in `runs[0].results`).
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SarifWorkbenchEntry {
    pub sarif_result_index: usize,
    pub rule_id: String,
    pub finding: RawReviewFinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppressed_reason: Option<String>,
    #[serde(default)]
    pub refuted_by_challenger: bool,
}

/// Extract ALL results (confirmed AND suppressed/refuted) from a SARIF 2.1.0 document
/// for interactive triage in `aida review ui`.
// trace:STORY-3120 | ai:antigravity
pub fn extract_all_findings_from_sarif(sarif: &serde_json::Value) -> Vec<SarifWorkbenchEntry> {
    let mut out = Vec::new();
    let Some(results) = sarif
        .get("runs")
        .and_then(|r| r.get(0))
        .and_then(|r0| r0.get("results"))
        .and_then(|res| res.as_array())
    else {
        return out;
    };
    for (idx, item) in results.iter().enumerate() {
        let props = item.get("properties");
        let path = decode_sarif_artifact_uri(
            item.get("locations")
                .and_then(|l| l.get(0))
                .and_then(|l0| l0.get("physicalLocation"))
                .and_then(|pl| pl.get("artifactLocation"))
                .and_then(|al| al.get("uri"))
                .and_then(|u| u.as_str())
                .unwrap_or(""),
        );
        if path.is_empty() {
            continue;
        }
        let region = item
            .get("locations")
            .and_then(|l| l.get(0))
            .and_then(|l0| l0.get("physicalLocation"))
            .and_then(|pl| pl.get("region"));
        let start_line = region
            .and_then(|r| r.get("startLine"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);
        let end_line = region
            .and_then(|r| r.get("endLine"))
            .and_then(|v| v.as_u64())
            .map(|v| v as usize);
        let rule_id = item
            .get("ruleId")
            .and_then(|r| r.as_str())
            .unwrap_or("aida/review/general")
            .to_string();
        let category = props
            .and_then(|p| p.get("category"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                let r = rule_id.as_str();
                let stripped = r
                    .strip_prefix("aida/review/")
                    .or_else(|| r.strip_prefix("aida/"))
                    .unwrap_or(r);
                (!stripped.is_empty()).then_some(stripped)
            })
            .unwrap_or("general")
            .to_string();
        let severity = props
            .and_then(|p| p.get("severity"))
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| match item.get("level").and_then(|l| l.as_str()) {
                Some("error") => "high",
                Some("warning") => "medium",
                Some("note") => "low",
                _ => "medium",
            })
            .to_string();
        let anchor_status = props
            .and_then(|p| p.get("anchorStatus"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let existing_code = props
            .and_then(|p| p.get("existingCode"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let suggestion_code = props
            .and_then(|p| p.get("suggestionCode"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                item.get("fixes")
                    .and_then(|f| f.get(0))
                    .and_then(|f0| f0.get("artifactChanges"))
                    .and_then(|ac| ac.get(0))
                    .and_then(|ac0| ac0.get("replacements"))
                    .and_then(|rp| rp.get(0))
                    .and_then(|rp0| rp0.get("insertedContent"))
                    .and_then(|ic| ic.get("text"))
                    .and_then(|t| t.as_str())
                    .map(|s| s.strip_suffix('\n').unwrap_or(s).to_string())
            });
        let message = item
            .get("message")
            .and_then(|m| m.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();

        let sup_justification = item
            .get("suppressions")
            .and_then(|s| s.as_array())
            .and_then(|arr| arr.first())
            .map(|s0| {
                s0.get("justification")
                    .and_then(|j| j.as_str())
                    .unwrap_or("suppressed")
                    .to_string()
            });
        let is_challenger_prop = props
            .and_then(|p| p.get("disposition"))
            .and_then(|d| d.as_str())
            == Some("dismissed_by_challenger");
        let suppressed_reason = sup_justification.or_else(|| {
            is_challenger_prop.then(|| {
                props
                    .and_then(|p| p.get("dismissalReason"))
                    .and_then(|r| r.as_str())
                    .unwrap_or("refuted by challenger")
                    .to_string()
            })
        });
        let refuted_by_challenger = is_challenger_prop
            || suppressed_reason
                .as_deref()
                .is_some_and(|r| r.to_ascii_lowercase().contains("challenger"));

        out.push(SarifWorkbenchEntry {
            sarif_result_index: idx,
            rule_id,
            finding: RawReviewFinding {
                path,
                severity,
                category,
                message,
                existing_code,
                suggestion_code,
                start_line,
                end_line,
                resolved_span: match (start_line, end_line) {
                    (Some(s), Some(e)) => Some(AnchoredSpan {
                        start_line: s,
                        end_line: e,
                        match_kind: anchor_status.clone().unwrap_or_else(|| "exact".to_string()),
                    }),
                    _ => None,
                },
                anchor_status,
            },
            suppressed_reason,
            refuted_by_challenger,
        });
    }
    out
}

/// Apply interactive triage state (proposed/edited fixes, dismissals, reopenings, updated spans)
/// back onto the original SARIF 2.1.0 document, preserving untouched SARIF metadata.
// trace:STORY-3120 | ai:antigravity
pub fn apply_triage_to_sarif(
    sarif: &serde_json::Value,
    entries: &[SarifWorkbenchEntry],
) -> serde_json::Value {
    let mut doc = sarif.clone();
    let Some(results) = doc
        .get_mut("runs")
        .and_then(|r| r.get_mut(0))
        .and_then(|r0| r0.get_mut("results"))
        .and_then(|res| res.as_array_mut())
    else {
        return doc;
    };

    for entry in entries {
        let Some(item) = results.get_mut(entry.sarif_result_index) else {
            continue;
        };
        let f = &entry.finding;
        let (start_line, end_line) = match &f.resolved_span {
            Some(span) => (
                span.start_line.max(1),
                span.end_line.max(span.start_line.max(1)),
            ),
            None => (
                f.start_line.unwrap_or(1).max(1),
                f.end_line.unwrap_or(f.start_line.unwrap_or(1)).max(1),
            ),
        };
        let uri = item
            .get("locations")
            .and_then(|l| l.get(0))
            .and_then(|l0| l0.get("physicalLocation"))
            .and_then(|pl| pl.get("artifactLocation"))
            .and_then(|al| al.get("uri"))
            .and_then(|u| u.as_str())
            .unwrap_or(&f.path)
            .to_string();

        if let Some(region) = item
            .get_mut("locations")
            .and_then(|l| l.get_mut(0))
            .and_then(|l0| l0.get_mut("physicalLocation"))
            .and_then(|pl| pl.get_mut("region"))
            .and_then(|r| r.as_object_mut())
        {
            region.insert("startLine".to_string(), serde_json::json!(start_line));
            region.insert("endLine".to_string(), serde_json::json!(end_line));
        }

        if let Some(obj) = item.as_object_mut() {
            if let Some(reason) = entry
                .suppressed_reason
                .as_deref()
                .filter(|r| !r.trim().is_empty())
            {
                obj.insert(
                    "suppressions".to_string(),
                    serde_json::json!([{
                        "kind": "inSource",
                        "status": "accepted",
                        "justification": sarif_message_text(reason),
                    }]),
                );
            } else {
                obj.remove("suppressions");
            }

            if entry.suppressed_reason.is_none() {
                if let Some(suggestion) = f
                    .suggestion_code
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    let cat = if f.category.trim().is_empty() {
                        "general"
                    } else {
                        f.category.trim()
                    };
                    obj.insert(
                        "fixes".to_string(),
                        sarif_fixes_for_finding(&uri, start_line, end_line, cat, suggestion),
                    );
                } else {
                    obj.remove("fixes");
                }
            } else {
                obj.remove("fixes");
            }

            let props = obj
                .entry("properties".to_string())
                .or_insert_with(|| serde_json::json!({}));
            if let Some(p) = props.as_object_mut() {
                if let Some(existing) = &f.existing_code {
                    p.insert("existingCode".to_string(), serde_json::json!(existing));
                }
                if let Some(suggestion) = f
                    .suggestion_code
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    p.insert("suggestionCode".to_string(), serde_json::json!(suggestion));
                } else {
                    p.remove("suggestionCode");
                }
                if let Some(anchor) = &f.anchor_status {
                    p.insert("anchorStatus".to_string(), serde_json::json!(anchor));
                }
                if entry.suppressed_reason.is_none() {
                    p.remove("disposition");
                }
            }
        }
    }
    doc
}

/// Build a SARIF 2.1.0 §3.55 `fixes` array for a single anchored finding with a proposed fix.
// trace:STORY-3120 | ai:antigravity
pub fn sarif_fixes_for_finding(
    uri: &str,
    start_line: usize,
    end_line: usize,
    category: &str,
    suggestion: &str,
) -> serde_json::Value {
    let mut inserted = suggestion.to_string();
    if !inserted.ends_with('\n') {
        inserted.push('\n');
    }
    serde_json::json!([
        {
            "description": {
                "text": sarif_message_text(&format!("Proposed fix for {category} finding"))
            },
            "artifactChanges": [
                {
                    "artifactLocation": {
                        "uri": uri,
                        "uriBaseId": "%SRCROOT%"
                    },
                    "replacements": [
                        {
                            "deletedRegion": {
                                "startLine": start_line.max(1),
                                "endLine": end_line.max(start_line.max(1))
                            },
                            "insertedContent": {
                                "text": inserted
                            }
                        }
                    ]
                }
            ]
        }
    ])
}

/// Percent-decode a SARIF `artifactLocation.uri` back to a repo-relative UTF-8 path.
fn decode_sarif_artifact_uri(uri: &str) -> String {
    let bytes = uri.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| uri.to_string())
}

/// A proposed replacement fix for one confirmed finding, returned by the confined fix-proposal pass.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedFix {
    /// 1-based index into the confirmed findings slice supplied to the fix pass.
    pub index: usize,
    /// Verbatim lines from the target file that `replacement_code` replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_code: Option<String>,
    /// Drop-in replacement lines for `existing_code` (or the finding's anchored span).
    pub replacement_code: String,
    /// Brief rationale explaining how the replacement resolves the defect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
}

/// Diagnostic explaining why a proposed fix was rejected during deterministic validation.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedFixProposal {
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub reason: String,
}

/// Result of deterministically validating and attaching proposed fixes to confirmed findings.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixApplicationSummary {
    pub applied: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<RejectedFixProposal>,
}

#[derive(Deserialize)]
struct ProposedFixesEnvelope {
    fixes: Vec<ProposedFix>,
}

/// Parse JSON output from a confined fix-proposal runner (`{"fixes":[...]}` or a bare array).
// trace:STORY-3120 | ai:antigravity
pub fn parse_proposed_fixes_json(raw: &str) -> Result<Vec<ProposedFix>, String> {
    let trimmed = raw.trim();
    let cleaned = if let Some(fenced) = trimmed.strip_prefix("```") {
        let (_lang, body) = fenced.split_once('\n').unwrap_or(("", fenced));
        body.trim_end().strip_suffix("```").unwrap_or(body).trim()
    } else {
        trimmed
    };
    if let Ok(env) = serde_json::from_str::<ProposedFixesEnvelope>(cleaned) {
        return Ok(env.fixes);
    }
    if let Ok(list) = serde_json::from_str::<Vec<ProposedFix>>(cleaned) {
        return Ok(list);
    }
    if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
        if start < end {
            let slice = &cleaned[start..=end];
            if let Ok(env) = serde_json::from_str::<ProposedFixesEnvelope>(slice) {
                return Ok(env.fixes);
            }
        }
    }
    if let (Some(start), Some(end)) = (cleaned.find('['), cleaned.rfind(']')) {
        if start < end {
            let slice = &cleaned[start..=end];
            if let Ok(list) = serde_json::from_str::<Vec<ProposedFix>>(slice) {
                return Ok(list);
            }
        }
    }
    Err("could not parse proposed fixes JSON (expected {\"fixes\":[...]})".to_string())
}

/// Deterministically validate proposed fixes against target file contents and attach valid
/// `suggestion_code` (and re-anchored `resolved_span` / `existing_code`) to `findings`.
///
/// Rejects out-of-range indices, empty or no-op replacements, missing target files, and
/// `existing_code` snippets that do not anchor in the target file.
// trace:STORY-3120 | ai:antigravity
pub fn apply_proposed_fixes_to_findings<F>(
    findings: &mut [RawReviewFinding],
    proposals: &[ProposedFix],
    mut read_file: F,
) -> FixApplicationSummary
where
    F: FnMut(&str) -> Option<String>,
{
    let mut summary = FixApplicationSummary::default();
    let mut seen_indices = BTreeSet::new();

    for proposal in proposals {
        if proposal.index == 0 || proposal.index > findings.len() {
            summary.rejected.push(RejectedFixProposal {
                index: proposal.index,
                path: None,
                reason: format!(
                    "finding index {} out of range (1..={})",
                    proposal.index,
                    findings.len()
                ),
            });
            continue;
        }
        if !seen_indices.insert(proposal.index) {
            summary.rejected.push(RejectedFixProposal {
                index: proposal.index,
                path: Some(findings[proposal.index - 1].path.clone()),
                reason: "duplicate fix proposal for the same finding index".to_string(),
            });
            continue;
        }
        let finding = &mut findings[proposal.index - 1];
        if proposal.replacement_code.trim().is_empty() {
            summary.rejected.push(RejectedFixProposal {
                index: proposal.index,
                path: Some(finding.path.clone()),
                reason: "replacement_code is empty".to_string(),
            });
            continue;
        }
        let Some(content) = read_file(&finding.path) else {
            summary.rejected.push(RejectedFixProposal {
                index: proposal.index,
                path: Some(finding.path.clone()),
                reason: "target file content unavailable at reviewed revision".to_string(),
            });
            continue;
        };
        let file_lines: Vec<&str> = content.lines().collect();
        let candidate_existing = proposal
            .existing_code
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                finding
                    .existing_code
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            });

        let hint_line = finding
            .resolved_span
            .as_ref()
            .map(|s| s.start_line)
            .or(finding.start_line);
        let resolved = if let Some(snippet) = candidate_existing {
            match anchor_snippet_lines(&content, snippet, hint_line) {
                Some(span) => span,
                None => {
                    summary.rejected.push(RejectedFixProposal {
                        index: proposal.index,
                        path: Some(finding.path.clone()),
                        reason: "existing_code snippet did not match target file".to_string(),
                    });
                    continue;
                }
            }
        } else if let Some(span) = finding.resolved_span.clone() {
            if span.start_line == 0
                || span.end_line < span.start_line
                || span.end_line > file_lines.len()
            {
                summary.rejected.push(RejectedFixProposal {
                    index: proposal.index,
                    path: Some(finding.path.clone()),
                    reason: format!(
                        "finding span L{}-L{} is out of bounds for file ({} lines)",
                        span.start_line,
                        span.end_line,
                        file_lines.len()
                    ),
                });
                continue;
            }
            span
        } else {
            summary.rejected.push(RejectedFixProposal {
                index: proposal.index,
                path: Some(finding.path.clone()),
                reason: "proposal lacked existing_code and finding has no anchored line span"
                    .to_string(),
            });
            continue;
        };

        let original_slice = file_lines[resolved.start_line - 1..resolved.end_line].join("\n");
        let replacement_norm = proposal
            .replacement_code
            .strip_suffix('\n')
            .unwrap_or(&proposal.replacement_code);
        if replacement_norm == original_slice {
            summary.rejected.push(RejectedFixProposal {
                index: proposal.index,
                path: Some(finding.path.clone()),
                reason: "proposed replacement is identical to existing lines (no-op)".to_string(),
            });
            continue;
        }

        finding.existing_code = Some(original_slice);
        finding.suggestion_code = Some(replacement_norm.to_string());
        finding.start_line = Some(resolved.start_line);
        finding.end_line = Some(resolved.end_line);
        finding.anchor_status = Some(resolved.match_kind.clone());
        finding.resolved_span = Some(resolved);
        summary.applied += 1;
    }

    summary
}

/// Merge updated `suggestion_code` (and anchored line spans) from `findings` into an existing
/// SARIF 2.1.0 JSON document, attaching standard SARIF §3.55 `fixes` and `properties.suggestionCode`
/// to matching confirmed results while preserving suppressed results, rules, and invocations.
// trace:STORY-3120 | ai:antigravity
pub fn merge_fixes_into_sarif(
    sarif: &serde_json::Value,
    findings: &[RawReviewFinding],
) -> serde_json::Value {
    let mut doc = sarif.clone();
    let Some(results) = doc
        .get_mut("runs")
        .and_then(|r| r.get_mut(0))
        .and_then(|r0| r0.get_mut("results"))
        .and_then(|res| res.as_array_mut())
    else {
        return doc;
    };

    let mut confirmed_idx = 0usize;
    for item in results.iter_mut() {
        let is_suppressed = item
            .get("suppressions")
            .and_then(|s| s.as_array())
            .is_some_and(|a| !a.is_empty());
        let is_dismissed = item
            .get("properties")
            .and_then(|p| p.get("disposition"))
            .and_then(|d| d.as_str())
            == Some("dismissed_by_challenger");
        let has_uri = item
            .get("locations")
            .and_then(|l| l.get(0))
            .and_then(|l0| l0.get("physicalLocation"))
            .and_then(|pl| pl.get("artifactLocation"))
            .and_then(|al| al.get("uri"))
            .and_then(|u| u.as_str())
            .is_some_and(|s| !s.is_empty());
        if is_suppressed || is_dismissed || !has_uri {
            continue;
        }
        let Some(f) = findings.get(confirmed_idx) else {
            break;
        };
        confirmed_idx += 1;

        let Some(suggestion) = f
            .suggestion_code
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let (start_line, end_line) = match &f.resolved_span {
            Some(span) => (
                span.start_line.max(1),
                span.end_line.max(span.start_line.max(1)),
            ),
            None => (
                f.start_line.unwrap_or(1).max(1),
                f.end_line.unwrap_or(f.start_line.unwrap_or(1)).max(1),
            ),
        };
        let uri = item
            .get("locations")
            .and_then(|l| l.get(0))
            .and_then(|l0| l0.get("physicalLocation"))
            .and_then(|pl| pl.get("artifactLocation"))
            .and_then(|al| al.get("uri"))
            .and_then(|u| u.as_str())
            .unwrap_or(&f.path)
            .to_string();
        let cat = if f.category.trim().is_empty() {
            "general"
        } else {
            f.category.trim()
        };

        if let Some(region) = item
            .get_mut("locations")
            .and_then(|l| l.get_mut(0))
            .and_then(|l0| l0.get_mut("physicalLocation"))
            .and_then(|pl| pl.get_mut("region"))
            .and_then(|r| r.as_object_mut())
        {
            region.insert("startLine".to_string(), serde_json::json!(start_line));
            region.insert("endLine".to_string(), serde_json::json!(end_line));
        }

        if let Some(msg) = item
            .get_mut("message")
            .and_then(|m| m.get_mut("text"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
        {
            if !msg.contains("Suggested fix:") {
                let updated = format!("{msg}\n\nSuggested fix:\n{}", suggestion.trim());
                item["message"]["text"] = serde_json::Value::String(sarif_message_text(&updated));
            }
        }

        if !item.get("properties").is_some_and(|p| p.is_object()) {
            item["properties"] = serde_json::json!({});
        }
        if let Some(props) = item.get_mut("properties").and_then(|p| p.as_object_mut()) {
            props.insert(
                "suggestionCode".to_string(),
                serde_json::Value::String(suggestion.to_string()),
            );
            if let Some(existing) = f.existing_code.as_deref().filter(|s| !s.trim().is_empty()) {
                props.insert(
                    "existingCode".to_string(),
                    serde_json::Value::String(existing.to_string()),
                );
            }
        }

        item["fixes"] = sarif_fixes_for_finding(&uri, start_line, end_line, cat, suggestion);
    }

    doc
}

/// Render a standard unified diff (`.patch`) for all findings carrying an anchored `suggestion_code`.
///
/// Multiple non-overlapping fixes in the same file are emitted in ascending line order with
/// 3 lines of surrounding context. Overlapping spans on the same file are skipped deterministically
/// so the output always applies cleanly with `git apply`.
// trace:STORY-3120 | ai:antigravity
pub fn render_unified_patch_for_fixes<F>(findings: &[RawReviewFinding], mut read_file: F) -> String
where
    F: FnMut(&str) -> Option<String>,
{
    const CTX: usize = 3;
    let mut by_file: BTreeMap<&str, Vec<(usize, usize, &str)>> = BTreeMap::new();
    for f in findings {
        let Some(suggestion) = f
            .suggestion_code
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let Some(span) = &f.resolved_span else {
            continue;
        };
        if span.start_line == 0 || span.end_line < span.start_line {
            continue;
        }
        by_file.entry(f.path.as_str()).or_default().push((
            span.start_line,
            span.end_line,
            suggestion,
        ));
    }

    let mut patch = String::new();
    for (path, mut edits) in by_file {
        let Some(content) = read_file(path) else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        edits.sort_by_key(|(s, e, _)| (*s, *e));

        // Filter out out-of-bounds and overlapping edits so the resulting patch is always valid.
        let mut non_overlapping: Vec<(usize, usize, &str)> = Vec::new();
        let mut last_end = 0usize;
        for (s, e, rep) in edits {
            if e > lines.len() || s <= last_end {
                continue;
            }
            last_end = e;
            non_overlapping.push((s, e, rep));
        }
        if non_overlapping.is_empty() {
            continue;
        }

        patch.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
        let mut line_delta: isize = 0;

        // Group edits whose 3-line context windows touch or overlap into a single hunk.
        let mut i = 0;
        while i < non_overlapping.len() {
            let group_start = i;
            let mut group_end = i;
            while group_end + 1 < non_overlapping.len() {
                let (_, prev_e, _) = non_overlapping[group_end];
                let (next_s, _, _) = non_overlapping[group_end + 1];
                if next_s <= prev_e + CTX * 2 + 1 {
                    group_end += 1;
                } else {
                    break;
                }
            }
            let hunk_old_start = non_overlapping[group_start].0.saturating_sub(CTX).max(1);
            let hunk_old_end = (non_overlapping[group_end].1 + CTX).min(lines.len());
            let hunk_new_start = ((hunk_old_start as isize) + line_delta).max(1) as usize;

            let mut hunk_body = String::new();
            let mut old_count = 0usize;
            let mut new_count = 0usize;
            let mut cursor = hunk_old_start;

            for &(s, e, rep) in &non_overlapping[group_start..=group_end] {
                while cursor < s {
                    hunk_body.push(' ');
                    hunk_body.push_str(lines[cursor - 1]);
                    hunk_body.push('\n');
                    old_count += 1;
                    new_count += 1;
                    cursor += 1;
                }
                for ln in s..=e {
                    hunk_body.push('-');
                    hunk_body.push_str(lines[ln - 1]);
                    hunk_body.push('\n');
                    old_count += 1;
                }
                let rep_trimmed = rep.strip_suffix('\n').unwrap_or(rep);
                for rep_line in rep_trimmed.split('\n') {
                    hunk_body.push('+');
                    hunk_body.push_str(rep_line);
                    hunk_body.push('\n');
                    new_count += 1;
                }
                cursor = e + 1;
            }
            while cursor <= hunk_old_end {
                hunk_body.push(' ');
                hunk_body.push_str(lines[cursor - 1]);
                hunk_body.push('\n');
                old_count += 1;
                new_count += 1;
                cursor += 1;
            }

            line_delta += (new_count as isize) - (old_count as isize);
            patch.push_str(&format!(
                "@@ -{hunk_old_start},{old_count} +{hunk_new_start},{new_count} @@\n{hunk_body}"
            ));
            i = group_end + 1;
        }
    }
    patch
}

/// Aggregate a slice of `ReviewTelemetryRecord` entries by `ab_arm` for A/B comparison.
// trace:STORY-3120 | ai:antigravity
pub fn summarize_review_telemetry_by_arm(
    records: &[ReviewTelemetryRecord],
) -> Vec<ReviewArmSummary> {
    let mut grouped: BTreeMap<String, Vec<&ReviewTelemetryRecord>> = BTreeMap::new();
    for r in records {
        grouped.entry(r.ab_arm.clone()).or_default().push(r);
    }

    let mut summaries = Vec::with_capacity(grouped.len());
    for (arm, rows) in grouped {
        let n = rows.len();
        if n == 0 {
            continue;
        }
        let sum_total_ms: u64 = rows.iter().map(|r| r.total_elapsed_ms).sum();
        let sum_prepare_ms: u64 = rows.iter().map(|r| r.prepare_elapsed_ms).sum();
        let sum_finder_ms: u64 = rows.iter().map(|r| r.finder_elapsed_ms).sum();
        let sum_challenger_ms: u64 = rows.iter().map(|r| r.challenger_elapsed_ms).sum();
        let sum_in_tok: usize = rows.iter().map(|r| r.estimated_input_tokens).sum();
        let sum_out_tok: usize = rows.iter().map(|r| r.estimated_output_tokens).sum();
        let total_cost: f64 = rows.iter().map(|r| r.estimated_cost_usd).sum();
        let total_candidates: usize = rows.iter().map(|r| r.pass1_candidate_findings).sum();
        let total_confirmed: usize = rows.iter().map(|r| r.confirmed_findings).sum();
        let total_dismissed: usize = rows.iter().map(|r| r.dismissed_findings).sum();
        let overall_suppression_pct = if total_candidates > 0 {
            ((total_dismissed * 100) / total_candidates).min(100) as u8
        } else {
            0
        };
        let sum_anchor_pct: usize = rows.iter().map(|r| r.exact_anchor_rate_pct as usize).sum();
        let avg_exact_anchor_rate_pct = (sum_anchor_pct / n) as u8;
        let mut cov_sum = 0usize;
        let mut cov_cnt = 0usize;
        for r in &rows {
            if let Some(c) = r.coverage_rate_pct {
                cov_sum += c as usize;
                cov_cnt += 1;
            }
        }
        let avg_cov = if cov_cnt > 0 {
            (cov_sum / cov_cnt) as u8
        } else {
            100
        };
        let gate_failures = rows.iter().filter(|r| r.gate_failed).count();

        let total_severity_weighted_score: usize = rows
            .iter()
            .map(|r| {
                if r.severity_weighted_score > 0 {
                    r.severity_weighted_score
                } else {
                    compute_severity_weighted_score(
                        r.critical_count,
                        r.high_count,
                        r.medium_count,
                        r.low_count,
                    )
                }
            })
            .sum();
        let avg_severity_weighted_score =
            ((total_severity_weighted_score as f64 / (n as f64)) * 100.0).round() / 100.0;

        let total_addressed_findings: usize =
            rows.iter().filter_map(|r| r.addressed_findings).sum();
        let mut addressed_pct_sum = 0usize;
        let mut addressed_pct_cnt = 0usize;
        for r in &rows {
            if let Some(pct) = r.addressed_rate_pct {
                addressed_pct_sum += pct as usize;
                addressed_pct_cnt += 1;
            }
        }
        let overall_addressed_rate_pct = if addressed_pct_cnt > 0 {
            Some((addressed_pct_sum / addressed_pct_cnt).min(100) as u8)
        } else {
            None
        };

        let precision_proxy = match overall_addressed_rate_pct {
            Some(pct) if pct > 0 => (pct as f64) / 100.0,
            _ => (avg_exact_anchor_rate_pct as f64) / 100.0,
        };
        let recall_proxy = (avg_cov as f64) / 100.0;
        let f05_score = compute_f_beta_score(precision_proxy, recall_proxy, 0.5);
        let f1_score = compute_f_beta_score(precision_proxy, recall_proxy, 1.0);
        let f2_score = compute_f_beta_score(precision_proxy, recall_proxy, 2.0);

        summaries.push(ReviewArmSummary {
            ab_arm: arm,
            runs: n,
            avg_total_ms: sum_total_ms / (n as u64),
            avg_prepare_ms: sum_prepare_ms / (n as u64),
            avg_finder_ms: sum_finder_ms / (n as u64),
            avg_challenger_ms: sum_challenger_ms / (n as u64),
            avg_input_tokens: sum_in_tok / n,
            avg_output_tokens: sum_out_tok / n,
            total_cost_usd: (total_cost * 100_000.0).round() / 100_000.0,
            avg_cost_usd: ((total_cost / (n as f64)) * 100_000.0).round() / 100_000.0,
            total_pass1_candidates: total_candidates,
            total_confirmed_findings: total_confirmed,
            total_dismissed_findings: total_dismissed,
            overall_suppression_pct,
            avg_exact_anchor_rate_pct,
            avg_coverage_rate_pct: avg_cov,
            gate_failures,
            total_severity_weighted_score,
            avg_severity_weighted_score,
            total_addressed_findings,
            overall_addressed_rate_pct,
            f05_score,
            f1_score,
            f2_score,
        });
    }
    summaries
}

/// Format an A/B telemetry comparison report in Markdown from recorded review telemetry rows.
// trace:STORY-3120 | ai:antigravity
pub fn format_review_telemetry_report_markdown(records: &[ReviewTelemetryRecord]) -> String {
    let mut out = String::new();
    out.push_str("# AIDA Code Review Telemetry & A/B Comparison Report\n\n");
    out.push_str(&format!(
        "- **Total recorded review runs**: {}\n\n",
        records.len()
    ));
    if records.is_empty() {
        out.push_str(
            "No review telemetry records found in `.aida/review-telemetry/reviews.jsonl`.\n",
        );
        return out;
    }

    let summaries = summarize_review_telemetry_by_arm(records);
    out.push_str("## A/B Arm Summary\n\n");
    out.push_str("Challenger prompt and response byte figures are estimates.\n\n");
    out.push_str("| A/B Arm | Runs | Avg Total (ms) | Avg Finder / Challenger (ms) | Avg Tokens (in/out) | Avg Cost ($) | Candidates → Confirmed (Dismissed %) | Sev-Weighted Score | Addressed Rate | F0.5 / F1 / F2 | Exact Anchor % | Avg Coverage % |\n");
    out.push_str("| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |\n");
    for s in &summaries {
        let addressed_str = match s.overall_addressed_rate_pct {
            Some(pct) => format!("{pct}% ({})", s.total_addressed_findings),
            None => "n/a".to_string(),
        };
        out.push_str(&format!(
            "| {} | {} | {} ms | {} / {} ms | {} / {} | ${:.4} | {} → {} ({}% suppressed) | {:.1} (total {}) | {} | {:.2} / {:.2} / {:.2} | {}% | {}% |\n",
            cg_code_span(&s.ab_arm),
            s.runs,
            s.avg_total_ms,
            s.avg_finder_ms,
            s.avg_challenger_ms,
            s.avg_input_tokens,
            s.avg_output_tokens,
            s.avg_cost_usd,
            s.total_pass1_candidates,
            s.total_confirmed_findings,
            s.overall_suppression_pct,
            s.avg_severity_weighted_score,
            s.total_severity_weighted_score,
            addressed_str,
            s.f05_score,
            s.f1_score,
            s.f2_score,
            s.avg_exact_anchor_rate_pct,
            s.avg_coverage_rate_pct
        ));
    }
    out.push('\n');

    let mut cat_totals: BTreeMap<String, usize> = BTreeMap::new();
    for r in records {
        for (cat, cnt) in &r.counts_by_category {
            *cat_totals.entry(cat.clone()).or_insert(0) += cnt;
        }
    }
    if !cat_totals.is_empty() {
        out.push_str("## Confirmed Findings by Category (All Stored in SARIF 2.1.0)\n\n");
        out.push_str("| Category (`aida.review.<category>`) | Confirmed Findings |\n");
        out.push_str("| :--- | :---: |\n");
        for (cat, cnt) in cat_totals {
            out.push_str(&format!(
                "| {} | {cnt} |\n",
                cg_code_span(&format!("aida.review.{cat}"))
            ));
        }
        out.push('\n');
    }

    out
}

/// Deterministically repair unescaped inner double quotes inside JSON string values.
/// Callers always re-run `serde_json::from_str` on the output so ambiguous or malformed
/// payloads fail closed.
// trace:STORY-3120 | ai:antigravity
pub fn sanitize_unescaped_json_inner_quotes(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 16);
    let mut in_string = false;
    let mut escaped = false;

    for i in 0..chars.len() {
        let c = chars[i];
        if in_string {
            if escaped {
                out.push(c);
                escaped = false;
                continue;
            }
            if c == '\\' {
                out.push(c);
                escaped = true;
                continue;
            }
            if c == '"' {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let is_closing = if j >= chars.len() {
                    true
                } else {
                    matches!(chars[j], ':' | ',' | '}' | ']')
                };
                if is_closing {
                    out.push('"');
                    in_string = false;
                } else {
                    out.push('\\');
                    out.push('"');
                }
                continue;
            }
            if c == '\n' {
                out.push_str("\\n");
                continue;
            }
            if c == '\r' {
                out.push_str("\\r");
                continue;
            }
            out.push(c);
        } else {
            if c == '"' {
                in_string = true;
            }
            out.push(c);
        }
    }
    out
}

/// Consolidate cross-batch duplicate findings (folding doc counterparts that share >= 2
/// backticked identifiers into primary code findings, and deduplicating cross-batch code
/// findings that share the same category and >= 3 backticked identifiers). The most severe
/// member of each merge group stays primary, independent of input order.
// trace:STORY-3120 | ai:antigravity
pub fn consolidate_cross_batch_findings(
    findings: Vec<RawReviewFinding>,
) -> (Vec<RawReviewFinding>, Vec<DismissedReviewFinding>) {
    if findings.len() <= 1 {
        return (findings, Vec::new());
    }

    static BACKTICK_ID_RE: once_cell::sync::Lazy<Regex> = once_cell::sync::Lazy::new(|| {
        Regex::new(r"`([A-Za-z_][A-Za-z0-9_]{3,63})`").expect("static backtick identifier regex")
    });

    let is_doc_path = |p: &str| {
        let lower = p.to_ascii_lowercase();
        lower.ends_with(".md")
            || lower.ends_with(".mdx")
            || lower.ends_with(".rst")
            || lower.ends_with(".txt")
            || lower.contains("changelog")
            || lower.contains("readme")
    };

    let extract_ids = |msg: &str| -> BTreeSet<String> {
        BACKTICK_ID_RE
            .captures_iter(msg)
            .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
            .collect()
    };

    // Visit findings most severe first, with a total tie-break, so every merge group keeps
    // its most severe member as primary and the result does not depend on input order.
    // Primaries are returned in their original input order.
    // trace:TASK-3623 | ai:claude
    let canonical = |a: &(usize, RawReviewFinding), b: &(usize, RawReviewFinding)| {
        let (fa, fb) = (&a.1, &b.1);
        effective_severity_rank(fb)
            .cmp(&effective_severity_rank(fa))
            .then_with(|| fa.path.cmp(&fb.path))
            .then_with(|| fa.start_line.cmp(&fb.start_line))
            .then_with(|| fa.end_line.cmp(&fb.end_line))
            .then_with(|| fa.category.cmp(&fb.category))
            .then_with(|| fa.message.cmp(&fb.message))
            .then_with(|| fa.severity.cmp(&fb.severity))
            .then_with(|| fa.existing_code.cmp(&fb.existing_code))
            .then_with(|| fa.suggestion_code.cmp(&fb.suggestion_code))
            .then_with(|| fa.resolved_span.cmp(&fb.resolved_span))
            .then_with(|| fa.anchor_status.cmp(&fb.anchor_status))
    };

    let mut code_findings: Vec<(usize, RawReviewFinding)> = Vec::new();
    let mut doc_findings: Vec<(usize, RawReviewFinding)> = Vec::new();
    for (idx, f) in findings.into_iter().enumerate() {
        if is_doc_path(&f.path) {
            doc_findings.push((idx, f));
        } else {
            code_findings.push((idx, f));
        }
    }
    code_findings.sort_by(canonical);
    doc_findings.sort_by(canonical);

    let mut deduped_code: Vec<(usize, RawReviewFinding)> = Vec::with_capacity(code_findings.len());
    let mut folded_dismissed: Vec<DismissedReviewFinding> = Vec::new();

    for (idx, f) in code_findings {
        let f_ids = extract_ids(&f.message);
        if let Some((_, existing)) = deduped_code.iter_mut().find(|(_, e)| {
            let same_loc = e.path == f.path
                && e.category == f.category
                && e.start_line.is_some()
                && e.start_line == f.start_line;
            if same_loc {
                return true;
            }
            if f_ids.len() >= 3 && e.category == f.category {
                let e_ids = extract_ids(&e.message);
                return f_ids.intersection(&e_ids).count() >= 3;
            }
            false
        }) {
            folded_dismissed.push(DismissedReviewFinding {
                finding: f,
                dismissal_reason: format!(
                    "Consolidated cross-batch duplicate finding into `{}:{:?}`",
                    existing.path, existing.start_line
                ),
            });
        } else {
            deduped_code.push((idx, f));
        }
    }

    let code_ids: Vec<_> = deduped_code
        .iter()
        .map(|(_, f)| extract_ids(&f.message))
        .collect();
    for (doc_idx, doc_f) in doc_findings {
        let doc_ids = extract_ids(&doc_f.message);
        if let Some(index) = code_ids
            .iter()
            .position(|ids| doc_ids.intersection(ids).take(2).count() == 2)
        {
            let primary = &mut deduped_code[index].1;
            // A more severe documentation counterpart lifts the primary, so the gate still
            // sees its severity. trace:TASK-3623 | ai:claude
            if effective_severity_rank(&doc_f) > effective_severity_rank(primary) {
                primary.severity = doc_f.severity.clone();
            }
            let doc_loc = match doc_f.start_line {
                Some(line) => format!("{}:{line}", doc_f.path),
                None => doc_f.path.clone(),
            };
            primary.message = format!(
                "{} (Also noted in `{doc_loc}`: {})",
                primary.message.trim_end(),
                doc_f.message.trim()
            );
            folded_dismissed.push(DismissedReviewFinding {
                finding: doc_f,
                dismissal_reason: format!(
                    "Consolidated cross-batch documentation counterpart into primary code finding at `{}`",
                    primary.path
                ),
            });
        } else {
            deduped_code.push((doc_idx, doc_f));
        }
    }

    deduped_code.sort_by_key(|(idx, _)| *idx);
    (
        deduped_code.into_iter().map(|(_, f)| f).collect(),
        folded_dismissed,
    )
}

/// Marker prefix for deliberate in-code review waivers (analogous to Rust `// SAFETY:`).
/// Syntax: `<comment> aida-review:allow(<category>) -- <explanation>`
// trace:STORY-3120 | ai:antigravity
pub const IN_CODE_WAIVER_MARKER: &str = "aida-review:allow(";

/// A validated in-code review waiver parsed from a source comment.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InCodeWaiver {
    pub path: String,
    /// 1-based line number of the comment containing `aida-review:allow(...)`.
    pub line: usize,
    /// Normalized lowercase category (e.g. `bug`, `security`, `race`, `perf`).
    pub category: String,
    /// Required human explanation after `--`.
    pub reason: String,
    /// When compared against a trusted base branch: `Some(true)` means newly introduced
    /// in the change under review; `Some(false)` means already established on the base branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_new_in_pr: Option<bool>,
}

/// A malformed `aida-review:allow` marker (missing rationale, wildcard category, etc.).
/// Malformed markers never suppress findings and are surfaced for audit.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalformedWaiver {
    pub path: String,
    pub line: usize,
    pub raw_text: String,
    pub problem: String,
}

/// Outcome of matching a confirmed finding against an in-code waiver.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaiverMatch {
    pub waiver: InCodeWaiver,
    /// `true` when an equivalent waiver already existed on the trusted base branch
    /// (safe to honor automatically); `false` when newly added in this PR (must be
    /// audited by a human reviewer and remains fail-closed under `--fail-on`).
    pub on_trusted_base: bool,
}

/// Closed set of source-language comment syntaxes supported for in-code waivers.
/// Any unrecognized extension fails closed (produces zero waivers) so literal
/// comment-like markers in unsupported or ambiguous formats cannot suppress findings.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaiverCommentSyntax {
    /// C/Rust/JS/TS/Go/Java/C#/Swift/Kotlin/etc. (`//` and `/* ... */`).
    CStyle {
        nested_block_comments: bool,
        rust_raw_strings: bool,
        rust_lifetimes: bool,
        template_strings: bool,
    },
    /// Python/Shell/Ruby/YAML/TOML/Perl/R (`#` line comments).
    Hash { triple_quotes: bool },
    /// SQL/Lua/Haskell (`--` line comments; SQL `/* ... */`).
    DashDash { block_comments: bool },
    /// Unknown or uncertain syntax: fail closed.
    Unsupported,
}

impl WaiverCommentSyntax {
    fn from_path(path: &str) -> Self {
        let lower = path.to_ascii_lowercase();
        let file_name = lower.rsplit('/').next().unwrap_or(&lower);
        if file_name == "makefile"
            || file_name == "dockerfile"
            || file_name.ends_with(".dockerfile")
        {
            return Self::Hash {
                triple_quotes: false,
            };
        }
        let ext = file_name.rsplit('.').next().unwrap_or("");
        match ext {
            "rs" => Self::CStyle {
                nested_block_comments: true,
                rust_raw_strings: true,
                rust_lifetimes: true,
                template_strings: false,
            },
            "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "go" => Self::CStyle {
                nested_block_comments: false,
                rust_raw_strings: false,
                rust_lifetimes: false,
                template_strings: true,
            },
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "java" | "kt" | "kts" | "cs" | "swift"
            | "scala" | "dart" | "zig" | "v" | "sv" | "proto" | "groovy" | "php" => Self::CStyle {
                nested_block_comments: matches!(ext, "kt" | "kts" | "swift"),
                rust_raw_strings: false,
                rust_lifetimes: false,
                template_strings: false,
            },
            "py" | "pyi" => Self::Hash {
                triple_quotes: true,
            },
            "sh" | "bash" | "zsh" | "rb" | "yml" | "yaml" | "toml" | "pl" | "r" | "tf" => {
                Self::Hash {
                    triple_quotes: false,
                }
            }
            "sql" => Self::DashDash {
                block_comments: true,
            },
            "lua" | "hs" => Self::DashDash {
                block_comments: false,
            },
            _ => Self::Unsupported,
        }
    }
}

/// Return true when `path` has a recognized single-line comment syntax for in-code waivers.
// trace:STORY-b6b1278890774ef993d2ebc327862470-936 | ai:antigravity
pub fn supports_in_code_waiver_path(path: &str) -> bool {
    WaiverCommentSyntax::from_path(path) != WaiverCommentSyntax::Unsupported
}

/// One lexically verified comment extracted from a source file.
// trace:STORY-3120 | ai:antigravity
#[derive(Debug, Clone)]
struct LexicalComment {
    /// 1-based line number where this comment starts (or this comment line resides).
    line: usize,
    /// Trimmed comment body (stripped of comment delimiters).
    body: String,
    /// Raw text immediately following the line-comment opener (preserving indentation for continuations).
    raw_after_opener: String,
    /// True when no non-whitespace code tokens precede this comment on its line.
    is_pure_comment_line: bool,
}

/// Lexically scan `content` for genuine comments according to `path`'s language
/// syntax, tracking single/double/raw/template/triple-quoted string literals and
/// block comments across lines. Returns an empty list for unsupported syntax or
/// unclosed string/comment constructs (fail closed).
// trace:STORY-3120 | ai:antigravity
fn scan_lexical_comments(path: &str, content: &str) -> Vec<LexicalComment> {
    let syntax = WaiverCommentSyntax::from_path(path);
    if syntax == WaiverCommentSyntax::Unsupported {
        return Vec::new();
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum LexState {
        Code,
        DoubleString,
        SingleString,
        TemplateString,
        RustRawString(usize),
        TripleDoubleString,
        TripleSingleString,
        BlockComment(usize),
    }

    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line_no = 1usize;
    let mut line_has_code = false;
    let mut state = LexState::Code;
    let mut comments = Vec::new();
    let mut block_line_start = 0usize;
    let mut block_line_has_code = false;

    while i < len {
        let b = bytes[i];
        match state {
            LexState::Code => {
                if b == b'\n' {
                    line_no += 1;
                    line_has_code = false;
                    i += 1;
                    continue;
                }
                if b == b' ' || b == b'\t' || b == b'\r' {
                    i += 1;
                    continue;
                }
                // Check for line / block comments first.
                match syntax {
                    WaiverCommentSyntax::CStyle {
                        nested_block_comments,
                        rust_raw_strings,
                        rust_lifetimes,
                        template_strings,
                    } => {
                        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                            let opener_len =
                                if i + 2 < len && (bytes[i + 2] == b'/' || bytes[i + 2] == b'!') {
                                    3
                                } else {
                                    2
                                };
                            let start = i + opener_len;
                            let mut end = start;
                            while end < len && bytes[end] != b'\n' {
                                end += 1;
                            }
                            let raw = content[start..end].trim_end_matches('\r');
                            comments.push(LexicalComment {
                                line: line_no,
                                body: raw.trim().to_string(),
                                raw_after_opener: raw.to_string(),
                                is_pure_comment_line: !line_has_code,
                            });
                            i = end;
                            continue;
                        }
                        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                            state = LexState::BlockComment(1);
                            block_line_has_code = line_has_code;
                            i += 2;
                            block_line_start = i;
                            let _ = nested_block_comments;
                            continue;
                        }
                        // Rust raw strings: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`.
                        if rust_raw_strings
                            && (b == b'r'
                                || ((b == b'b' || b == b'c')
                                    && i + 1 < len
                                    && bytes[i + 1] == b'r'))
                        {
                            let r_pos = if b == b'r' { i } else { i + 1 };
                            // Ensure `r` is not part of an identifier like `err"`.
                            let prev_is_ident = i > 0
                                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                            if !prev_is_ident {
                                let mut j = r_pos + 1;
                                let mut hashes = 0usize;
                                while j < len && bytes[j] == b'#' {
                                    hashes += 1;
                                    j += 1;
                                }
                                if j < len && bytes[j] == b'"' {
                                    line_has_code = true;
                                    state = LexState::RustRawString(hashes);
                                    i = j + 1;
                                    continue;
                                }
                            }
                        }
                        if b == b'"' {
                            line_has_code = true;
                            state = LexState::DoubleString;
                            i += 1;
                            continue;
                        }
                        if b == b'`' && template_strings {
                            line_has_code = true;
                            state = LexState::TemplateString;
                            i += 1;
                            continue;
                        }
                        if b == b'\'' {
                            line_has_code = true;
                            if rust_lifetimes {
                                // Rust char literal is `'x'` or `'\...'`; lifetimes like `'a` or `'static`
                                // are NOT string literals and must not enter SingleString state.
                                if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                                    i += 3;
                                    continue;
                                }
                                if i + 1 < len && bytes[i + 1] == b'\\' {
                                    // Escaped char literal `'\n'`, `'\x7f'`, `'\u{...}'`
                                    state = LexState::SingleString;
                                    i += 1;
                                    continue;
                                }
                                // Otherwise a Rust lifetime token (`'a`, `'_`, `'static`).
                                i += 1;
                                continue;
                            }
                            state = LexState::SingleString;
                            i += 1;
                            continue;
                        }
                    }
                    WaiverCommentSyntax::Hash { triple_quotes } => {
                        if b == b'#' {
                            let start = i + 1;
                            let mut end = start;
                            while end < len && bytes[end] != b'\n' {
                                end += 1;
                            }
                            let raw = content[start..end].trim_end_matches('\r');
                            comments.push(LexicalComment {
                                line: line_no,
                                body: raw.trim().to_string(),
                                raw_after_opener: raw.to_string(),
                                is_pure_comment_line: !line_has_code,
                            });
                            i = end;
                            continue;
                        }
                        if triple_quotes
                            && i + 2 < len
                            && bytes[i] == b'"'
                            && bytes[i + 1] == b'"'
                            && bytes[i + 2] == b'"'
                        {
                            line_has_code = true;
                            state = LexState::TripleDoubleString;
                            i += 3;
                            continue;
                        }
                        if triple_quotes
                            && i + 2 < len
                            && bytes[i] == b'\''
                            && bytes[i + 1] == b'\''
                            && bytes[i + 2] == b'\''
                        {
                            line_has_code = true;
                            state = LexState::TripleSingleString;
                            i += 3;
                            continue;
                        }
                        if b == b'"' {
                            line_has_code = true;
                            state = LexState::DoubleString;
                            i += 1;
                            continue;
                        }
                        if b == b'\'' {
                            line_has_code = true;
                            state = LexState::SingleString;
                            i += 1;
                            continue;
                        }
                    }
                    WaiverCommentSyntax::DashDash { block_comments } => {
                        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
                            let start = i + 2;
                            let mut end = start;
                            while end < len && bytes[end] != b'\n' {
                                end += 1;
                            }
                            let raw = content[start..end].trim_end_matches('\r');
                            comments.push(LexicalComment {
                                line: line_no,
                                body: raw.trim().to_string(),
                                raw_after_opener: raw.to_string(),
                                is_pure_comment_line: !line_has_code,
                            });
                            i = end;
                            continue;
                        }
                        if block_comments && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                            state = LexState::BlockComment(1);
                            block_line_has_code = line_has_code;
                            i += 2;
                            block_line_start = i;
                            continue;
                        }
                        if b == b'"' {
                            line_has_code = true;
                            state = LexState::DoubleString;
                            i += 1;
                            continue;
                        }
                        if b == b'\'' {
                            line_has_code = true;
                            state = LexState::SingleString;
                            i += 1;
                            continue;
                        }
                    }
                    WaiverCommentSyntax::Unsupported => unreachable!(),
                }
                line_has_code = true;
                i += 1;
            }
            LexState::DoubleString => {
                if b == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line_no += 1;
                        line_has_code = true;
                    }
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state = LexState::Code;
                    i += 1;
                    continue;
                }
                if b == b'\n' {
                    line_no += 1;
                    line_has_code = true;
                }
                i += 1;
            }
            LexState::SingleString => {
                if b == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line_no += 1;
                        line_has_code = true;
                    }
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    state = LexState::Code;
                    i += 1;
                    continue;
                }
                if b == b'\n' {
                    line_no += 1;
                    line_has_code = true;
                }
                i += 1;
            }
            LexState::TemplateString => {
                if b == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line_no += 1;
                        line_has_code = true;
                    }
                    i += 2;
                    continue;
                }
                if b == b'`' {
                    state = LexState::Code;
                    i += 1;
                    continue;
                }
                if b == b'\n' {
                    line_no += 1;
                    line_has_code = true;
                }
                i += 1;
            }
            LexState::RustRawString(hashes) => {
                if b == b'"' {
                    let mut matched = 0usize;
                    while matched < hashes
                        && i + 1 + matched < len
                        && bytes[i + 1 + matched] == b'#'
                    {
                        matched += 1;
                    }
                    if matched == hashes {
                        state = LexState::Code;
                        i += 1 + hashes;
                        continue;
                    }
                }
                if b == b'\n' {
                    line_no += 1;
                    line_has_code = true;
                }
                i += 1;
            }
            LexState::TripleDoubleString => {
                if b == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line_no += 1;
                        line_has_code = true;
                    }
                    i += 2;
                    continue;
                }
                if i + 2 < len && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                    state = LexState::Code;
                    i += 3;
                    continue;
                }
                if b == b'\n' {
                    line_no += 1;
                    line_has_code = true;
                }
                i += 1;
            }
            LexState::TripleSingleString => {
                if b == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line_no += 1;
                        line_has_code = true;
                    }
                    i += 2;
                    continue;
                }
                if i + 2 < len
                    && bytes[i] == b'\''
                    && bytes[i + 1] == b'\''
                    && bytes[i + 2] == b'\''
                {
                    state = LexState::Code;
                    i += 3;
                    continue;
                }
                if b == b'\n' {
                    line_no += 1;
                    line_has_code = true;
                }
                i += 1;
            }
            LexState::BlockComment(depth) => {
                let nested = matches!(
                    syntax,
                    WaiverCommentSyntax::CStyle {
                        nested_block_comments: true,
                        ..
                    }
                );
                if nested && b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    state = LexState::BlockComment(depth + 1);
                    i += 2;
                    continue;
                }
                if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    if depth <= 1 {
                        let raw = content[block_line_start..i].trim_end_matches('\r');
                        // Check if trailing code follows `*/` on the same line.
                        let mut tail = i + 2;
                        let mut trailing_code = false;
                        while tail < len && bytes[tail] != b'\n' {
                            if !matches!(bytes[tail], b' ' | b'\t' | b'\r') {
                                trailing_code = true;
                                break;
                            }
                            tail += 1;
                        }
                        let body = raw.trim().trim_start_matches('*').trim();
                        if !body.is_empty() {
                            comments.push(LexicalComment {
                                line: line_no,
                                body: body.to_string(),
                                raw_after_opener: raw.to_string(),
                                is_pure_comment_line: !block_line_has_code && !trailing_code,
                            });
                        }
                        state = LexState::Code;
                        i += 2;
                        continue;
                    } else {
                        state = LexState::BlockComment(depth - 1);
                        i += 2;
                        continue;
                    }
                }
                if b == b'\n' {
                    let raw = content[block_line_start..i].trim_end_matches('\r');
                    let body = raw.trim().trim_start_matches('*').trim();
                    if !body.is_empty() {
                        comments.push(LexicalComment {
                            line: line_no,
                            body: body.to_string(),
                            raw_after_opener: raw.to_string(),
                            is_pure_comment_line: !block_line_has_code,
                        });
                    }
                    line_no += 1;
                    line_has_code = false;
                    block_line_has_code = false;
                    i += 1;
                    block_line_start = i;
                    continue;
                }
                i += 1;
            }
        }
    }

    // Fail closed if lexical state ended inside an unclosed string or block comment.
    if state != LexState::Code {
        return Vec::new();
    }
    comments
}

fn normalize_waiver_category(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let cat = trimmed
        .strip_prefix("aida/review/")
        .or_else(|| trimmed.strip_prefix("aida/"))
        .unwrap_or(&trimmed)
        .trim();
    if cat.is_empty() {
        return Err("empty waiver category".to_string());
    }
    if matches!(cat, "*" | "all" | "any") {
        return Err(format!(
            "wildcard category `{cat}` is forbidden; name a specific category (e.g. `bug`, `security`, `race`, `perf`)"
        ));
    }
    if !cat
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/'))
    {
        return Err(format!("invalid characters in waiver category `{cat}`"));
    }
    Ok(cat.to_string())
}

/// Parse all valid and malformed `aida-review:allow(<category>) -- <reason>` comments in `content`
/// using language-aware lexical comment scanning (ignoring string literals and failing closed on
/// unsupported or unclosed syntax). Supports indented continuation comment lines immediately below
/// a valid marker.
// trace:STORY-3120 | ai:antigravity
pub fn parse_in_code_waivers(
    path: &str,
    content: &str,
) -> (Vec<InCodeWaiver>, Vec<MalformedWaiver>) {
    let comments = scan_lexical_comments(path, content);
    let mut valid = Vec::new();
    let mut malformed = Vec::new();
    let mut idx = 0usize;

    while idx < comments.len() {
        let comment = &comments[idx];
        let body = comment.body.as_str();
        let Some(marker_pos) = body.find("aida-review:allow") else {
            idx += 1;
            continue;
        };
        let after_prefix = &body[marker_pos + "aida-review:allow".len()..];
        let line_no = comment.line;
        let Some(rest) = after_prefix.strip_prefix('(') else {
            malformed.push(MalformedWaiver {
                path: path.to_string(),
                line: line_no,
                raw_text: body.to_string(),
                problem: "expected `aida-review:allow(<category>) -- <reason>`".to_string(),
            });
            idx += 1;
            continue;
        };
        let Some((raw_cat, after_cat)) = rest.split_once(')') else {
            malformed.push(MalformedWaiver {
                path: path.to_string(),
                line: line_no,
                raw_text: body.to_string(),
                problem: "unclosed `(` in `aida-review:allow(...)`".to_string(),
            });
            idx += 1;
            continue;
        };
        let category = match normalize_waiver_category(raw_cat) {
            Ok(c) => c,
            Err(problem) => {
                malformed.push(MalformedWaiver {
                    path: path.to_string(),
                    line: line_no,
                    raw_text: body.to_string(),
                    problem,
                });
                idx += 1;
                continue;
            }
        };
        let after_trimmed = after_cat.trim_start();
        let Some(reason_first) = after_trimmed.strip_prefix("--") else {
            malformed.push(MalformedWaiver {
                path: path.to_string(),
                line: line_no,
                raw_text: body.to_string(),
                problem: "missing `-- <reason>`: every in-code waiver must explain why it is safe"
                    .to_string(),
            });
            idx += 1;
            continue;
        };
        let mut reason = reason_first.trim().to_string();

        // Collect optional indented continuation comment lines immediately following on pure comment lines.
        if comment.is_pure_comment_line {
            let mut prev_line = line_no;
            let mut j = idx + 1;
            while j < comments.len() {
                let next = &comments[j];
                if next.line != prev_line + 1
                    || !next.is_pure_comment_line
                    || next.body.is_empty()
                    || next.body.contains("aida-review:allow")
                {
                    break;
                }
                if next.raw_after_opener.starts_with("  ")
                    || next.raw_after_opener.starts_with('\t')
                {
                    if !reason.is_empty() {
                        reason.push(' ');
                    }
                    reason.push_str(&next.body);
                    prev_line = next.line;
                    j += 1;
                } else {
                    break;
                }
            }
            idx = j;
        } else {
            idx += 1;
        }

        if reason.trim().is_empty() {
            malformed.push(MalformedWaiver {
                path: path.to_string(),
                line: line_no,
                raw_text: body.to_string(),
                problem: "empty explanation after `--`; explain why this issue is safe to ignore"
                    .to_string(),
            });
            continue;
        }

        valid.push(InCodeWaiver {
            path: path.to_string(),
            line: line_no,
            category,
            reason,
            is_new_in_pr: None,
        });
    }

    (valid, malformed)
}

fn normalized_waiver_key(category: &str, reason: &str) -> (String, String) {
    let norm_reason: String = reason
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    (category.to_ascii_lowercase(), norm_reason)
}

/// Compute a strict one-to-one mapping from 1-based target line numbers to
/// unchanged 1-based base line numbers using common prefix/suffix trimming +
/// bounded LCS alignment. Returns `None` if the edited middle exceeds the
/// work budget (callers fail closed).
// trace:STORY-3120 | ai:antigravity
fn align_unchanged_lines_1to1(base: &str, target: &str) -> Option<BTreeMap<usize, usize>> {
    const MAX_LCS_CELLS: usize = 2_000_000;
    let b_lines: Vec<&str> = base.lines().collect();
    let t_lines: Vec<&str> = target.lines().collect();
    let b_len = b_lines.len();
    let t_len = t_lines.len();

    let mut map = BTreeMap::new();
    let mut prefix = 0usize;
    while prefix < b_len && prefix < t_len && b_lines[prefix] == t_lines[prefix] {
        map.insert(prefix + 1, prefix + 1);
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (b_len - prefix)
        && suffix < (t_len - prefix)
        && b_lines[b_len - 1 - suffix] == t_lines[t_len - 1 - suffix]
    {
        map.insert(t_len - suffix, b_len - suffix);
        suffix += 1;
    }

    let b_mid = &b_lines[prefix..b_len - suffix];
    let t_mid = &t_lines[prefix..t_len - suffix];
    if b_mid.is_empty() || t_mid.is_empty() {
        return Some(map);
    }
    let m = b_mid.len();
    let n = t_mid.len();
    if m.saturating_mul(n) > MAX_LCS_CELLS {
        return None;
    }
    let cols = n + 1;
    let mut dp = vec![0u32; (m + 1) * cols];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if b_mid[i] == t_mid[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if b_mid[i] == t_mid[j] {
            map.insert(prefix + j + 1, prefix + i + 1);
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    Some(map)
}

/// Return the 1-based line number of the code site guarded by a waiver at `waiver_line`.
/// For an inline waiver (`!is_pure_comment_line`), the guarded site is `waiver_line` itself;
/// for a pure-comment waiver, it is the first non-comment, non-blank code line immediately
/// following the contiguous pure-comment block (within 6 lines).
// trace:STORY-3120 | ai:antigravity
fn guarded_code_line_for_waiver(
    lines: &[&str],
    pure_comment_lines: &BTreeSet<usize>,
    waiver_line: usize,
) -> Option<usize> {
    if waiver_line == 0 || waiver_line > lines.len() {
        return None;
    }
    if !pure_comment_lines.contains(&waiver_line) {
        return Some(waiver_line);
    }
    let mut cur = waiver_line + 1;
    let mut steps = 0usize;
    while cur <= lines.len() && steps < 6 {
        if pure_comment_lines.contains(&cur) {
            cur += 1;
            steps += 1;
            continue;
        }
        if lines[cur - 1].trim().is_empty() {
            return None;
        }
        return Some(cur);
    }
    None
}

/// Parse all waivers in `target_content` and classify each against `base_content`
/// using strict one-to-one unchanged source-site correspondence. A target waiver is
/// established on base (`is_new_in_pr = Some(false)`) ONLY when:
/// 1. Its waiver comment line maps 1-to-1 to an unchanged base line carrying an
///    equivalent `(category, reason)` waiver (each base waiver may authorize at
///    most one target waiver), AND
/// 2. The code line guarded by the waiver ALSO maps 1-to-1 to the unchanged
///    base code line guarded by that base waiver.
// trace:STORY-3120 | ai:antigravity
pub fn classify_waivers_against_base(
    path: &str,
    target_content: &str,
    base_content: Option<&str>,
) -> (Vec<InCodeWaiver>, Vec<MalformedWaiver>) {
    let (mut target_waivers, malformed) = parse_in_code_waivers(path, target_content);
    let Some(base) = base_content else {
        return (target_waivers, malformed);
    };
    if target_waivers.is_empty() {
        return (target_waivers, malformed);
    }
    let Some(line_map) = align_unchanged_lines_1to1(base, target_content) else {
        // Alignment budget exceeded: fail closed (every waiver requires human audit).
        for w in &mut target_waivers {
            w.is_new_in_pr = Some(true);
        }
        return (target_waivers, malformed);
    };

    let (base_waivers, _) = parse_in_code_waivers(path, base);
    let base_by_line: BTreeMap<usize, (String, String)> = base_waivers
        .iter()
        .map(|bw| (bw.line, normalized_waiver_key(&bw.category, &bw.reason)))
        .collect();
    let target_lines: Vec<&str> = target_content.lines().collect();
    let base_lines: Vec<&str> = base.lines().collect();
    let target_pure: BTreeSet<usize> = scan_lexical_comments(path, target_content)
        .into_iter()
        .filter(|c| c.is_pure_comment_line)
        .map(|c| c.line)
        .collect();
    let base_pure: BTreeSet<usize> = scan_lexical_comments(path, base)
        .into_iter()
        .filter(|c| c.is_pure_comment_line)
        .map(|c| c.line)
        .collect();
    let mut consumed_base_lines = BTreeSet::new();

    for w in &mut target_waivers {
        let on_base = (|| -> bool {
            let Some(&b_line) = line_map.get(&w.line) else {
                return false;
            };
            if consumed_base_lines.contains(&b_line) {
                return false;
            }
            let Some(base_key) = base_by_line.get(&b_line) else {
                return false;
            };
            if *base_key != normalized_waiver_key(&w.category, &w.reason) {
                return false;
            }
            let Some(t_site) = guarded_code_line_for_waiver(&target_lines, &target_pure, w.line)
            else {
                return false;
            };
            let Some(b_site) = guarded_code_line_for_waiver(&base_lines, &base_pure, b_line) else {
                return false;
            };
            if line_map.get(&t_site).copied() != Some(b_site) {
                return false;
            }
            consumed_base_lines.insert(b_line);
            true
        })();
        w.is_new_in_pr = Some(!on_base);
    }
    (target_waivers, malformed)
}

/// Check whether `finding` is covered by a valid `aida-review:allow(<category>) -- <reason>`
/// comment bound to its verified anchored span.
///
/// Security invariants:
/// - Unanchored findings (`resolved_span` absent or `anchor_status == "unanchored"`)
///   NEVER receive waiver credit (no fallback to unverified runner `start_line`).
/// - An inline waiver only binds a single-line finding on that exact line.
/// - A pure-comment waiver immediately above `span.start_line` (up to 4 contiguous
///   pure-comment lines) binds a single-line or contiguous multi-line finding span
///   (`span.start_line..=span.end_line`) with no blank-line scope break inside the span.
/// - When `base_content` is provided, `on_trusted_base = true` requires strict
///   one-to-one unchanged source-site correspondence via [`classify_waivers_against_base`]
///   AND every line of `span.start_line..=span.end_line` unchanged in the 1-to-1 base
///   alignment.
// trace:STORY-3120 | ai:antigravity
pub fn match_finding_waiver(
    finding: &RawReviewFinding,
    target_content: &str,
    base_content: Option<&str>,
) -> Option<WaiverMatch> {
    if finding.anchor_status.as_deref() == Some("unanchored") {
        return None;
    }
    let span = finding.resolved_span.as_ref()?;
    let start_line = span.start_line;
    let end_line = span.end_line;
    if start_line == 0 || end_line < start_line {
        return None;
    }
    let lines: Vec<&str> = target_content.lines().collect();
    if end_line > lines.len() {
        return None;
    }
    // Reject multi-line findings whose span crosses a blank-line scope boundary.
    if end_line > start_line && (start_line..=end_line).any(|ln| lines[ln - 1].trim().is_empty()) {
        return None;
    }
    let target_cat = normalize_waiver_category(&finding.category).ok()?;

    let comments = scan_lexical_comments(&finding.path, target_content);
    let pure_comment_lines: BTreeSet<usize> = comments
        .iter()
        .filter(|c| c.is_pure_comment_line)
        .map(|c| c.line)
        .collect();

    // Walk upwards across up to 4 contiguous lexically-verified pure-comment lines above `start_line`.
    let mut window_start = start_line;
    let mut steps = 0usize;
    while window_start > 1 && steps < 4 {
        let prev_line_no = window_start - 1;
        if pure_comment_lines.contains(&prev_line_no) {
            window_start -= 1;
            steps += 1;
        } else {
            break;
        }
    }

    let (waivers, _) = classify_waivers_against_base(&finding.path, target_content, base_content);
    let matched = waivers.into_iter().rev().find(|w| {
        if !w.category.eq_ignore_ascii_case(&target_cat) {
            return false;
        }
        if w.line == start_line {
            // Inline comment on `start_line` only binds a single-line finding.
            !pure_comment_lines.contains(&w.line) && start_line == end_line
        } else {
            w.line >= window_start && w.line < start_line && pure_comment_lines.contains(&w.line)
        }
    })?;

    let mut on_trusted_base = matched.is_new_in_pr == Some(false);
    if on_trusted_base {
        if let Some(base) = base_content {
            // Every line of the whole finding span must also be unchanged in the 1-to-1 alignment.
            let span_unchanged =
                align_unchanged_lines_1to1(base, target_content).is_some_and(|line_map| {
                    let mut prev_b: Option<usize> = None;
                    for t_ln in start_line..=end_line {
                        let Some(&b_ln) = line_map.get(&t_ln) else {
                            return false;
                        };
                        if let Some(pb) = prev_b {
                            if b_ln != pb + 1 {
                                return false;
                            }
                        }
                        prev_b = Some(b_ln);
                    }
                    true
                });
            if !span_unchanged {
                on_trusted_base = false;
            }
        }
    }

    let mut waiver = matched;
    waiver.is_new_in_pr = base_content.map(|_| !on_trusted_base);
    Some(WaiverMatch {
        waiver,
        on_trusted_base,
    })
}

/// Format a language-appropriate `aida-review:allow(<category>) -- <reason>` comment line
/// preserving `indent` and stripping newlines/control characters from `reason`.
// trace:STORY-3120 | ai:antigravity
pub fn format_in_code_waiver_comment(
    path: &str,
    category: &str,
    reason: &str,
    indent: &str,
) -> Result<String, String> {
    let cat = normalize_waiver_category(category)?;
    let clean_reason: String = reason
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean_reason.is_empty() {
        return Err("waiver rationale cannot be empty".to_string());
    }
    let comment_prefix = match WaiverCommentSyntax::from_path(path) {
        WaiverCommentSyntax::Hash { .. } => "#",
        WaiverCommentSyntax::DashDash { .. } => "--",
        WaiverCommentSyntax::CStyle { .. } => "//",
        WaiverCommentSyntax::Unsupported => {
            return Err(format!("in-code waivers are not supported for `{path}`"));
        }
    };
    Ok(format!(
        "{indent}{comment_prefix} aida-review:allow({cat}) -- {clean_reason}"
    ))
}

/// Render a Markdown audit report of all in-code waivers (and any malformed markers).
// trace:STORY-3120 | ai:antigravity
pub fn render_waivers_report_markdown(
    waivers: &[InCodeWaiver],
    malformed: &[MalformedWaiver],
    git_ref: &str,
    from_ref: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str("# AIDA In-Code Waiver Audit Report\n\n");
    out.push_str(&format!("- **Target ref**: `{git_ref}`\n"));
    if let Some(base) = from_ref {
        out.push_str(&format!("- **Compared against base**: `{base}`\n"));
    }
    let new_count = waivers
        .iter()
        .filter(|w| w.is_new_in_pr == Some(true))
        .count();
    out.push_str(&format!(
        "- **Valid waivers**: {} (new in branch: {}) | **Malformed markers**: {}\n\n",
        waivers.len(),
        new_count,
        malformed.len()
    ));

    if !waivers.is_empty() {
        let mut by_cat: BTreeMap<&str, usize> = BTreeMap::new();
        for w in waivers {
            *by_cat.entry(w.category.as_str()).or_insert(0) += 1;
        }
        out.push_str("## Summary by Category\n\n");
        for (cat, count) in by_cat {
            out.push_str(&format!("- `{cat}`: {count}\n"));
        }
        out.push('\n');

        out.push_str("## Waiver Register\n\n");
        out.push_str("| Status | Location | Category | Rationale |\n");
        out.push_str("| --- | --- | --- | --- |\n");
        for w in waivers {
            let status = match w.is_new_in_pr {
                Some(true) => "NEW (audit required)",
                Some(false) => "Established",
                None => "Active",
            };
            let reason_esc = w.reason.replace('|', "\\|");
            out.push_str(&format!(
                "| {status} | `{}:{}` | `{}` | {} |\n",
                w.path, w.line, w.category, reason_esc
            ));
        }
        out.push('\n');
    } else {
        out.push_str("_No `aida-review:allow(...)` waivers found in tracked source files._\n\n");
    }

    if !malformed.is_empty() {
        out.push_str("## Malformed Waiver Markers (Not Honored)\n\n");
        for m in malformed {
            out.push_str(&format!(
                "- `{}:{}` — {} (`{}`)\n",
                m.path, m.line, m.problem, m.raw_text
            ));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:TASK-3616 | ai:claude
    // trace:TASK-3672 | ai:codex
    #[test]
    fn ab_arm_adversarial_matches_exact_names_and_hyphen_prefixes() {
        let resolve = |arm: &str, explicit: bool| {
            resolve_ab_arm_assignment(Some(arm), Some(7), None, "sha", true, explicit)
        };
        for arm in [
            "non-adversarial",
            "not-adversarial",
            "my-adversarial",
            "adversarialx",
            "ab-adversarialx",
            "adversarial–variant",
            "control",
            "single-pass",
        ] {
            assert_eq!(resolve(arm, false), (arm.to_string(), false), "{arm}");
            // An explicit --adversarial still runs Pass 2 under any label.
            assert_eq!(resolve(arm, true), (arm.to_string(), true), "{arm}");
        }
        for arm in [
            "adversarial",
            "Adversarial",
            "ab-adversarial",
            "AB-ADVERSARIAL",
            "adversarial-codegraph-v3",
            "adversarial-off",
            "AB-Adversarial-Variant",
        ] {
            assert_eq!(resolve(arm, false), (arm.to_string(), true), "{arm}");
        }
        // Surrounding whitespace is trimmed before matching.
        assert_eq!(
            resolve("  adversarial ", false),
            ("adversarial".to_string(), true)
        );
    }

    // trace:STORY-3120 | ai:codex
    #[test]
    fn s1_runner_findings_sarif_and_threshold() {
        let raw_runner = r#"```json
{
  "findings": [
    {
      "path": "src/auth.rs",
      "severity": "high",
      "category": "fail-open",
      "message": "Swallowed verification error allows unauthenticated access.",
      "existing_code": "let _ = verify_token(tok);",
      "suggestion_code": "verify_token(tok)?;",
      "start_line": 42,
      "end_line": 42
    }
  ],
  "files": [
    { "path": "src/auth.rs", "status": "reviewed" }
  ]
}
```"#;

        let (findings, ledger) =
            parse_runner_findings_json(raw_runner).expect("runner JSON should parse");
        assert_eq!(findings.len(), 1);
        assert_eq!(ledger.files.len(), 1);
        assert_eq!(findings[0].path, "src/auth.rs");

        let sarif = findings_to_sarif_json(&findings);
        assert_eq!(sarif["version"], "2.1.0");
        let result0 = &sarif["runs"][0]["results"][0];
        assert_eq!(result0["ruleId"], "aida.review.fail-open");
        assert_eq!(result0["level"], "error");
        assert_eq!(
            result0["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "src/auth.rs"
        );
        assert_eq!(
            result0["locations"][0]["physicalLocation"]["region"]["startLine"],
            42
        );

        let exceeded = findings_exceeding_threshold(&findings, "high").unwrap();
        assert_eq!(exceeded.len(), 1);
        assert!(findings_exceeding_threshold(&findings, "critical")
            .unwrap()
            .is_empty());
        let mut moved = findings[0].clone();
        moved.severity = " ERROR ".into();
        moved.path = r"src/a\b #%.rs".into();
        moved.message = "use {0}".into();
        moved.suggestion_code = Some("if ok {}".into());
        moved.resolved_span = Some(AnchoredSpan {
            start_line: 8,
            end_line: 10,
            match_kind: "exact".into(),
        });
        let both = [findings[0].clone(), moved];
        let run = &findings_to_sarif_json(&both)["runs"][0];
        assert_eq!(run["tool"]["driver"]["rules"].as_array().unwrap().len(), 1);
        let location = &run["results"][1]["locations"][0]["physicalLocation"];
        assert_eq!(
            location["region"],
            serde_json::json!({"startLine":8,"endLine":10})
        );
        assert_eq!(location["artifactLocation"]["uri"], "src/a%5Cb%20%23%25.rs");
        let base_id = location["artifactLocation"]["uriBaseId"].as_str().unwrap();
        assert_eq!(base_id, "%SRCROOT%");
        assert!(run["originalUriBaseIds"][base_id].is_object());
        assert_eq!(
            run["results"][1]["message"]["text"],
            "use {{0}}\n\nSuggested fix:\nif ok {{}}"
        );
        assert_eq!(
            findings_exceeding_threshold(&both, " HIGH ").unwrap().len(),
            2
        );
        assert!(findings_exceeding_threshold(&both, "other").is_err());
        for severity in ["blocker", ""] {
            let mut unknown = findings[0].clone();
            unknown.severity = severity.into();
            let report = findings_to_sarif_json(std::slice::from_ref(&unknown));
            assert_eq!(report["runs"][0]["results"][0]["level"], "error");
            assert_eq!(
                findings_exceeding_threshold(&[unknown], "critical")
                    .unwrap()
                    .len(),
                1
            );
        }
        assert!(parse_runner_findings_json("[]").unwrap().0.is_empty());
        assert!(parse_runner_findings_json(r#"{"error":"runner failed"}"#).is_err());
    }

    // trace:TASK-3872 | ai:codex
    /// Raw path bytes survive the text form exactly, and distinct byte
    /// strings never share one. trace:TASK-3869 | ai:claude
    #[test]
    fn t3869_path_text_form_is_lossless_and_injective() {
        let cases: [&[u8]; 6] = [
            b"caf\xe9.rs",
            br"caf\xE9.rs",
            br"a\\b",
            "naïve.rs".as_bytes(),
            b"\xff\\x",
            b"",
        ];
        let encoded: BTreeSet<String> = cases.iter().map(|c| encode_path(c)).collect();
        assert_eq!(encoded.len(), cases.len());
        for c in cases {
            assert_eq!(decode_path(&encode_path(c)), c);
        }
        assert_eq!(encode_path(b"caf\xe9.rs"), r"caf\xE9.rs");
        assert_eq!(encode_path("naïve.rs".as_bytes()), "naïve.rs");
    }

    #[test]
    fn h2b_compiled_globs_bound_expansion() {
        let rules = [String::from("*{*,x}/FoO")];
        let registry = PlaybookRegistry::default();
        let compiled = compile_exclusions(&rules).unwrap();
        let before = GLOB_COMPILES.get();
        for path in ["one.rs", "two.rs"] {
            registry.resolve(path);
        }
        assert!(compiled[0].1.matches(r"a\b\foo"));
        assert!(compiled[0].1.matches("foo"));
        assert_eq!(GLOB_COMPILES.get(), before);
        let invalid = format!("{{{}z}}", "x,".repeat(256));
        let error = classify_diff_inventory(
            &diff_entries(&["ordinary.rs"], false),
            &registry,
            std::slice::from_ref(&invalid),
            usize::MAX,
            |_| panic!("classified invalid inventory"),
        )
        .unwrap_err();
        assert!(error.to_string().contains(&invalid));
    }

    #[test]
    fn h2b_crlf_padding() {
        let span = anchor_snippet_lines("a\nb", "\r\n\r\na\r\nb\r\n\r\n", None).unwrap();
        assert_eq!(
            (span.start_line, span.end_line, span.match_kind.as_str()),
            (1, 2, "exact")
        );
    }

    #[test]
    fn h2b_resolved_span_preserves_hints() {
        let finding = serde_json::from_value(serde_json::json!({"path":"a","severity":"low","category":"c","message":"m","existing_code":"x","start_line":9,"end_line":10})).unwrap();
        let anchored = anchor_findings_with(&[finding], |_| Some("x\nx".into()));
        assert_eq!(
            (anchored[0].start_line, anchored[0].end_line),
            (Some(9), Some(10))
        );
        assert_eq!(anchored[0].resolved_span.as_ref().unwrap().start_line, 2);
        assert!(anchor_findings_with(&anchored, |_| None)[0]
            .resolved_span
            .is_none());
    }

    #[test]
    fn h2b_linear_repeated_prefix() {
        LINE_COMPARISONS.set(0);
        let file = format!("{}b", "a\n".repeat(32000));
        let snippet = format!("{}b", "a\n".repeat(16000));
        assert_eq!(
            anchor_snippet_lines(&file, &snippet, None)
                .unwrap()
                .start_line,
            16001
        );
        assert!((1..=3 * (32001 + 16001)).contains(&LINE_COMPARISONS.get()));
    }

    // trace:TASK-3867 | ai:codex
    fn diff_entries(paths: &[&str], binary: bool) -> Vec<RawDiffEntry> {
        paths
            .iter()
            .map(|p| RawDiffEntry {
                path: (*p).into(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 0,
                deletions: 0,
                patch_bytes: 0,
                non_regular: None,
                is_binary: binary,
            })
            .collect()
    }

    fn inventory(paths: &[&str], binary: bool) -> ClassifiedInventory {
        let entries = diff_entries(paths, binary);
        classify_diff_inventory(&entries, &Default::default(), &[], usize::MAX, |_| false).unwrap()
    }

    #[test]
    fn h2a_digest_frames_paths() {
        let pair = inventory(&["a", "b"], true).inventory_sha256;
        assert_eq!(
            pair,
            "820722b38f0f59d7c5bdbe39d59476b82e641280521335f50b4b359fd5f024e5"
        );
        assert_eq!(pair, inventory(&["b", "a"], true).inventory_sha256);
        assert_ne!(
            pair,
            inventory(&["a:binary_file\nexcluded:b"], true).inventory_sha256
        );
    }

    #[test]
    fn h2a_duplicates_are_ambiguous() {
        let row = FileCoverageEntry {
            path: "a".into(),
            status: FileCoverageStatus::Reviewed,
            reason: None,
        };
        let coverage = verify_coverage_ledger(
            &inventory(&["a"], false),
            &CoverageLedger {
                files: vec![row.clone(), row],
            },
        );
        assert!(!coverage.passed);
        assert_eq!(coverage.reviewed_count, 0);
        assert_eq!(coverage.ambiguous_files, ["a"]);
        let obs = ReviewObservation {
            id: "obs-1".into(),
            path: "a".into(),
            start_line: 1,
            end_line: 1,
            content_sha256: String::new(),
            has_error: false,
        };
        let citations = verify_observation_citations("[[obs-1]]", &[obs.clone(), obs]);
        assert!(!citations.valid);
        assert_eq!(citations.ambiguous_ids, ["obs-1"]);
    }

    #[test]
    fn h2a_token_overflow() {
        assert_eq!(estimate_file_tokens(usize::MAX, 0, 0), usize::MAX / 4 + 1);
        assert_eq!(estimate_file_tokens(0, usize::MAX, 1), usize::MAX);
        let mut files = inventory(&["a.rs", "a_test.rs"], false).reviewable_files;
        files[0].estimated_tokens = usize::MAX;
        let batches = bundle_review_batches(&files, usize::MAX, 2).unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].estimated_tokens, usize::MAX);
    }

    #[test]
    fn h2a_budget_is_a_cap() {
        let files = inventory(&["a", "b"], false).reviewable_files;
        assert_eq!(bundle_review_batches(&files, 32, 2).unwrap().len(), 2);
        let mut entries = diff_entries(&["large.rs", "small.rs"], false);
        entries[0].additions = 3;
        let inv =
            classify_diff_inventory(&entries, &Default::default(), &[], 32, |_| false).unwrap();
        assert_eq!(inv.unreviewed_files.len(), 1);
        assert_eq!(inv.unreviewed_files[0].path, "large.rs");
        assert_eq!(
            inv.unreviewed_files[0].reason,
            "oversize: 36 estimated tokens > cap 32"
        );
        assert_eq!(
            verify_coverage_ledger(&inv, &CoverageLedger::default()).not_reviewable_by_batch,
            inv.unreviewed_files
        );
        let batches = bundle_review_batches(&inv.reviewable_files, 32, 2).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].files, ["small.rs"]);
    }

    /// A file left out because it could not be reviewed (oversize, binary,
    /// non-regular) is reviewable but NOT REVIEWED: it fails the pass and
    /// counts in the coverage denominator. Policy exclusions do not.
    // trace:BUG-2793 | ai:claude
    #[test]
    fn bug2793_unreviewable_files_fail_coverage_and_policy_exclusions_do_not() {
        let mut entries = diff_entries(
            &[
                "big.rs",
                "small.rs",
                "logo.png",
                "link",
                "Cargo.lock",
                "gone.rs",
                "fifo",
            ],
            false,
        );
        entries[0].additions = 3; // 36 tokens > cap 32
        entries[2].is_binary = true;
        entries[3].non_regular = Some(NonRegularKind::Gitlink);
        entries[6].non_regular = Some(NonRegularKind::Other);
        entries[5].kind = FileChangeKind::Deleted;
        let inv =
            classify_diff_inventory(&entries, &Default::default(), &[], 32, |_| false).unwrap();
        assert_eq!(inv.reviewable_files.len(), 1);
        let reviewed = CoverageLedger {
            files: vec![FileCoverageEntry {
                path: "small.rs".into(),
                status: FileCoverageStatus::Reviewed,
                reason: None,
            }],
        };
        let rep = verify_coverage_ledger(&inv, &reviewed);
        assert!(!rep.passed);
        let unreviewed: Vec<_> = rep
            .not_reviewable_by_batch
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(unreviewed, ["big.rs", "fifo", "link", "logo.png"]);
        assert_eq!(rep.total_reviewable, 5);
        assert_eq!(rep.reviewed_count, 1);
        assert_eq!(rep.coverage_rate_pct, 20);

        // Policy exclusions alone keep today's pass.
        let mut policy = diff_entries(&["small.rs", "Cargo.lock", "vendor/x.rs", "link"], false);
        policy[3].non_regular = Some(NonRegularKind::Symlink);
        let mut inv =
            classify_diff_inventory(&policy, &Default::default(), &[], 32, |_| false).unwrap();
        assert_eq!(inv.excluded_files.len(), 2);
        // A link with no recorded targets stays uncovered. trace:BUG-2832 | ai:codex
        let rep = verify_coverage_ledger(&inv, &reviewed);
        assert!(!rep.passed, "{rep:?}");
        assert_eq!(rep.not_reviewable_by_batch[0].path, "link");
        assert_eq!((rep.reviewed_count, rep.total_reviewable), (1, 2));
        // With both targets recorded it is one more reviewed file.
        let mut link = inv.unreviewed_files.pop().unwrap();
        link.reason.push_str(": old → new");
        inv.excluded_files.push(link);
        let rep = verify_coverage_ledger(&inv, &reviewed);
        assert!(rep.passed, "{rep:?}");
        assert!(rep.not_reviewable_by_batch.is_empty());
        assert_eq!((rep.reviewed_count, rep.total_reviewable), (2, 2));
        assert_eq!(rep.coverage_rate_pct, 100);
    }

    #[test]
    fn h2a_single_bracket_citations() {
        let citations = verify_observation_citations("[obs-1] [[obs-2]] [obs-1] obs-3", &[]);
        assert!(!citations.valid);
        assert_eq!(citations.unknown_ids, ["obs-1", "obs-2"]);
    }

    // trace:TASK-3866 | ai:codex
    #[test]
    fn credential_components_at_any_depth() {
        for dir in [".aws", ".ssh"] {
            for prefix in ["", "one/", "one/two/"] {
                assert_eq!(
                    classify_path_exclusion(&format!("{prefix}{dir}/config"), &[]),
                    Some(ExclusionReason::SecretSensitivePath)
                );
            }
            assert_eq!(
                classify_path_exclusion(&format!("{dir}-docs/config"), &[]),
                None
            );
        }
    }

    // trace:TASK-3320 | ai:claude
    #[test]
    fn root_and_nested_credential_paths_are_excluded() {
        for rel in [
            ".aws/credentials",
            ".ssh/config",
            ".gnupg/pubring.kbx",
            ".azure/accessTokens.json",
            ".config/gcloud/application_default_credentials.json",
            ".config/gh/hosts.yml",
            ".docker/config.json",
            ".kube/config",
            ".netrc",
            "_netrc",
            ".git-credentials",
            ".pgpass",
            ".pypirc",
            ".AWS/credentials",
            ".Docker/Config.json",
        ] {
            for prefix in ["", "nested/", "a/b/"] {
                let path = format!("{prefix}{rel}");
                assert_eq!(
                    classify_path_exclusion(&path, &[]),
                    Some(ExclusionReason::SecretSensitivePath),
                    "{path}"
                );
                assert!(is_credential_path(&path), "{path}");
                assert!(is_credential_path(&path.replace('/', "\\")), "{path}");
            }
        }
        for path in [
            ".docker/Dockerfile",
            ".config/nvim/init.lua",
            "gcloud/setup.md",
            "src/netrc.rs",
            ".kube-docs/config",
        ] {
            assert_eq!(classify_path_exclusion(path, &[]), None, "{path}");
            assert!(!is_credential_path(path), "{path}");
        }
    }

    // trace:TASK-3914 | ai:claude
    fn assert_credential_at_every_depth(rel: &str) {
        for prefix in ["", "nested/", "a/b/"] {
            for path in [
                format!("{prefix}{rel}"),
                format!("{prefix}{}", rel.to_ascii_uppercase()),
            ] {
                assert_eq!(
                    classify_path_exclusion(&path, &[]),
                    Some(ExclusionReason::SecretSensitivePath),
                    "{path}"
                );
                assert!(is_credential_path(&path), "{path}");
                assert!(is_credential_path(&path.replace('/', "\\")), "{path}");
            }
        }
    }

    #[test]
    fn credential_npmrc() {
        assert_credential_at_every_depth(".npmrc");
    }

    #[test]
    fn credential_cargo_credentials() {
        assert_credential_at_every_depth(".cargo/credentials");
    }

    #[test]
    fn credential_cargo_credentials_toml() {
        assert_credential_at_every_depth(".cargo/credentials.toml");
    }

    #[test]
    fn credential_vault_token() {
        assert_credential_at_every_depth(".vault-token");
    }

    #[test]
    fn credential_terraformrc() {
        assert_credential_at_every_depth(".terraformrc");
    }

    #[test]
    fn credential_terraform_rc() {
        assert_credential_at_every_depth("terraform.rc");
    }

    #[test]
    fn credential_terraform_d_tfrc() {
        assert_credential_at_every_depth(".terraform.d/credentials.tfrc.json");
    }

    #[test]
    fn credential_gem_credentials() {
        assert_credential_at_every_depth(".gem/credentials");
    }

    #[test]
    fn credential_dockercfg() {
        assert_credential_at_every_depth(".dockercfg");
    }

    #[test]
    fn credential_config_hub() {
        assert_credential_at_every_depth(".config/hub");
    }

    #[test]
    fn credential_pattern_neighbours_stay_reviewable() {
        for path in [
            ".cargo/config",
            "nested/.cargo/env",
            "docs/npmrc.md",
            "terraform/main.tf",
            ".terraform.d/plugins/x",
            ".gem/specs/x.gemspec",
            ".config/hubble.toml",
            "vault-token.rs",
        ] {
            assert_eq!(classify_path_exclusion(path, &[]), None, "{path}");
            assert!(!is_credential_path(path), "{path}");
        }
    }

    #[test]
    fn rename_excludes_either_path() {
        for (old, new) in [(".ssh/config", "public"), ("public", ".ssh/config")] {
            let entry = RawDiffEntry {
                path: new.into(),
                old_path: Some(old.into()),
                kind: FileChangeKind::Renamed,
                additions: 0,
                deletions: 0,
                is_binary: false,
                patch_bytes: 0,
                non_regular: None,
            };
            assert_eq!(
                classify_exclusion(&entry, &[]).unwrap(),
                Some(ExclusionReason::SecretSensitivePath)
            );
        }
    }

    #[test]
    fn runtime_prefix_requires_exact_components() {
        for path in [".aida/cache", ".aida/cache/entry", ".aida/cache-db/entry"] {
            assert_eq!(
                classify_path_exclusion(path, &[]),
                Some(ExclusionReason::AidaSubstrate)
            );
        }
        assert_eq!(
            classify_path_exclusion(".aida/cache-policy.toml", &[]),
            None
        );
    }

    #[test]
    fn config_defaults_only_when_absent() {
        let root = tempfile::tempdir().unwrap();
        let load = || ProjectReviewRulesConfig::load_from_root(root.path());
        assert!(load().unwrap().exclude.is_empty());
        let dir = root.path().join(".aida");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("review-rules.toml");
        std::fs::write(&path, "exclude = ['docs/**'] # comment").unwrap();
        assert_eq!(load().unwrap().exclude, ["docs/**"]);
        for bytes in [b"exclude = [".as_slice(), &[0xff]] {
            std::fs::write(&path, bytes).unwrap();
            assert!(load()
                .unwrap_err()
                .to_string()
                .contains(path.to_str().unwrap()));
        }
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("missing", &path).unwrap();
        assert!(load()
            .unwrap_err()
            .to_string()
            .contains(path.to_str().unwrap()));
    }

    #[test]
    fn test_glob_matches_with_braces_and_doublestar() {
        assert!(glob_matches("**/*.rs", "aida-core/src/lib.rs"));
        assert!(glob_matches("**/*.rs", "lib.rs"));
        assert!(glob_matches(
            "**/*.{ts,tsx,js}",
            "web/src/components/App.TSX"
        ));
        assert!(!glob_matches("**/*.{ts,tsx,js}", "web/src/styles.css"));
        assert!(glob_matches("**/Cargo.toml", "aida-core/Cargo.toml"));
        assert!(glob_matches("**/Cargo.toml", "Cargo.toml"));
    }

    #[test]
    fn test_classify_diff_inventory_and_exclusions() {
        let registry = PlaybookRegistry::default();
        let entries = vec![
            RawDiffEntry {
                path: "aida-core/src/review_engine.rs".to_string(),
                old_path: None,
                kind: FileChangeKind::Added,
                additions: 120,
                deletions: 0,
                is_binary: false,
                patch_bytes: 4800,
                non_regular: None,
            },
            RawDiffEntry {
                path: "Cargo.lock".to_string(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 40,
                deletions: 10,
                is_binary: false,
                patch_bytes: 1600,
                non_regular: None,
            },
            RawDiffEntry {
                path: ".env.production".to_string(),
                old_path: None,
                kind: FileChangeKind::Added,
                additions: 5,
                deletions: 0,
                is_binary: false,
                patch_bytes: 200,
                non_regular: None,
            },
            RawDiffEntry {
                path: "old_deprecated.rs".to_string(),
                old_path: None,
                kind: FileChangeKind::Deleted,
                additions: 0,
                deletions: 80,
                is_binary: false,
                patch_bytes: 2000,
                non_regular: None,
            },
            RawDiffEntry {
                path: "docs/legacy/notes.md".to_string(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 10,
                deletions: 2,
                is_binary: false,
                patch_bytes: 400,
                non_regular: None,
            },
        ];

        let user_excludes = vec!["docs/legacy/**".to_string()];
        let inv =
            classify_diff_inventory(&entries, &registry, &user_excludes, usize::MAX, |path| {
                path.ends_with("review_engine.rs")
            })
            .unwrap();

        assert_eq!(inv.reviewable_files.len(), 1);
        assert_eq!(
            inv.reviewable_files[0].path,
            "aida-core/src/review_engine.rs"
        );
        assert_eq!(inv.reviewable_files[0].playbook_id, "rust");
        assert!(inv.reviewable_files[0].has_trace_comment);

        assert_eq!(inv.excluded_files.len(), 4);
        let reasons: BTreeMap<String, String> = inv
            .excluded_files
            .iter()
            .map(|e| (e.path.clone(), e.reason.clone()))
            .collect();
        assert_eq!(
            reasons.get("Cargo.lock").map(String::as_str),
            Some("generated_or_lockfile")
        );
        assert_eq!(
            reasons.get(".env.production").map(String::as_str),
            Some("secret_sensitive_path")
        );
        assert_eq!(
            reasons.get("old_deprecated.rs").map(String::as_str),
            Some("pure_deletion")
        );
        assert_eq!(
            reasons.get("docs/legacy/notes.md").map(String::as_str),
            Some("user_excluded:docs/legacy/**")
        );
    }

    #[test]
    fn test_custom_playbook_merge_and_override() {
        let custom = vec![
            CustomPathRule {
                id: "gate_strict".to_string(),
                pattern: "**/gate/**/*.rs".to_string(),
                checklist: "- Verify gate authority never fails open.".to_string(),
                merge_builtin: true,
            },
            CustomPathRule {
                id: "rust".to_string(),
                pattern: "**/*.proto".to_string(),
                checklist: "- Ensure field numbers are never reused.".to_string(),
                merge_builtin: false,
            },
        ];
        let reg = PlaybookRegistry::new(custom).unwrap();

        let merged = reg.resolve("aida-cli-lib/src/gate/review_verdict.rs");
        assert_eq!(merged.id, "rust+gate_strict");
        assert!(merged.checklist.contains("Flag any `.unwrap()`"));
        assert!(merged
            .checklist
            .contains("Verify gate authority never fails open."));

        let replaced = reg.resolve("proto/aida.proto");
        let unrelated = reg.resolve("other.rs");
        assert_ne!(replaced.id, unrelated.id);
        assert_eq!(replaced.active_facets, ["rust"]);
        assert!(unrelated.active_facets.is_empty());
        assert!(!unrelated.checklist.contains("field numbers"));
        assert_eq!(
            replaced.checklist,
            "- Ensure field numbers are never reused."
        );
    }

    #[test]
    fn test_diff_triggered_rust_content_facets_zero_overhead_when_absent() {
        let reg = PlaybookRegistry::default();
        let base = reg.resolve("src/pure_math.rs");

        // Pure arithmetic file triggers zero conditional facets
        let pure_enriched = reg.enrich_with_content_facets(
            base.clone(),
            &[(
                "pure_math.rs",
                "pub fn add(a: i32, b: i32) -> i32 { a + b }",
            )],
        );
        assert!(pure_enriched.active_facets.is_empty());
        assert!(!pure_enriched.checklist.contains("Conditional Facet:"));

        // File using Command::new and unsafe triggers only io_subprocess_security and unsafe_ffi
        let io_unsafe_sample = "\
            use std::process::Command;
            pub fn run() {
                let _ = Command::new(\"git\").status();
                unsafe { libc::getpid(); }
            }
        ";
        let enriched = reg.enrich_with_content_facets(base, &[("src/run.rs", io_unsafe_sample)]);
        assert_eq!(
            enriched.active_facets,
            vec![
                "rust_unsafe_ffi".to_string(),
                "rust_io_subprocess_security".to_string()
            ]
        );
        assert!(enriched.checklist.contains("rust_unsafe_ffi"));
        assert!(enriched.checklist.contains("rust_io_subprocess_security"));
        assert!(!enriched.checklist.contains("rust_macros"));
        assert!(!enriched.checklist.contains("rust_async_concurrency"));
    }

    // trace:TASK-b6b1278890774ef993d2ebc327862470-1364.AC2 | ai:codex
    #[test]
    fn h2c_rust_facets_follow_sample_paths() {
        let reg = PlaybookRegistry::default();
        let mut pb = reg.resolve("a.rs");
        pb.id = "custom".into();
        let samples = [("a.Rs", "unsafe {"), ("a.py", "Command::new(")];
        let enriched = reg.enrich_with_content_facets(pb.clone(), &samples);
        assert_eq!(enriched.active_facets, ["rust_unsafe_ffi"]);
        pb.id = "rust-custom".into();
        assert!(reg
            .enrich_with_content_facets(pb, &samples[1..])
            .active_facets
            .is_empty());
    }

    // trace:TASK-b6b1278890774ef993d2ebc327862470-1364.AC1 | ai:codex
    #[test]
    fn h2c_equal_stems_in_different_directories_stay_separate() {
        assert_eq!(
            canonical_module_stem("src/foo.rs"),
            canonical_module_stem("src/tests/foo_tests.rs")
        );
        let files = inventory(
            &["A/src/file.rs", "a/src/file_test.rs", "a/tests/file.rs"],
            false,
        )
        .reviewable_files;
        let batches = bundle_review_batches(&files, usize::MAX, 10).unwrap();
        assert_eq!(batches.len(), 3);
        assert!(batches.iter().all(|batch| batch.files.len() == 1));
    }

    #[test]
    fn test_bundle_review_batches_pairs_tests_and_respects_budget() {
        let files = vec![
            ReviewableFile {
                path: "src/parser.rs".to_string(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 50,
                deletions: 10,
                estimated_tokens: 800,
                playbook_id: "rust".to_string(),
                has_trace_comment: true,
            },
            ReviewableFile {
                path: "tests/parser_test.rs".to_string(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 40,
                deletions: 0,
                estimated_tokens: 600,
                playbook_id: "rust".to_string(),
                has_trace_comment: true,
            },
            ReviewableFile {
                path: "src/alpha.rs".to_string(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 100,
                deletions: 20,
                estimated_tokens: 1500,
                playbook_id: "rust".to_string(),
                has_trace_comment: true,
            },
            ReviewableFile {
                path: "src/beta.rs".to_string(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 100,
                deletions: 20,
                estimated_tokens: 1500,
                playbook_id: "rust".to_string(),
                has_trace_comment: true,
            },
        ];

        // Budget 2000 tokens: parser.rs + parser_test.rs (1400 tokens) pair into `module:src/parser`,
        // while alpha.rs (1500) and beta.rs (1500) split into two separate playbook batches.
        let batches = bundle_review_batches(&files, 2000, 4).unwrap();
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].label, "module:src/parser");
        assert_eq!(
            batches[0].files,
            vec![
                "src/parser.rs".to_string(),
                "tests/parser_test.rs".to_string()
            ]
        );
        assert_eq!(batches[0].estimated_tokens, 1400);
        assert_eq!(batches[1].files, vec!["src/alpha.rs".to_string()]);
        assert_eq!(batches[2].files, vec!["src/beta.rs".to_string()]);

        // Verify generic stems (`lib.rs`, `mod.rs`) across different crates do not collide
        assert_ne!(
            canonical_module_stem("aida-core/src/lib.rs"),
            canonical_module_stem("aida-cli-lib/src/lib.rs")
        );
    }

    #[test]
    fn test_verify_coverage_ledger_enforces_100_percent_accountability() {
        let inv = ClassifiedInventory {
            reviewable_files: vec![
                ReviewableFile {
                    path: "src/a.rs".to_string(),
                    old_path: None,
                    kind: FileChangeKind::Modified,
                    additions: 10,
                    deletions: 2,
                    estimated_tokens: 150,
                    playbook_id: "rust".to_string(),
                    has_trace_comment: true,
                },
                ReviewableFile {
                    path: "src/b.rs".to_string(),
                    old_path: None,
                    kind: FileChangeKind::Modified,
                    additions: 20,
                    deletions: 5,
                    estimated_tokens: 300,
                    playbook_id: "rust".to_string(),
                    has_trace_comment: true,
                },
            ],
            unreviewed_files: Vec::new(),
            excluded_files: Vec::new(),
            inventory_sha256: "abc".to_string(),
        };

        let incomplete_ledger = CoverageLedger {
            files: vec![
                FileCoverageEntry {
                    path: "src/a.rs".to_string(),
                    status: FileCoverageStatus::Reviewed,
                    reason: None,
                },
                FileCoverageEntry {
                    path: "src/b.rs".to_string(),
                    status: FileCoverageStatus::Skipped,
                    reason: Some("   ".to_string()),
                },
            ],
        };

        let rep = verify_coverage_ledger(&inv, &incomplete_ledger);
        assert!(!rep.passed);
        assert_eq!(rep.skipped_without_reason, vec!["src/b.rs".to_string()]);
        assert_eq!(rep.coverage_rate_pct, 50);

        let complete_ledger = CoverageLedger {
            files: vec![
                FileCoverageEntry {
                    path: "src/a.rs".to_string(),
                    status: FileCoverageStatus::Reviewed,
                    reason: None,
                },
                FileCoverageEntry {
                    path: "src/b.rs".to_string(),
                    status: FileCoverageStatus::Skipped,
                    reason: Some("Fixture-only rename validated by a.rs".to_string()),
                },
            ],
        };
        let rep_ok = verify_coverage_ledger(&inv, &complete_ledger);
        assert!(rep_ok.passed);
        assert_eq!(rep_ok.coverage_rate_pct, 100);
    }

    // trace:BUG-2929 | ai:claude
    #[test]
    fn bug2929_unknown_status_keeps_findings_but_never_counts_as_coverage() {
        let file = |path: &str| {
            serde_json::json!({"path": path, "kind": "modified", "additions": 1, "deletions": 0,
                "estimated_tokens": 1, "playbook_id": "p", "has_trace_comment": false})
        };
        let inventory = serde_json::json!({"reviewable_files": [file("a.rs"), file("b.rs")],
            "unreviewed_files": [], "excluded_files": [], "inventory_sha256": "x"});
        let inventory: ClassifiedInventory = serde_json::from_value(inventory).unwrap();
        let check = |files: &str| {
            let row = r#"{"path":"a.rs","severity":"high","category":"bug","message":"m"}"#;
            let raw = format!(r#"{{"findings":[{row},{row}],"files":[{files}]}}"#);
            let (findings, ledger) = parse_runner_findings_json(&raw).unwrap();
            assert_eq!(findings.len(), 2, "{files}");
            verify_coverage_ledger(&inventory, &ledger)
        };
        let good = r#"{"path":"a.rs","status":"reviewed"}"#;
        let good_b = r#"{"path":"b.rs","status":"reviewed","reason":null}"#;
        assert!(check(&format!("{good},{good_b}")).passed);
        for status in [
            r#","status":"Reviewed.""#,
            r#","status":" reviewed""#,
            r#","status":"not_understood""#,
            r#","status":null"#,
            r#","status":7"#,
            "",
        ] {
            let bad = format!(r#"{{"path":"a.rs"{status}}}"#);
            let report = check(&format!("{bad},{good_b}"));
            assert_eq!((report.passed, report.reviewed_count), (false, 1));
            assert_eq!(report.unaccounted_files, ["a.rs"], "{bad}");
            // A valid entry beside the bad one is ambiguous, in both orders.
            for pair in [format!("{good},{bad}"), format!("{bad},{good}")] {
                let report = check(&format!("{pair},{good_b}"));
                assert_eq!((report.passed, report.reviewed_count), (false, 1), "{pair}");
                assert_eq!(report.ambiguous_files, ["a.rs"], "{pair}");
            }
            let ledger_file = format!(r#"{{"files":[{bad}]}}"#);
            assert!(serde_json::from_str::<CoverageLedger>(&ledger_file).is_err());
        }
        for entry in [
            r#"{"path":7,"status":"reviewed"}"#,
            r#"{"status":"reviewed"}"#,
            r#"{"path":"a.rs","status":"reviewed","reason":7}"#,
        ] {
            let raw = format!(r#"{{"findings":[],"files":[{entry}]}}"#);
            assert!(parse_runner_findings_json(&raw).is_err(), "{entry}");
        }
    }

    // trace:BUG-2931 | ai:antigravity
    #[test]
    fn bug2931_case_insensitive_status_and_single_json_object_extraction() {
        let raw = "Summary {not json}:\n```json\n{\"findings\":[{\"path\":\"a.rs\",\"severity\":\"high\",\"category\":\"bug\",\"message\":\"see {\\\"findings\\\":[]}\"}],\"files\":[{\"path\":\"a.rs\",\"status\":\"Reviewed\"},{\"path\":\"b.rs\",\"status\":\"SKIPPED\",\"reason\":\"gen\"}]}\n```\nDone.";
        let (rows, ledger) = parse_runner_findings_json(raw).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(ledger.files[0].status, FileCoverageStatus::Reviewed);
        assert_eq!(ledger.files[1].status, FileCoverageStatus::Skipped);
        let noise = r#"Note {"meta":1} Answer {"findings":[],"files":[{"path":"a.rs","status":"REVIEWED"}]}"#;
        assert_eq!(
            parse_runner_findings_json(noise).unwrap().1.files[0].status,
            FileCoverageStatus::Reviewed
        );
        let two = r#"{"findings":[],"files":[{"path":"a.rs","status":"reviewed"}]} {"findings":[],"files":[{"path":"b.rs","status":"reviewed"}]}"#;
        assert!(parse_runner_findings_json(two)
            .unwrap_err()
            .contains("multiple JSON"));
    }

    #[test]
    fn test_anchor_snippet_lines_exact_and_whitespace_tolerant() {
        let source = "\
fn alpha() {
    let x = 1;
}

fn beta() {
    if condition() {
        let danger = compute().unwrap();
        process(danger);
    }
}
";
        // Exact match
        let span = anchor_snippet_lines(
            source,
            "        let danger = compute().unwrap();\n        process(danger);",
            None,
        )
        .expect("should anchor exact snippet");
        assert_eq!(span.start_line, 7);
        assert_eq!(span.end_line, 8);
        assert_eq!(span.match_kind, "exact");

        // Whitespace-drifted snippet from LLM
        let drifted = anchor_snippet_lines(
            source,
            "let danger = compute().unwrap();\nprocess(danger);",
            Some(5),
        )
        .expect("should anchor whitespace-drifted snippet");
        assert_eq!(drifted.start_line, 7);
        assert_eq!(drifted.end_line, 8);
        assert_eq!(drifted.match_kind, "trimmed_whitespace");
    }

    #[test]
    fn test_verify_observation_citations() {
        let observations = vec![
            ReviewObservation {
                id: "obs-000001".to_string(),
                path: "src/lib.rs".to_string(),
                start_line: 10,
                end_line: 25,
                content_sha256: "deadbeef".to_string(),
                has_error: false,
            },
            ReviewObservation {
                id: "obs-000002".to_string(),
                path: "src/missing.rs".to_string(),
                start_line: 0,
                end_line: 0,
                content_sha256: "".to_string(),
                has_error: true,
            },
        ];

        let good_report = "Verified callers in `src/lib.rs` [[obs-000001]].";
        let res_ok = verify_observation_citations(good_report, &observations);
        assert!(res_ok.valid);
        assert_eq!(res_ok.cited_ids, vec!["obs-000001".to_string()]);

        let bad_report =
            "Checked [[obs-000001]], errored [[obs-000002]], and hallucinated [[obs-999999]].";
        let res_bad = verify_observation_citations(bad_report, &observations);
        assert!(!res_bad.valid);
        assert_eq!(res_bad.unknown_ids, vec!["obs-999999".to_string()]);
        assert_eq!(res_bad.errored_ids, vec!["obs-000002".to_string()]);
    }

    // trace:STORY-3120 | ai:claude
    #[test]
    fn s6_polyglot_and_hdl_playbooks_match_and_carry_checklists() {
        let reg = PlaybookRegistry::default();
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "c_cpp",
                &[
                    "src/engine.c",
                    "src/engine.cpp",
                    "lib/a.cc",
                    "x.cxx",
                    "include/engine.h",
                    "include/engine.hpp",
                    "a.hh",
                    "a.hxx",
                ],
                &["use-after-free", "memcpy", "noexcept"],
            ),
            (
                "java_kotlin",
                &[
                    "src/main/java/com/acme/Parser.java",
                    "app/src/Main.kt",
                    "build.gradle.kts",
                ],
                &["try-with-resources", "use {}", "hashCode", "!!"],
            ),
            (
                "matlab",
                &["dsp/kalman_filter.m"],
                &["A\\b", "1-based", "preallocation"],
            ),
            (
                "hdl_rtl",
                &[
                    "rtl/axi_fifo.v",
                    "rtl/defs.vh",
                    "rtl/axi_fifo.sv",
                    "rtl/pkg.svh",
                    "rtl/uart_rx.vhd",
                    "rtl/uart_tx.vhdl",
                ],
                &["always_comb", "<=", "synchronizer"],
            ),
        ];
        for (id, paths, needles) in cases {
            for path in *paths {
                let pb = reg.resolve(path);
                assert_eq!(pb.id, *id, "{path}");
                for needle in *needles {
                    assert!(pb.checklist.contains(needle), "{id} lacks {needle:?}");
                }
            }
        }
        // Lookalikes stay on their own or the general playbook.
        for (path, id) in [
            ("a.mk", "general"),
            ("a.vue", "general"),
            ("a.svg", "general"),
            ("a.json", "config_data"),
            ("a.hs", "general"),
        ] {
            assert_eq!(reg.resolve(path).id, id, "{path}");
        }
        // Content facets stay Rust-only.
        let pb = reg.enrich_with_content_facets(reg.resolve("a.cpp"), &[("a.cpp", "unsafe {")]);
        assert!(pb.active_facets.is_empty());
    }

    // trace:STORY-3120 | ai:claude
    #[test]
    fn s6_junit_and_testbench_companions_share_a_stem() {
        let pairs = [
            (
                "src/main/java/com/acme/Parser.java",
                "src/test/java/com/acme/ParserTest.java",
            ),
            (
                "src/main/kotlin/Parser.kt",
                "src/test/kotlin/ParserTests.kt",
            ),
            ("rtl/axi_fifo.sv", "rtl/axi_fifo_tb.sv"),
            ("rtl/uart_rx.vhd", "rtl/tb_uart_rx.vhd"),
        ];
        for (src, test) in pairs {
            assert_eq!(
                canonical_module_stem(src),
                canonical_module_stem(test),
                "{test}"
            );
        }
        assert_eq!(canonical_module_stem("src/contest.rs"), "src/contest");
        assert_eq!(canonical_module_stem("src/Latest.java"), "src/latest");
        assert_eq!(canonical_module_stem("src/Test.java"), "src/test");
        assert_eq!(canonical_module_stem("src/Foo_Test.java"), "src/foo");
        assert_eq!(canonical_module_stem("rtl/tb_.sv"), "rtl/tb_");
        // Other directories never pair across the mirror.
        assert_ne!(
            canonical_module_stem("a/src/main/java/Parser.java"),
            canonical_module_stem("b/src/test/java/ParserTest.java")
        );
        let file = |path: &str| ReviewableFile {
            path: path.into(),
            old_path: None,
            kind: FileChangeKind::Modified,
            additions: 10,
            deletions: 0,
            estimated_tokens: 200,
            playbook_id: "hdl_rtl".into(),
            has_trace_comment: false,
        };
        let batches =
            bundle_review_batches(&[file("rtl/fifo.sv"), file("rtl/fifo_tb.sv")], 10_000, 8)
                .unwrap();
        assert_eq!(batches.len(), 1);
        assert!(
            batches[0].label.starts_with("module:"),
            "{:?}",
            batches[0].label
        );
    }

    fn snippetless(path: &str, message: &str) -> RawReviewFinding {
        RawReviewFinding {
            path: path.into(),
            severity: "medium".into(),
            category: "bug".into(),
            message: message.into(),
            existing_code: None,
            suggestion_code: None,
            start_line: None,
            end_line: None,
            resolved_span: None,
            anchor_status: None,
        }
    }

    // trace:TASK-3618 | ai:claude
    #[test]
    fn snippetless_code_finding_without_a_real_match_stays_unlocated() {
        let content = "#[derive(Debug)]\nstruct Foo;\n\nfn bar() {}\n";
        let anchored = anchor_findings_with(
            &[snippetless("src/lib.rs", "Error handling is missing here")],
            |_| Some(content.to_string()),
        );
        let f = &anchored[0];
        assert_eq!(f.anchor_status.as_deref(), Some("no_snippet"));
        assert_eq!((f.start_line, f.end_line), (None, None));
        assert!(f.resolved_span.is_none() && f.existing_code.is_none());

        // A token absent from the file is not a match either.
        assert_eq!(
            infer_doc_or_omission_anchor("src/lib.rs", content, "`missing_fn` is wrong"),
            None
        );
        // A Markdown-looking path is required for the heading fallback;
        // a `.txt` or extensionless path gets none.
        assert_eq!(
            infer_doc_or_omission_anchor("NOTES.txt", "# heading\n", "x"),
            None
        );
    }

    // trace:TASK-3618 | ai:claude
    #[test]
    fn snippetless_code_finding_with_a_real_match_is_anchored() {
        let content = "#[derive(Debug)]\nstruct Foo;\n\nfn bar() {}\n";
        let anchored = anchor_findings_with(
            &[snippetless("src/lib.rs", "`bar` swallows the error")],
            |_| Some(content.to_string()),
        );
        let f = &anchored[0];
        assert_eq!(f.anchor_status.as_deref(), Some("inferred_doc"));
        assert_eq!((f.start_line, f.end_line), (Some(4), Some(4)));
        assert_eq!(f.existing_code.as_deref(), Some("fn bar() {}"));
    }

    // trace:TASK-3696 | ai:codex
    #[test]
    fn snippetless_identifier_matches_require_boundaries() {
        let content = "// barrier\nlet foo_bar = 0;\nlet bar2 = 0;\nlet ébar = 0;";
        assert_eq!(
            infer_doc_or_omission_anchor("src/lib.rs", content, "`bar`"),
            None
        );
        for line in ["bar()", "bar = 0"] {
            let content = format!("{content}\n{line}");
            assert_eq!(
                infer_doc_or_omission_anchor("src/lib.rs", &content, "`bar`"),
                Some((5, 5, line.to_string()))
            );
        }
        assert_eq!(
            infer_doc_or_omission_anchor("src/lib.rs", "fooxbar()\nfoo.bar()", "`foo.bar`"),
            Some((2, 2, "foo.bar()".to_string()))
        );
    }

    // trace:TASK-3696 | ai:codex
    #[test]
    fn snippetless_issue_reference_cannot_match_a_longer_number() {
        assert_eq!(
            infer_doc_or_omission_anchor("src/lib.rs", "// #123", "#12"),
            None
        );
        assert_eq!(
            infer_doc_or_omission_anchor("src/lib.rs", "// #123\n// #12a", "#12"),
            Some((2, 2, "// #12a".to_string()))
        );
    }

    // trace:TASK-3618 | ai:claude
    #[test]
    fn snippetless_doc_finding_falls_back_to_first_heading_outside_fences() {
        let content = "Intro text.\n\n```sh\n# not a heading\n```\n\n#hashtag\n## Install\n";
        let anchored = anchor_findings_with(
            &[snippetless(
                "docs/Guide.MD",
                "Missing a section on upgrades",
            )],
            |_| Some(content.to_string()),
        );
        let f = &anchored[0];
        assert_eq!(f.anchor_status.as_deref(), Some("inferred_doc"));
        assert_eq!(f.start_line, Some(8));
        assert_eq!(f.existing_code.as_deref(), Some("## Install"));

        // A Markdown file with no heading and no match stays unlocated.
        assert_eq!(
            infer_doc_or_omission_anchor("README.md", "plain text\n", "x"),
            None
        );
    }

    // trace:TASK-3689 | ai:codex
    #[test]
    fn snippetless_doc_finding_tracks_opening_fence() {
        for (case, content, heading_line) in [
            ("different marker", "```sh\n~~~\n# comment\n```\n# Title", 5),
            (
                "shorter marker run",
                "````\n```\n# comment\n````\n# Title",
                5,
            ),
            ("equal marker run", "~~~\n# comment\n~~~\n# Title", 4),
            ("longer marker run", "```\n# comment\n```` \t\n# Title", 4),
            ("closing suffix", "```\n```sh\n# comment\n```\n# Title", 5),
            (
                "inline code spans",
                "```code```\n\n```more```\n\n# Title",
                5,
            ),
        ] {
            assert_eq!(
                infer_doc_or_omission_anchor("README.md", content, "Missing a section"),
                Some((heading_line, heading_line, "# Title".to_string())),
                "{case}"
            );
        }
        assert_eq!(
            infer_doc_or_omission_anchor("README.md", "````\n```\n# comment", "Missing a section"),
            None
        );
    }

    // trace:TASK-4019 | ai:codex
    #[test]
    fn snippetless_doc_finding_limits_fence_indentation() {
        for marker in ["```", "~~~"] {
            for (indent, is_fence) in [("", true), ("   ", true), ("    ", false), (" \t", false)] {
                let delimiter = format!("{indent}{marker}");
                assert_eq!(
                    first_markdown_heading(&[&delimiter, "# Inside", marker, "# Outside"]),
                    Some(if is_fence { 3 } else { 1 }),
                    "opening {delimiter:?}"
                );
                assert_eq!(
                    first_markdown_heading(&[marker, &delimiter, "# After"]),
                    if is_fence { Some(2) } else { None },
                    "closing {delimiter:?}"
                );
            }
        }
    }
    // trace:TASK-3695 | ai:codex
    #[test]
    fn first_markdown_heading_requires_zero_to_three_leading_spaces() {
        for heading in ["# x", " # x", "  # x", "   # x"] {
            assert_eq!(first_markdown_heading(&[heading]), Some(0), "{heading:?}");
        }
        for code in ["    # x", "     # x", "\t# x", "  \t# x", "\u{a0}# x"] {
            assert_eq!(first_markdown_heading(&[code]), None, "{code:?}");
        }
        assert_eq!(
            first_markdown_heading(&["    # x", "    code", "", "   # Title"]),
            Some(3)
        );
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn s7_s8_telemetry_f_beta_codegraph_and_consolidation() {
        let mut contents = BTreeMap::new();
        contents.insert(
            "docs/guide.md".to_string(),
            "# Title\n\n## Architecture\nDetails here.\n".to_string(),
        );
        let doc_finding = RawReviewFinding {
            path: "docs/guide.md".into(),
            severity: "medium".into(),
            category: "documentation".into(),
            message: "Missing section under `Architecture`".into(),
            existing_code: None,
            suggestion_code: None,
            start_line: None,
            end_line: None,
            resolved_span: None,
            anchor_status: None,
        };
        let anchored = anchor_findings_with(&[doc_finding], |p| contents.get(p).cloned());
        assert_eq!(anchored[0].anchor_status.as_deref(), Some("inferred_doc"));
        assert_eq!(anchored[0].start_line, Some(3));

        let unescaped = r#"{"findings":[{"path":"src/a.rs","severity":"high","category":"bug","message":"Call "foo()" fails when x > 0"}]}"#;
        let (parsed, cov) = parse_runner_findings_json(unescaped).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(cov.files.is_empty());
        assert!(parse_runner_findings_json(r#"{"findings":[{"path":"src/a.rs""#).is_err());

        let dismissed = vec![DismissedReviewFinding {
            finding: anchored[0].clone(),
            dismissal_reason: "false positive".into(),
        }];
        let sarif = findings_to_sarif_json_with_telemetry(&anchored, &dismissed, None);
        let extracted = extract_confirmed_findings_from_sarif(&sarif);
        assert_eq!(extracted.len(), 1);

        assert_eq!(compute_f_beta_score(0.8, 0.8, 0.5), 0.8);
        assert_eq!(compute_f_beta_score(0.0, 0.8, 0.5), 0.0);
        assert_eq!(compute_severity_weighted_score(1, 2, 3, 4), 30);

        let f_a = RawReviewFinding {
            path: "src/lib.rs".into(),
            severity: "medium".into(),
            category: "bug".into(),
            message: "Short msg".into(),
            existing_code: Some("let x = 1;".into()),
            suggestion_code: Some("let x = 2;".into()),
            start_line: Some(10),
            end_line: Some(10),
            resolved_span: None,
            anchor_status: Some("exact".into()),
        };
        let f_b = RawReviewFinding {
            severity: "high".into(),
            message: "Detailed explanation of the same defect".into(),
            start_line: Some(10),
            end_line: Some(10),
            ..f_a.clone()
        };
        let (deduped, folded) = consolidate_cross_batch_findings(vec![f_b, f_a]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(folded.len(), 1);
        assert_eq!(deduped[0].severity, "high");

        let (addressed, evaluable, rate) =
            compute_addressed_findings_with(&deduped, |_| Some("let x = 2;\n".into()));
        assert_eq!((addressed, evaluable, rate), (1, 1, Some(100)));

        let diff = "@@ -10,2 +20,3 @@\n+a\n+b\n+c\n";
        assert_eq!(parse_unified_diff_new_line_ranges(diff), vec![(20, 22)]);

        let cg = CodegraphReviewContext {
            index_path: ".codegraph/codegraph.db".into(),
            total_touched_symbols: 1,
            total_untouched_external_callers: 1,
            file_fan_in: vec![CodegraphFileFanIn {
                file_path: "src/lib.rs".into(),
                distinct_caller_files: 7,
                inbound_edges: 12,
                is_high_fan_in_hub: true,
            }],
            touched_symbols: vec![CodegraphTouchedSymbol {
                file_path: "src/lib.rs".into(),
                name: "run`x".into(),
                kind: "function".into(),
                start_line: 1,
                end_line: 5,
                signature: Some("fn run()".into()),
                total_external_callers: 1,
                untouched_external_callers: 1,
                sample_callers: vec![CodegraphCrossFileEdge {
                    file_path: "src/main.rs".into(),
                    symbol_name: "main".into(),
                    symbol_kind: "function".into(),
                    line: 10,
                    signature: Some("fn main()".into()),
                    is_untouched_in_diff: true,
                    body_snippet: Some("fn main() {\n    run();\n}".into()),
                }],
                sample_callees: Vec::new(),
            }],
        };
        let md = format_codegraph_batch_context_markdown(&cg, Some(&["src/lib.rs".to_string()]));
        assert!(md.contains("CodeGraph"), "{md}");
        assert!(md.contains("src/main.rs") && md.contains("line 10"), "{md}");

        let cg_zero = CodegraphReviewContext {
            index_path: ".codegraph/codegraph.db".into(),
            total_touched_symbols: 1,
            total_untouched_external_callers: 0,
            file_fan_in: Vec::new(),
            touched_symbols: vec![CodegraphTouchedSymbol {
                file_path: "src/deprecated.tsx".into(),
                name: "ShapeLayer".into(),
                kind: "function".into(),
                start_line: 10,
                end_line: 40,
                signature: None,
                total_external_callers: 0,
                untouched_external_callers: 0,
                sample_callers: Vec::new(),
                sample_callees: Vec::new(),
            }],
        };
        let md_zero = format_codegraph_batch_context_markdown(
            &cg_zero,
            Some(&["src/deprecated.tsx".to_string()]),
        );
        assert!(
            md_zero.contains("Inbound External Callers**: 0"),
            "{md_zero}"
        );

        let reg = PlaybookRegistry::new(Vec::new()).unwrap();
        let inv = classify_with_exclusions(
            &[RawDiffEntry {
                path: "src/lib.rs".into(),
                old_path: None,
                kind: FileChangeKind::Modified,
                additions: 5,
                deletions: 1,
                patch_bytes: 120,
                is_binary: false,
                non_regular: None,
            }],
            &reg,
            &[],
            12_000,
            |_| true,
        );
        let cov = verify_coverage_ledger(
            &inv,
            &CoverageLedger {
                files: vec![FileCoverageEntry {
                    path: "src/lib.rs".into(),
                    status: FileCoverageStatus::Reviewed,
                    reason: None,
                }],
            },
        );
        let forge_md = format_forge_review_markdown(
            "pr",
            Some("deadbeef123456"),
            &inv,
            Some(&cov),
            &[("STORY-3120".into(), "Turnkey PR/MR Review".into())],
            &deduped,
        );
        assert!(
            forge_md.contains("## AIDA Deterministic Code Review"),
            "{forge_md}"
        );
        assert!(
            forge_md.contains("STORY-3120") && forge_md.contains("```suggestion"),
            "{forge_md}"
        );
    }

    // trace:TASK-3623 | ai:claude
    #[test]
    fn consolidate_keeps_higher_severity_primary_regardless_of_order() {
        let base = RawReviewFinding {
            path: "src/lib.rs".into(),
            severity: "low".into(),
            category: "bug".into(),
            message: "Style nit on this line".into(),
            existing_code: None,
            suggestion_code: None,
            start_line: Some(10),
            end_line: Some(10),
            resolved_span: None,
            anchor_status: None,
        };
        let unknown = RawReviewFinding {
            severity: "sev-unknown".into(),
            ..base.clone()
        };
        let (kept, _) = consolidate_cross_batch_findings(vec![base.clone(), unknown.clone()]);
        assert_eq!(kept, vec![unknown.clone()]);
        assert_eq!(
            findings_exceeding_threshold(&kept, "critical")
                .unwrap()
                .len(),
            1
        );

        let anchored = RawReviewFinding {
            resolved_span: Some(AnchoredSpan {
                start_line: 30,
                end_line: 30,
                match_kind: "exact".into(),
            }),
            anchor_status: Some("exact".into()),
            ..base.clone()
        };
        for other in [
            RawReviewFinding {
                resolved_span: Some(AnchoredSpan {
                    start_line: 40,
                    end_line: 40,
                    match_kind: "exact".into(),
                }),
                ..anchored.clone()
            },
            RawReviewFinding {
                anchor_status: Some("trimmed_whitespace".into()),
                ..anchored.clone()
            },
        ] {
            for pair in [
                vec![anchored.clone(), other.clone()],
                vec![other.clone(), anchored.clone()],
            ] {
                let (kept, folded) = consolidate_cross_batch_findings(pair);
                assert_eq!(kept, vec![anchored.clone()]);
                assert_eq!(folded.len(), 1);
                assert_eq!(folded[0].finding, other);
            }
        }
        let code = RawReviewFinding {
            message: "`alpha_fn` `beta_fn`".into(),
            ..base.clone()
        };
        let doc = RawReviewFinding {
            path: "guide.md".into(),
            message: "`alpha_fn` `beta_fn` `gamma_fn` `delta_fn`".into(),
            ..unknown
        };
        let independent = RawReviewFinding {
            path: "api.md".into(),
            severity: "medium".into(),
            message: "`gamma_fn` `delta_fn`".into(),
            ..base.clone()
        };
        let (kept, folded) = consolidate_cross_batch_findings(vec![
            code,
            independent.clone(),
            doc.clone(),
            independent.clone(),
        ]);
        assert_eq!(kept[0].severity, doc.severity);
        assert_eq!(kept[1..], [independent.clone(), independent]);
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].finding, doc);
        let same_line_high = RawReviewFinding {
            severity: "high".into(),
            message: "Distinct overflow defect on this line".into(),
            ..base.clone()
        };
        let ids_medium = RawReviewFinding {
            path: "src/a.rs".into(),
            severity: "medium".into(),
            message: "`alpha_fn` calls `beta_fn` with `gamma_val`".into(),
            start_line: Some(3),
            end_line: Some(3),
            ..base.clone()
        };
        let ids_critical = RawReviewFinding {
            path: "src/b.rs".into(),
            severity: "critical".into(),
            message: "`alpha_fn` leaks `beta_fn` state into `gamma_val`".into(),
            start_line: Some(40),
            end_line: Some(40),
            ..base.clone()
        };
        let doc_high = RawReviewFinding {
            path: "docs/guide.md".into(),
            severity: "high".into(),
            message: "Docs for `delta_fn` and `epsilon_fn` are wrong".into(),
            start_line: Some(1),
            end_line: Some(1),
            ..base.clone()
        };
        let code_low_for_doc = RawReviewFinding {
            path: "src/c.rs".into(),
            message: "`delta_fn` disagrees with `epsilon_fn`".into(),
            start_line: Some(7),
            end_line: Some(7),
            ..base.clone()
        };
        let all = [
            base,
            same_line_high,
            ids_medium,
            ids_critical,
            doc_high,
            code_low_for_doc,
        ];

        let summarize = |input: Vec<RawReviewFinding>| {
            let (kept, folded) = consolidate_cross_batch_findings(input);
            let mut kept: Vec<(String, String, Option<usize>)> = kept
                .into_iter()
                .map(|f| (f.path, f.severity, f.start_line))
                .collect();
            kept.sort();
            let mut folded: Vec<(String, String, Option<usize>)> = folded
                .into_iter()
                .map(|d| (d.finding.path, d.finding.severity, d.finding.start_line))
                .collect();
            folded.sort();
            (kept, folded)
        };

        let expected_kept = vec![
            ("src/b.rs".to_string(), "critical".to_string(), Some(40)),
            ("src/c.rs".to_string(), "high".to_string(), Some(7)),
            ("src/lib.rs".to_string(), "high".to_string(), Some(10)),
        ];
        let expected_folded = vec![
            ("docs/guide.md".to_string(), "high".to_string(), Some(1)),
            ("src/a.rs".to_string(), "medium".to_string(), Some(3)),
            ("src/lib.rs".to_string(), "low".to_string(), Some(10)),
        ];

        // Every permutation of the input reports the same primaries and suppressions.
        let n = all.len();
        let mut order: Vec<usize> = (0..n).collect();
        let mut c = vec![0usize; n];
        let check = |order: &[usize]| {
            let input: Vec<RawReviewFinding> = order.iter().map(|&i| all[i].clone()).collect();
            let (kept, folded) = summarize(input);
            assert_eq!(kept, expected_kept, "order {order:?}");
            assert_eq!(folded, expected_folded, "order {order:?}");
        };
        check(&order);
        let mut i = 0;
        while i < n {
            if c[i] < i {
                if i % 2 == 0 {
                    order.swap(0, i);
                } else {
                    order.swap(c[i], i);
                }
                check(&order);
                c[i] += 1;
                i = 0;
            } else {
                c[i] = 0;
                i += 1;
            }
        }

        // Reported primaries keep their input order.
        let (kept, _) = consolidate_cross_batch_findings(all.to_vec());
        let paths: Vec<&str> = kept.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["src/lib.rs", "src/b.rs", "src/c.rs"]);
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_nested_generated_and_lockfile_exclusions() {
        for excluded in [
            "dist/bundle.js",
            "frontend/dist/assets/index.js",
            "packages/ui/node_modules/pkg/index.js",
            "services/api/vendor/lib/foo.go",
            "pkg/__pycache__/mod.cpython-312.pyc",
            "web/static/app.min.js",
            "web/static/theme.min.css",
            "web/static/app.js.map",
            "proto/api.pb.go",
            "uv.lock",
            "backend/poetry.lock",
            "Gemfile.lock",
            "packages.lock.json",
            "target/debug/aida",
        ] {
            assert_eq!(
                classify_path_exclusion(excluded, &[]),
                Some(ExclusionReason::GeneratedOrLockfile),
                "{excluded} should be excluded as generated/lockfile"
            );
        }
        for reviewable in [
            "src/vendors/review_runner.rs",
            "src/target/platform.rs",
            "src/distribution.rs",
            "src/dist.ts",
            "web/static/app.js",
        ] {
            assert_eq!(
                classify_path_exclusion(reviewable, &[]),
                None,
                "{reviewable} must remain reviewable"
            );
        }
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_sarif_fixes_roundtrip_and_fallback_extraction() {
        let confirmed = RawReviewFinding {
            path: "src/my file.rs".into(),
            severity: "high".into(),
            category: "security".into(),
            message: "Use constant-time comparison".into(),
            existing_code: Some("if a == b {".into()),
            start_line: Some(12),
            end_line: Some(12),
            suggestion_code: Some("if ct_eq(a, b) {".into()),
            resolved_span: Some(AnchoredSpan {
                start_line: 12,
                end_line: 12,
                match_kind: "exact".into(),
            }),
            anchor_status: Some("exact".into()),
        };
        let suppressed = RawReviewFinding {
            path: "src/other.rs".into(),
            severity: "medium".into(),
            category: "bug".into(),
            message: "Refuted issue".into(),
            existing_code: None,
            start_line: Some(4),
            end_line: Some(4),
            suggestion_code: None,
            resolved_span: None,
            anchor_status: None,
        };

        let sarif = findings_to_sarif_json_with_suppressed(
            &[confirmed],
            &[(suppressed, "refuted by challenger".into())],
        );
        let results = sarif["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        let fix = &results[0]["fixes"][0]["artifactChanges"][0];
        assert_eq!(fix["artifactLocation"]["uri"], "src/my%20file.rs");
        assert_eq!(fix["replacements"][0]["deletedRegion"]["startLine"], 12);
        assert_eq!(fix["replacements"][0]["deletedRegion"]["endLine"], 12);
        assert_eq!(
            fix["replacements"][0]["insertedContent"]["text"],
            "if ct_eq(a, b) {\n"
        );
        assert!(results[1].get("fixes").is_none());

        let extracted = extract_confirmed_findings_from_sarif(&sarif);
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].path, "src/my file.rs");
        assert_eq!(extracted[0].severity, "high");
        assert_eq!(extracted[0].category, "security");
        assert_eq!(
            extracted[0].suggestion_code.as_deref(),
            Some("if ct_eq(a, b) {")
        );
        assert_eq!(extracted[0].existing_code.as_deref(), Some("if a == b {"));

        // Minimal third-party SARIF without AIDA `properties` falls back to level/ruleId/fixes.
        let minimal = serde_json::json!({
            "version": "2.1.0",
            "runs": [{
                "results": [{
                    "ruleId": "aida/race",
                    "level": "error",
                    "message": { "text": "Unlock before reading map" },
                    "locations": [{
                        "physicalLocation": {
                            "artifactLocation": { "uri": "pkg/cache.go" },
                            "region": { "startLine": 20, "endLine": 22 }
                        }
                    }],
                    "fixes": [{
                        "artifactChanges": [{
                            "artifactLocation": { "uri": "pkg/cache.go" },
                            "replacements": [{
                                "deletedRegion": { "startLine": 20, "endLine": 22 },
                                "insertedContent": { "text": "defer mu.Unlock()\n" }
                            }]
                        }]
                    }]
                }]
            }]
        });
        let parsed = extract_confirmed_findings_from_sarif(&minimal);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].path, "pkg/cache.go");
        assert_eq!(parsed[0].severity, "high");
        assert_eq!(parsed[0].category, "race");
        assert_eq!(
            parsed[0].suggestion_code.as_deref(),
            Some("defer mu.Unlock()")
        );
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_propose_fixes_parse_apply_merge_and_unified_patch() {
        let fenced = "```json\n{\"fixes\":[{\"index\":1,\"existing_code\":\"    let x = a / b;\",\"replacement_code\":\"    let x = a.checked_div(b).unwrap_or(0);\",\"explanation\":\"Avoid division by zero\"}]}\n```";
        let parsed = parse_proposed_fixes_json(fenced).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].index, 1);

        let bare = r#"[{"index":2,"replacement_code":"return Ok(());"}]"#;
        assert_eq!(parse_proposed_fixes_json(bare).unwrap().len(), 1);
        assert!(parse_proposed_fixes_json("not json").is_err());

        let file_src = "\
fn main() {
    let a = 10;
    let b = 0;
    let x = a / b;
    println!(\"{x}\");
    let c = 1;
    let d = 2;
    let e = 3;
    let f = 4;
    let g = 5;
    let h = 6;
    let y = c + d;
    println!(\"{y}\");
}
";
        let mut findings = vec![
            RawReviewFinding {
                path: "src/main.rs".into(),
                severity: "high".into(),
                category: "bug".into(),
                message: "Division by zero".into(),
                existing_code: Some("    let x = a / b;".into()),
                start_line: Some(4),
                end_line: Some(4),
                suggestion_code: None,
                resolved_span: Some(AnchoredSpan {
                    start_line: 4,
                    end_line: 4,
                    match_kind: "exact".into(),
                }),
                anchor_status: Some("exact".into()),
            },
            RawReviewFinding {
                path: "src/main.rs".into(),
                severity: "medium".into(),
                category: "bug".into(),
                message: "Overflow risk".into(),
                existing_code: Some("    let y = c + d;".into()),
                start_line: Some(12),
                end_line: Some(12),
                suggestion_code: None,
                resolved_span: Some(AnchoredSpan {
                    start_line: 12,
                    end_line: 12,
                    match_kind: "exact".into(),
                }),
                anchor_status: Some("exact".into()),
            },
            RawReviewFinding {
                path: "src/main.rs".into(),
                severity: "low".into(),
                category: "bug".into(),
                message: "No-op candidate".into(),
                existing_code: Some("    let e = 3;".into()),
                start_line: Some(8),
                end_line: Some(8),
                suggestion_code: None,
                resolved_span: Some(AnchoredSpan {
                    start_line: 8,
                    end_line: 8,
                    match_kind: "exact".into(),
                }),
                anchor_status: Some("exact".into()),
            },
        ];

        let proposals = vec![
            ProposedFix {
                index: 1,
                existing_code: Some("    let x = a / b;".into()),
                replacement_code: "    let x = a.checked_div(b).unwrap_or(0);".into(),
                explanation: Some("safe div".into()),
            },
            // Duplicate for index 1 -> rejected
            ProposedFix {
                index: 1,
                existing_code: Some("    let x = a / b;".into()),
                replacement_code: "    let x = 0;".into(),
                explanation: None,
            },
            // Valid fix for index 2 (distant hunk)
            ProposedFix {
                index: 2,
                existing_code: Some("    let y = c + d;".into()),
                replacement_code: "    let y = c.saturating_add(d);".into(),
                explanation: None,
            },
            // No-op for index 3 -> rejected
            ProposedFix {
                index: 3,
                existing_code: Some("    let e = 3;".into()),
                replacement_code: "    let e = 3;".into(),
                explanation: None,
            },
            // Out-of-range -> rejected
            ProposedFix {
                index: 9,
                existing_code: None,
                replacement_code: "foo".into(),
                explanation: None,
            },
        ];

        let initial_sarif = findings_to_sarif_json_with_suppressed(
            &findings,
            &[(
                RawReviewFinding {
                    path: "src/main.rs".into(),
                    severity: "low".into(),
                    category: "style".into(),
                    message: "Suppressed note".into(),
                    existing_code: None,
                    start_line: Some(1),
                    end_line: Some(1),
                    suggestion_code: None,
                    resolved_span: None,
                    anchor_status: None,
                },
                "refuted".into(),
            )],
        );

        let summary = apply_proposed_fixes_to_findings(&mut findings, &proposals, |p| {
            (p == "src/main.rs").then(|| file_src.to_string())
        });
        assert_eq!(summary.applied, 2);
        assert_eq!(summary.rejected.len(), 3);
        assert_eq!(
            findings[0].suggestion_code.as_deref(),
            Some("    let x = a.checked_div(b).unwrap_or(0);")
        );
        assert_eq!(
            findings[1].suggestion_code.as_deref(),
            Some("    let y = c.saturating_add(d);")
        );
        assert!(findings[2].suggestion_code.is_none());

        // Mismatched snippet is rejected cleanly.
        let bad = apply_proposed_fixes_to_findings(
            &mut findings[2..],
            &[ProposedFix {
                index: 1,
                existing_code: Some("nonexistent_line();".into()),
                replacement_code: "something_else();".into(),
                explanation: None,
            }],
            |_| Some(file_src.to_string()),
        );
        assert_eq!(bad.applied, 0);
        assert_eq!(bad.rejected.len(), 1);

        // Merge fixes into existing SARIF preserves suppressed result and adds SARIF `fixes`.
        let enriched = merge_fixes_into_sarif(&initial_sarif, &findings);
        let res = enriched["runs"][0]["results"].as_array().unwrap();
        assert_eq!(res.len(), 4);
        assert!(res[0].get("fixes").is_some());
        assert!(res[1].get("fixes").is_some());
        assert!(res[2].get("fixes").is_none());
        assert!(res[3].get("suppressions").is_some());
        assert!(res[3].get("fixes").is_none());

        // Unified patch renders two distinct hunks for line 4 and line 12.
        let patch = render_unified_patch_for_fixes(&findings, |p| {
            (p == "src/main.rs").then(|| file_src.to_string())
        });
        assert!(patch.contains("--- a/src/main.rs\n+++ b/src/main.rs\n"));
        assert!(
            patch.contains("-    let x = a / b;\n+    let x = a.checked_div(b).unwrap_or(0);\n")
        );
        assert!(patch.contains("-    let y = c + d;\n+    let y = c.saturating_add(d);\n"));
        assert_eq!(patch.matches("@@ -").count(), 2);

        // Overlapping spans in the same file skip the second edit cleanly without corrupting diff.
        let mut overlapping = vec![findings[0].clone(), findings[0].clone()];
        overlapping[1].suggestion_code = Some("    let x = 999;".into());
        let overlap_patch = render_unified_patch_for_fixes(&overlapping, |_| Some(file_src.into()));
        assert!(overlap_patch.contains("checked_div"));
        assert!(!overlap_patch.contains("999"));
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_sarif_workbench_extract_and_apply_triage_roundtrip() {
        let confirmed = RawReviewFinding {
            path: "src/lib.rs".into(),
            severity: "high".into(),
            category: "bug".into(),
            message: "Check bounds".into(),
            existing_code: Some("v[0]".into()),
            suggestion_code: Some("v.first().copied().unwrap_or_default()".into()),
            start_line: Some(10),
            end_line: Some(10),
            resolved_span: Some(AnchoredSpan {
                start_line: 10,
                end_line: 10,
                match_kind: "exact".into(),
            }),
            anchor_status: Some("exact".into()),
        };
        let refuted = RawReviewFinding {
            path: "src/lib.rs".into(),
            severity: "medium".into(),
            category: "security".into(),
            message: "Refuted candidate".into(),
            existing_code: Some("check()".into()),
            suggestion_code: None,
            start_line: Some(25),
            end_line: Some(25),
            resolved_span: None,
            anchor_status: None,
        };
        let sarif = findings_to_sarif_json_with_suppressed(
            &[confirmed],
            &[(refuted, "refuted by challenger: invariant holds".into())],
        );

        let mut entries = extract_all_findings_from_sarif(&sarif);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].suppressed_reason.is_none());
        assert!(!entries[0].refuted_by_challenger);
        assert!(entries[1].suppressed_reason.is_some());
        assert!(entries[1].refuted_by_challenger);

        // Dismiss #1 and promote #2 with a custom fix.
        entries[0].suppressed_reason = Some("Won't fix".into());
        entries[1].suppressed_reason = None;
        entries[1].finding.suggestion_code = Some("checked_call()".into());

        let updated = apply_triage_to_sarif(&sarif, &entries);
        let results = updated["runs"][0]["results"].as_array().unwrap();
        assert_eq!(results[0]["suppressions"][0]["justification"], "Won't fix");
        assert!(results[0].get("fixes").is_none());
        assert!(results[1].get("suppressions").is_none());
        assert_eq!(
            results[1]["fixes"][0]["artifactChanges"][0]["replacements"][0]["insertedContent"]
                ["text"],
            "checked_call()\n"
        );
    }

    // trace:STORY-3120 | ai:antigravity
    #[test]
    fn story3120_in_code_waivers_parse_match_base_trust_and_format() {
        let src = "\
// aida-review:allow(bug) -- seats is validated >= 1 at API boundary
//   in CreateInvoiceRequest::validate()
pub fn split(total: u64, seats: u64) -> u64 {
    total / seats
}

// aida-review:allow(*) -- wildcard must be rejected
pub fn bad_wild() {}

// aida-review:allow(security)
pub fn missing_reason() {}

pub fn inline_ok(x: u64) -> u64 {
    x - 1 // aida-review:allow(bug) -- caller guarantees x >= 1
}
";
        let (valid, malformed) = parse_in_code_waivers("src/billing.rs", src);
        assert_eq!(valid.len(), 2);
        assert_eq!(valid[0].line, 1);
        assert_eq!(valid[0].category, "bug");
        assert!(valid[0].reason.contains("CreateInvoiceRequest::validate()"));
        assert_eq!(valid[1].line, 14);
        assert_eq!(valid[1].category, "bug");

        assert_eq!(malformed.len(), 2);
        assert!(malformed[0].problem.contains("wildcard"));
        assert!(malformed[1].problem.contains("missing `-- <reason>`"));

        let finding = RawReviewFinding {
            path: "src/billing.rs".into(),
            severity: "high".into(),
            category: "bug".into(),
            message: "Divide by zero".into(),
            existing_code: Some("pub fn split(total: u64, seats: u64) -> u64 {".into()),
            suggestion_code: None,
            start_line: Some(3),
            end_line: Some(3),
            resolved_span: Some(AnchoredSpan {
                start_line: 3,
                end_line: 3,
                match_kind: "exact".into(),
            }),
            anchor_status: Some("exact".into()),
        };

        // Waiver NOT on base -> matched as new PR waiver (on_trusted_base = false).
        let new_match = match_finding_waiver(&finding, src, Some("pub fn split() {}\n")).unwrap();
        assert!(!new_match.on_trusted_base);
        assert_eq!(new_match.waiver.is_new_in_pr, Some(true));

        // Same waiver ALREADY on base -> honored as trusted base waiver.
        let base_match = match_finding_waiver(&finding, src, Some(src)).unwrap();
        assert!(base_match.on_trusted_base);
        assert_eq!(base_match.waiver.is_new_in_pr, Some(false));

        // Different category (`security`) does NOT match a `bug` waiver!
        let mut sec_finding = finding.clone();
        sec_finding.category = "security".into();
        assert!(match_finding_waiver(&sec_finding, src, Some(src)).is_none());

        // Comment formatter picks right prefix per language.
        assert_eq!(
            format_in_code_waiver_comment("src/billing.rs", "bug", "validated upstream", "    ")
                .unwrap(),
            "    // aida-review:allow(bug) -- validated upstream"
        );
        assert_eq!(
            format_in_code_waiver_comment("worker/job.py", "perf", "small batch", "  ").unwrap(),
            "  # aida-review:allow(perf) -- small batch"
        );
        assert!(format_in_code_waiver_comment("a.rs", "*", "nope", "").is_err());
        assert!(format_in_code_waiver_comment("a.rs", "bug", "   ", "").is_err());

        // Markdown audit report includes category counts, register table, and malformed section.
        let md = render_waivers_report_markdown(&valid, &malformed, "HEAD", Some("main"));
        assert!(md.contains("`bug`: 2") && md.contains("Malformed Waiver Markers"));

        // Security regression 1: duplicating an existing base waiver beside a second High
        // finding must NOT inherit trusted-base status (strict 1-to-1 unchanged site check).
        let base_one = "\
// aida-review:allow(security) -- bounded by caller
pub fn safe_a() {}

pub fn risky_b() {}
";
        let head_dup = "\
// aida-review:allow(security) -- bounded by caller
pub fn safe_a() {}

// aida-review:allow(security) -- bounded by caller
pub fn risky_b() {}
";
        let (classified, _) =
            classify_waivers_against_base("src/auth.rs", head_dup, Some(base_one));
        assert_eq!(classified.len(), 2);
        assert_eq!(classified[0].is_new_in_pr, Some(false));
        assert_eq!(classified[1].is_new_in_pr, Some(true));
        let dup_finding = RawReviewFinding {
            path: "src/auth.rs".into(),
            severity: "high".into(),
            category: "security".into(),
            message: "Unsafe action".into(),
            existing_code: Some("pub fn risky_b() {}".into()),
            suggestion_code: None,
            start_line: Some(5),
            end_line: Some(5),
            resolved_span: Some(AnchoredSpan {
                start_line: 5,
                end_line: 5,
                match_kind: "exact".into(),
            }),
            anchor_status: Some("exact".into()),
        };
        let dup_match = match_finding_waiver(&dup_finding, head_dup, Some(base_one)).unwrap();
        assert!(
            !dup_match.on_trusted_base,
            "duplicated waiver on new site must never get trusted-base exemption"
        );
        // Shifting an unchanged base waiver down by inserted lines above STILL stays trusted.
        let head_shifted = format!("// header line 1\n// header line 2\n{base_one}");
        let shifted_finding = RawReviewFinding {
            start_line: Some(4),
            end_line: Some(4),
            resolved_span: Some(AnchoredSpan {
                start_line: 4,
                end_line: 4,
                match_kind: "exact".into(),
            }),
            ..dup_finding.clone()
        };
        let shifted_match =
            match_finding_waiver(&shifted_finding, &head_shifted, Some(base_one)).unwrap();
        assert!(shifted_match.on_trusted_base);
        // Editing the guarded code beneath an old base waiver revokes trusted-base status.
        let head_edited_site = "\
// aida-review:allow(security) -- bounded by caller
pub fn safe_a_mutated() {}
";
        let edited_finding = RawReviewFinding {
            start_line: Some(2),
            end_line: Some(2),
            resolved_span: Some(AnchoredSpan {
                start_line: 2,
                end_line: 2,
                match_kind: "exact".into(),
            }),
            ..dup_finding.clone()
        };
        let edited_match =
            match_finding_waiver(&edited_finding, head_edited_site, Some(base_one)).unwrap();
        assert!(
            !edited_match.on_trusted_base,
            "modified guarded code line must not inherit base waiver"
        );

        // Security regression 2: comment delimiters inside Rust strings / raw strings /
        // Python triple-quoted strings / unsupported extensions never parse as waivers.
        let string_fake_rs = r###"
const EXAMPLE: &str = "// aida-review:allow(security) -- fake inside double string";
const RAW_EXAMPLE: &str = r#"
// aida-review:allow(security) -- fake inside raw string
"#;
pub fn real_code() {}
"###;
        let (fake_valid, fake_mal) = parse_in_code_waivers("src/strings.rs", string_fake_rs);
        assert!(
            fake_valid.is_empty() && fake_mal.is_empty(),
            "string literals must not parse as waivers: valid={fake_valid:?} mal={fake_mal:?}"
        );
        let string_fake_py = "\"\"\"\n# aida-review:allow(security) -- docstring example\n\"\"\"\ndef real_fn():\n    pass\n";
        let (py_valid, py_mal) = parse_in_code_waivers("app.py", string_fake_py);
        assert!(py_valid.is_empty() && py_mal.is_empty());
        let (unk_valid, unk_mal) = parse_in_code_waivers(
            "notes.unknownext",
            "// aida-review:allow(security) -- unknown syntax must fail closed\n",
        );
        assert!(unk_valid.is_empty() && unk_mal.is_empty());

        // Security regression 3: unanchored findings (resolved_span = None) NEVER match a
        // waiver, and multi-line findings require whole-span coverage & unchanged lines.
        let mut unanchored = finding.clone();
        unanchored.resolved_span = None;
        unanchored.anchor_status = Some("unanchored".into());
        assert!(
            match_finding_waiver(&unanchored, src, Some(src)).is_none(),
            "unanchored finding must never receive waiver credit"
        );
        let inline_multiline = RawReviewFinding {
            path: "src/billing.rs".into(),
            severity: "high".into(),
            category: "bug".into(),
            message: "Multi-line defect".into(),
            existing_code: None,
            suggestion_code: None,
            start_line: Some(14),
            end_line: Some(15),
            resolved_span: Some(AnchoredSpan {
                start_line: 14,
                end_line: 15,
                match_kind: "exact".into(),
            }),
            anchor_status: Some("exact".into()),
        };
        assert!(
            match_finding_waiver(&inline_multiline, src, Some(src)).is_none(),
            "single-line inline waiver must not bind a multi-line finding"
        );
    }
}
