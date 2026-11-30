//! `aida init --report-allowlists`: detect the enabled agent CLIs and the
//! forge hosts named by the repository's git remotes, then report the
//! per-agent sandbox allowlist and permission entries init would tailor.
//! Read-only unless `--write` (or an interactive yes) applies the reported
//! entries additively. trace:STORY-2838 | ai:claude

use super::{detected_agent_selection, parse_agent_selection, AgentSelection};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// One forge host and the remotes that name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ForgeHost {
    pub host: String,
    pub remotes: Vec<String>,
}

/// One setting init would write for an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SettingEntry {
    pub file: &'static str,
    pub key: &'static str,
    pub entries: Vec<String>,
    /// One value (set only when absent) rather than a list.
    #[serde(skip)]
    pub scalar: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AgentAllowlist {
    pub agent: &'static str,
    pub settings: Vec<SettingEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AllowlistReport {
    pub forge_hosts: Vec<ForgeHost>,
    pub agents: Vec<AgentAllowlist>,
    /// False only when `--write` (or a confirmed prompt) changed a file.
    pub dry_run: bool,
}

/// The companion hosts a known public forge needs beyond its web host
/// (API, release assets, archive downloads).
fn forge_companion_hosts(host: &str) -> &'static [&'static str] {
    match host {
        "github.com" => &[
            "github.com",
            "api.github.com",
            "objects.githubusercontent.com",
            "codeload.github.com",
        ],
        _ => &[],
    }
}

/// Forge hosts named by `(remote name, url)` pairs: lowercased, validated as
/// exact DNS hostnames, de-duplicated, sorted. Local-path and malformed
/// remotes contribute nothing.
pub(crate) fn forge_hosts_from_remotes(remotes: &[(String, String)]) -> Vec<ForgeHost> {
    let mut by_host: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, url) in remotes {
        let Some(host) = crate::forge::forge_host_of(url) else {
            continue;
        };
        let host = host.trim().to_ascii_lowercase();
        if crate::launch::contained::validate_allowed_host(&host).is_err() || !host.contains('.') {
            continue;
        }
        let companions = forge_companion_hosts(&host);
        let hosts: Vec<String> = if companions.is_empty() {
            vec![host]
        } else {
            companions.iter().map(|h| h.to_string()).collect()
        };
        for h in hosts {
            let names = by_host.entry(h).or_default();
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    by_host
        .into_iter()
        .map(|(host, remotes)| ForgeHost { host, remotes })
        .collect()
}

/// Every configured remote's fetch and push URL (`git remote -v`). A
/// directory that is not a git repository's top level (including a DIR
/// nested inside an enclosing repository), or has no remotes, yields none.
pub(crate) fn read_git_remotes(root: &Path) -> Vec<(String, String)> {
    let git = |args: &[&str]| {
        aida_core::git_ops::host_fetch_git_command(root)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let toplevel =
        git(&["rev-parse", "--show-toplevel"]).and_then(|t| std::fs::canonicalize(t.trim()).ok());
    if toplevel.is_none() || toplevel != std::fs::canonicalize(root).ok() {
        return Vec::new();
    }
    let Some(stdout) = git(&["remote", "-v"]) else {
        return Vec::new();
    };
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        let pair = (name.to_string(), url.to_string());
        if !remotes.contains(&pair) {
            remotes.push(pair);
        }
    }
    remotes
}

/// The tailored entries per enabled agent. Pure.
pub(crate) fn build_allowlist_report(
    selection: AgentSelection,
    forge_hosts: Vec<ForgeHost>,
) -> AllowlistReport {
    let hosts: Vec<String> = forge_hosts.iter().map(|f| f.host.clone()).collect();
    let agents = selection
        .names()
        .into_iter()
        .map(|agent| AgentAllowlist {
            agent,
            settings: crate::vendors::init_allowlists::allowlist_settings(agent, &hosts)
                .into_iter()
                .map(|(file, key, entries, scalar)| SettingEntry {
                    file,
                    key,
                    entries,
                    scalar,
                })
                .collect(),
        })
        .collect();
    AllowlistReport {
        forge_hosts,
        agents,
        dry_run: true,
    }
}

/// Human rendering. User-facing: no internal spec IDs.
pub(crate) fn render_allowlist_report(report: &AllowlistReport) -> String {
    let mut out = String::from("Sandbox allowlists aida init would set\n\n");
    if report.forge_hosts.is_empty() {
        out.push_str("Forge hosts: none detected (no git remote names a forge host)\n");
    } else {
        out.push_str("Forge hosts (from git remotes):\n");
        for f in &report.forge_hosts {
            out.push_str(&format!("  {}  ({})\n", f.host, f.remotes.join(", ")));
        }
    }
    if report.agents.is_empty() {
        out.push_str("\nNo agents enabled.\n");
    }
    for agent in &report.agents {
        out.push_str(&format!("\n{}:\n", agent.agent));
        for s in &agent.settings {
            let entries = if s.entries.is_empty() {
                "(no forge hosts to add)".to_string()
            } else {
                s.entries.join(", ")
            };
            out.push_str(&format!("  {} {}: {}\n", s.file, s.key, entries));
        }
    }
    out.push_str(
        "\nThe default hosts already in the contained template (model APIs, package registries) stay as they are.\n",
    );
    out
}

/// Resolve the agents to report on without prompting: an explicit
/// `--agent` list, else the same PATH detection init uses (all agents when
/// none is detected), plus Codex for a Codex-default project.
fn report_agent_selection(project_root: &Path, agent: Option<&str>) -> Result<AgentSelection> {
    if let Some(agent) = agent {
        return parse_agent_selection(agent);
    }
    let mut selection = detected_agent_selection();
    if crate::vendors::init_allowlists::project_defaults_to_codex(project_root) {
        selection.codex = true;
    }
    Ok(selection)
}

/// One edit `--write` makes: the entries missing under `key` in `file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedEdit {
    pub file: &'static str,
    pub key: &'static str,
    pub add: Vec<String>,
    pub scalar: bool,
}

/// The existing value at dotted `key` in `file` (JSON when the file ends in
/// `.json`, else TOML) as strings; `None` when the file or key is absent.
/// An unparseable file, or a value of the wrong shape on the way to `key`
/// (a parent that is not a table, a list setting that is not a list), is an
/// error found while planning, so nothing is written at all.
// trace:STORY-2838 | ai:claude
fn existing_entries(
    root: &Path,
    file: &str,
    key: &str,
    scalar: bool,
) -> Result<Option<Vec<String>>> {
    let path = root.join(file);
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
    };
    let ctx = || format!("{} is not valid; nothing was written", path.display());
    let value: serde_json::Value = if file.ends_with(".json") {
        serde_json::from_str(&body).with_context(ctx)?
    } else {
        serde_json::to_value(toml::from_str::<toml::Value>(&body).with_context(ctx)?)?
    };
    let shape = |what: &str, at: &str| {
        anyhow::anyhow!(
            "{} `{at}` is not {what}; fix it by hand (nothing was written)",
            path.display()
        )
    };
    if !value.is_object() {
        return Err(shape("a table", "(top level)"));
    }
    let (tables, leaf) = key.rsplit_once('.').unwrap_or(("", key));
    let mut node = &value;
    for t in tables.split('.').filter(|t| !t.is_empty()) {
        match node.get(t) {
            None => return Ok(None),
            Some(child) if child.is_object() => node = child,
            Some(_) => return Err(shape("a table", t)),
        }
    }
    Ok(match node.get(leaf) {
        None => None,
        Some(serde_json::Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|i| i.as_str().map(str::to_string))
                .collect(),
        ),
        Some(_) if !scalar => return Err(shape("a list", key)),
        Some(serde_json::Value::String(s)) => Some(vec![s.clone()]),
        Some(other) => Some(vec![other.to_string()]),
    })
}

/// The edits that would bring each reported setting up to date, merged
/// across agents that share a setting. Never removes an entry; a scalar the
/// user already set is kept. Hosts compare case-insensitively.
pub(crate) fn plan_allowlist_writes(
    root: &Path,
    report: &AllowlistReport,
) -> Result<Vec<PlannedEdit>> {
    let mut wanted: Vec<PlannedEdit> = Vec::new();
    for s in report.agents.iter().flat_map(|a| &a.settings) {
        let slot = match wanted
            .iter_mut()
            .find(|w| w.file == s.file && w.key == s.key)
        {
            Some(slot) => slot,
            None => {
                wanted.push(PlannedEdit {
                    file: s.file,
                    key: s.key,
                    add: Vec::new(),
                    scalar: s.scalar,
                });
                wanted.last_mut().expect("just pushed")
            }
        };
        for e in &s.entries {
            if !slot.add.iter().any(|a| a.eq_ignore_ascii_case(e)) {
                slot.add.push(e.clone());
            }
        }
    }
    let mut edits = Vec::new();
    for mut w in wanted {
        let existing = existing_entries(root, w.file, w.key, w.scalar)?;
        if w.scalar && existing.is_some() {
            continue;
        }
        let have = existing.unwrap_or_default();
        w.add
            .retain(|e| !have.iter().any(|h| h.eq_ignore_ascii_case(e)));
        if !w.add.is_empty() {
            edits.push(w);
        }
    }
    Ok(edits)
}

/// The diff shown before writing: one `+` line per added entry.
pub(crate) fn render_planned_edits(edits: &[PlannedEdit]) -> String {
    if edits.is_empty() {
        return "\nEvery reported entry is already present; nothing to write.\n".to_string();
    }
    let mut out = String::from("\nChanges to write (existing entries are kept):\n");
    for e in edits {
        out.push_str(&format!("  {} {}:\n", e.file, e.key));
        for a in &e.add {
            out.push_str(&format!("    + {a}\n"));
        }
    }
    out
}

/// A JSON value whose objects keep their keys in file order, so rewriting a
/// user's settings file does not re-sort it.
// trace:STORY-2838 | ai:claude
#[derive(Debug)]
enum Ordered {
    Obj(Vec<(String, Ordered)>),
    Arr(Vec<Ordered>),
    Leaf(serde_json::Value),
}

impl Ordered {
    /// The value under `name` in this object, inserting `empty` when absent;
    /// `None` when this is not an object.
    fn child(&mut self, name: &str, empty: Ordered) -> Option<&mut Ordered> {
        let Ordered::Obj(entries) = self else {
            return None;
        };
        let i = match entries.iter().position(|(k, _)| k == name) {
            Some(i) => i,
            None => {
                entries.push((name.to_string(), empty));
                entries.len() - 1
            }
        };
        Some(&mut entries[i].1)
    }
}

impl<'de> serde::Deserialize<'de> for Ordered {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Ordered;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Ordered, A::Error> {
                let mut entries = Vec::new();
                while let Some(kv) = m.next_entry()? {
                    entries.push(kv);
                }
                Ok(Ordered::Obj(entries))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut s: A) -> Result<Ordered, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = s.next_element()? {
                    items.push(item);
                }
                Ok(Ordered::Arr(items))
            }
            fn visit_bool<E: Error>(self, b: bool) -> Result<Ordered, E> {
                Ok(Ordered::Leaf(b.into()))
            }
            fn visit_i64<E: Error>(self, n: i64) -> Result<Ordered, E> {
                Ok(Ordered::Leaf(n.into()))
            }
            fn visit_u64<E: Error>(self, n: u64) -> Result<Ordered, E> {
                Ok(Ordered::Leaf(n.into()))
            }
            fn visit_f64<E: Error>(self, n: f64) -> Result<Ordered, E> {
                Ok(Ordered::Leaf(n.into()))
            }
            fn visit_str<E: Error>(self, s: &str) -> Result<Ordered, E> {
                Ok(Ordered::Leaf(s.into()))
            }
            fn visit_unit<E: Error>(self) -> Result<Ordered, E> {
                Ok(Ordered::Leaf(serde_json::Value::Null))
            }
        }
        d.deserialize_any(V)
    }
}

impl Serialize for Ordered {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            Ordered::Obj(entries) => {
                let mut m = s.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    m.serialize_entry(k, v)?;
                }
                m.end()
            }
            Ordered::Arr(items) => items.serialize(s),
            Ordered::Leaf(v) => v.serialize(s),
        }
    }
}

// Keep the source open through publication so its inode cannot be recycled.
struct SettingsSource {
    _file: std::fs::File,
    metadata: std::fs::Metadata,
}

// trace:STORY-2838 | ai:codex
fn read_settings_source(mut file: std::fs::File) -> Result<(Ordered, SettingsSource)> {
    use std::io::Read as _;
    let mut body = String::new();
    file.read_to_string(&mut body)?;
    let metadata = file.metadata()?;
    Ok((
        serde_json::from_str(&body)?,
        SettingsSource {
            _file: file,
            metadata,
        },
    ))
}

/// Atomically replace `path` with `body`, keeping the existing file's
/// permission bits and owner; a new file is created 0600. A file owned by
/// someone else is refused unless running as root (who can hand it back).
// trace:STORY-2838 | ai:claude
fn write_settings_keeping_mode(
    path: &Path,
    body: String,
    source: Option<SettingsSource>,
) -> Result<()> {
    #[cfg(unix)]
    {
        stage_and_publish_settings(
            path,
            body,
            source,
            || {},
            |file, uid, gid| {
                set_owner_if_changed(file, uid, gid, |f, u, g| {
                    std::os::unix::fs::fchown(f, Some(u), Some(g))
                })
            },
        )
    }
    #[cfg(not(unix))]
    {
        aida_core::write_atomic(path, body)
            .with_context(|| format!("failed to write {}", path.display()))
    }
}

#[cfg(unix)]
// trace:STORY-2838 | ai:codex
fn set_owner_if_changed(
    file: &std::fs::File,
    uid: u32,
    gid: u32,
    set_owner: impl FnOnce(&std::fs::File, u32, u32) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let created = file.metadata()?;
    if (created.uid(), created.gid()) != (uid, gid) {
        set_owner(file, uid, gid)?;
    }
    Ok(())
}

#[cfg(unix)]
// trace:STORY-2838 | ai:codex
fn trusted_directory(uid: u32, mode: u32, euid: u32, overflowuid: u32) -> bool {
    [euid, 0, overflowuid].contains(&uid) && (mode & 0o022 == 0 || mode & 0o1000 != 0)
}

#[cfg(unix)]
// trace:STORY-2838 | ai:codex
fn check_settings_directory(parent: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    static OVERFLOW_UID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let overflowuid = *OVERFLOW_UID.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/overflowuid")
            .ok()
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(65534)
    });
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    for dir in parent.canonicalize()?.ancestors() {
        let m = std::fs::metadata(dir)?;
        if !trusted_directory(m.uid(), m.mode(), euid, overflowuid) {
            anyhow::bail!(
                "{} can be changed by other users; settings left untouched",
                dir.display()
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
// trace:STORY-2838 | ai:codex
fn stage_and_publish_settings(
    path: &Path,
    body: String,
    source: Option<SettingsSource>,
    before_create: impl FnOnce(),
    set_owner: impl FnOnce(&std::fs::File, u32, u32) -> std::io::Result<()>,
) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let old = source.as_ref().map(|s| &s.metadata);
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    if let Some(m) = old.as_ref().filter(|m| m.uid() != me && me != 0) {
        anyhow::bail!(
            "{} belongs to another user (uid {}); edit it by hand (nothing was written)",
            path.display(),
            m.uid()
        );
    }
    let parent = path.parent().context("missing settings directory")?;
    check_settings_directory(parent)?;
    let directory = std::fs::File::open(parent)?;
    // A restored group/world-readable mode must stay inaccessible until publication.
    let staging = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    std::fs::set_permissions(staging.path(), std::fs::Permissions::from_mode(0o700))?;
    let mut staged = tempfile::NamedTempFile::new_in(staging.path())?;
    staged.write_all(body.as_bytes())?;
    let identity = |m: &std::fs::Metadata| (m.dev(), m.ino(), m.uid(), m.gid(), m.mode());
    let changed = |metadata: Option<std::fs::Metadata>| {
        let owner = metadata
            .map(|m| format!(" (current uid {})", m.uid()))
            .unwrap_or_default();
        anyhow::anyhow!(
            "{} changed before publication{owner}; settings left untouched",
            path.display()
        )
    };
    let mode = if let Some(m) = old {
        set_owner(staged.as_file(), m.uid(), m.gid())?;
        m.mode() & 0o777
    } else {
        0o600
    };
    staged
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(mode))?;
    staged.as_file().sync_all()?;
    match std::fs::symlink_metadata(path) {
        Ok(m) if old.map(identity) == Some(identity(&m)) => {
            staged.persist(path)?;
        }
        Ok(m) => return Err(changed(Some(m))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && old.is_none() => {
            before_create();
            // Linux uses RENAME_NOREPLACE, with a no-clobber hard-link fallback.
            if let Err(err) = staged.persist_noclobber(path) {
                if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(changed(std::fs::symlink_metadata(path).ok()));
                }
                return Err(err.error.into());
            }
        }
        Err(e) => return Err(e).with_context(|| format!("cannot publish {}", path.display())),
    }
    staging.close()?;
    directory.sync_all().with_context(|| {
        format!(
            "published {} but failed to sync its directory",
            path.display()
        )
    })
}

/// Apply `edits`, keeping every other key, entry and comment. Checked before
/// anything is written: a symlinked file (a link to a shared master) is
/// refused rather than written through, and a missing project config means
/// the project is not set up yet.
pub(crate) fn apply_allowlist_writes(root: &Path, edits: &[PlannedEdit]) -> Result<()> {
    let real_root = std::fs::canonicalize(root)
        .with_context(|| format!("failed to resolve {}", root.display()))?;
    for e in edits {
        let path = root.join(e.file);
        // A linked folder on the way (`.claude/` -> elsewhere) would carry the
        // write outside the project, so it is refused like a linked file.
        // trace:STORY-2838 | ai:claude
        let mut dir = root.to_path_buf();
        for part in Path::new(e.file).parent().into_iter().flat_map(Path::iter) {
            dir.push(part);
            let linked = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink());
            let outside = std::fs::canonicalize(&dir).is_ok_and(|d| !d.starts_with(&real_root));
            if linked || outside {
                anyhow::bail!(
                    "{} is a linked folder or leads outside this project; edit the file by hand (nothing was written)",
                    dir.display()
                );
            }
        }
        #[cfg(unix)]
        if e.file.ends_with(".json") {
            for parent in path.ancestors().skip(1) {
                if parent.try_exists()? {
                    check_settings_directory(parent)?;
                    break;
                }
            }
        }
        let meta = std::fs::symlink_metadata(&path);
        if meta.as_ref().is_ok_and(|m| m.file_type().is_symlink()) {
            anyhow::bail!(
                "{} is a symlink; edit its target by hand (nothing was written)",
                path.display()
            );
        }
        if meta.is_err() && !e.file.ends_with(".json") {
            anyhow::bail!(
                "{} does not exist; run `aida init` first (nothing was written)",
                path.display()
            );
        }
    }
    for e in edits {
        let path = root.join(e.file);
        let (tables, key) = e.key.rsplit_once('.').context("setting key has no table")?;
        let tables: Vec<&str> = tables.split('.').collect();
        if e.file.ends_with(".json") {
            // Only a missing file starts empty: any other read error (an
            // unreadable file) aborts, so the user's settings are never
            // replaced by a file holding just our keys. trace:STORY-2838 | ai:claude
            // Bind the preserved mode and ownership to the contents we merge.
            // trace:STORY-2838 | ai:codex
            let read_error = || format!("failed to read {} (nothing was written)", path.display());
            let (mut doc, old) = match std::fs::File::open(&path) {
                Ok(file) => {
                    let (doc, source) = read_settings_source(file).with_context(read_error)?;
                    (doc, Some(source))
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    (Ordered::Obj(Vec::new()), None)
                }
                Err(err) => return Err(err).with_context(read_error),
            };
            let mut node = &mut doc;
            for t in &tables {
                node = node
                    .child(t, Ordered::Obj(Vec::new()))
                    .with_context(|| format!("{} `{t}` is not an object", path.display()))?;
            }
            let Some(Ordered::Arr(list)) = node.child(key, Ordered::Arr(Vec::new())) else {
                anyhow::bail!("{} `{}` is not a list", path.display(), e.key);
            };
            list.extend(e.add.iter().map(|a| Ordered::Leaf(a.as_str().into())));
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // Staged beside the file and renamed over it, so a reader never
            // sees a half-written settings file. The replacement keeps the
            // file's mode and owner (it can hold keys); a new file is 0600.
            // trace:STORY-2838 | ai:claude
            write_settings_keeping_mode(&path, serde_json::to_string_pretty(&doc)? + "\n", old)?;
        } else if e.scalar {
            crate::config_edit::set_nested(&path, &tables, key, e.add[0].as_str().into())?;
        } else {
            let mut doc = crate::config_edit::load_doc(&path)?;
            let mut item = doc.as_item_mut();
            for t in &tables {
                item = item
                    .as_table_like_mut()
                    .with_context(|| format!("{} `{t}` is not a table", path.display()))?
                    .entry(t)
                    .or_insert(toml_edit::table());
            }
            let list = item
                .as_table_like_mut()
                .with_context(|| format!("{} `{}` is not a table", path.display(), e.key))?
                .entry(key)
                .or_insert(toml_edit::value(toml_edit::Array::new()))
                .as_array_mut()
                .with_context(|| format!("{} `{}` is not a list", path.display(), e.key))?;
            for a in &e.add {
                list.push(a.as_str());
            }
            crate::config_edit::save_doc(&path, &doc)?;
        }
    }
    Ok(())
}

/// Whether to apply the edits: `--write`, else a yes at an interactive
/// prompt (never in JSON output or without a terminal, so a headless or
/// piped run only reports).
// trace:STORY-2838 | ai:claude
fn confirm_write(write: bool, json: bool, ask: &mut dyn FnMut() -> Result<bool>) -> Result<bool> {
    if write {
        return Ok(true);
    }
    if json {
        return Ok(false);
    }
    ask()
}

/// The real prompt: only at a terminal, defaulting to No.
fn ask_at_terminal() -> Result<bool> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(false);
    }
    crate::prompt_yes_no("Write these entries? [y/N] ", false)
}

pub(crate) fn run_report_allowlists(
    project_root: &Path,
    agent: Option<&str>,
    json: bool,
    write: bool,
) -> Result<()> {
    run_report_allowlists_with(project_root, agent, json, write, &mut ask_at_terminal)
}

fn run_report_allowlists_with(
    project_root: &Path,
    agent: Option<&str>,
    json: bool,
    write: bool,
    ask: &mut dyn FnMut() -> Result<bool>,
) -> Result<()> {
    let selection = report_agent_selection(project_root, agent)?;
    let mut report = build_allowlist_report(
        selection,
        forge_hosts_from_remotes(&read_git_remotes(project_root)),
    );
    let edits = plan_allowlist_writes(project_root, &report)?;
    if !json {
        print!("{}", render_allowlist_report(&report));
        print!("{}", render_planned_edits(&edits));
    }
    if !edits.is_empty() && confirm_write(write, json, ask)? {
        apply_allowlist_writes(project_root, &edits)?;
        report.dry_run = false;
        if !json {
            println!("Wrote the entries above.");
        }
    } else if !edits.is_empty() && !json {
        println!("Nothing was written; add --write to apply these changes.");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/init_allowlist_report_tests.rs"]
mod tests;
