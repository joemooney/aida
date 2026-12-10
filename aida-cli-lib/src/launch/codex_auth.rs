//! Host-only, non-renewing ChatGPT credential delivery. Never serialize the
//! host cache or refresh material into the lane, argv, environment or receipts.
// trace:STORY-2593 | ai:codex
use super::{Mount, WriteProfile};
use crate::vendors::codex_auth_hints as hints;
use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::fs::File;
use std::io::{Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Resolve only the shipped npm package layout, without evaluating its JS.
/// Layout discovery supplies no trust: ChatGPT admission still hashes the leaf.
// trace:BUG-2484 | ai:codex
pub(crate) fn resolve_native_program(program: &Path) -> Result<PathBuf> {
    let program = std::fs::canonicalize(program)?;
    if !program.ends_with("@openai/codex/bin/codex.js") {
        return Ok(program);
    }
    let package = program.parent().unwrap().parent().unwrap();
    let (platform, target) = match std::env::consts::ARCH {
        "x86_64" => ("codex-linux-x64", "x86_64-unknown-linux-musl"),
        "aarch64" => ("codex-linux-arm64", "aarch64-unknown-linux-musl"),
        _ => anyhow::bail!("contained Codex npm wrapper architecture unsupported"),
    };
    let leaf = format!("vendor/{target}/bin/codex");
    // npm optional dependency, hoisted dependency, then older bundled layout.
    let candidates = [
        package
            .join("node_modules/@openai")
            .join(platform)
            .join(&leaf),
        package.parent().unwrap().join(platform).join(&leaf),
        package.join(&leaf),
    ];
    for candidate in candidates {
        match std::fs::metadata(&candidate) {
            Ok(md) => {
                let perm = md.mode() & 0o7777;
                // SAFETY: geteuid(2) has no preconditions and cannot fail.
                let me = unsafe { libc::geteuid() };
                anyhow::ensure!(
                    md.is_file() && md.mode() & 0o111 != 0,
                    "contained Codex npm native executable refused (mode 0o{perm:04o}, owner uid {}, gid {}, effective uid {me}): {:?}",
                    md.uid(),
                    md.gid(),
                    candidate.as_os_str()
                );
                return std::fs::canonicalize(candidate)
                    .context("contained Codex npm native executable unavailable");
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).context("contained Codex npm native executable unavailable")
            }
        }
    }
    anyhow::bail!(
        "contained Codex npm native executable missing under {}; reinstall the Codex package",
        package.display()
    )
}

pub(super) const RELAUNCH: &str =
    "contained ChatGPT authentication unavailable or expired; reauthenticate on the host, then relaunch";
pub(super) const MARGIN: i64 = 300;
const BASELINE: i64 = 3600;
pub(crate) const DEFAULT_MIN_GRANT_SECS: i64 = 1800;
const BOUND: usize = 65536;
// trace:TASK-3463 | ai:codex — exact 0.167.0 musl executable and help fixture.
pub(crate) const PROGRAM_SHA256: &str =
    "cdcb45aaa01d0f14e298985e09465aebccd47f64ecd298aea44814af7b62bbda";

/// Pin the probed interface without executing lane-selected code on the host.
/// The actual vendor execution still happens only within the contained lane.
/// Hash each launch: unchanged device/inode/size/mtime can conceal rewritten
/// bytes, so that metadata tuple alone is insufficient for a cached admission.
pub(crate) fn require_program(program: &Path, expected_sha256: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(program)
        .context("contained ChatGPT executable unavailable")?;
    let md = file.metadata()?;
    // The recorded musl executable is approximately 305 MiB.
    let limit = 512 * 1024 * 1024;
    anyhow::ensure!(
        md.is_file() && md.len() <= limit,
        "contained ChatGPT executable refused"
    );
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    let mut total = 0;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        anyhow::ensure!(total <= limit, "contained ChatGPT executable exceeds bound");
        digest.update(&buffer[..n]);
    }
    anyhow::ensure!(
        format!("{:x}", digest.finalize()) == expected_sha256,
        "contained ChatGPT auth refused: re-probe this codex binary (supported: codex-cli 0.167.0 SHA-256 {PROGRAM_SHA256}); put the probed native codex binary first on PATH"
    );
    Ok(())
}
pub(super) const OAUTH_HOSTS: [&str; 4] = [
    "auth.openai.com",
    "auth0.openai.com",
    "openai.auth0.com",
    "auth.chatgpt.com",
];

// Intentionally no Debug/Serialize: only the sealed reduced leaf can cross.
pub(super) struct Credential {
    pub file: File,
    pub deadline: i64,
    pub expires_at: i64,
}

// trace:BUG-2486 | ai:codex
impl Credential {
    /// Keep the lane TTL and its launch diagnostic bound to the same deadline.
    pub(super) fn launch_lifetime(&self, requested: i64, now: i64) -> (i64, String) {
        let effective = self.deadline.saturating_sub(now);
        let diagnostic =
            hints::launch_lifetime(requested, effective, self.deadline, self.expires_at);
        (effective, diagnostic)
    }
}

/// No endpoint-level TLS inspection exists in the CONNECT broker. Deny the
/// entire OAuth hosts, even if trusted policy allows them for other vendors.
pub(super) fn exclude_oauth_hosts(allowed: &mut Vec<String>) {
    allowed.retain(|h| !OAUTH_HOSTS.contains(&h.as_str()));
}

// This reads lifetime/routing metadata from the trusted host cache, not a
// signature check or a new source of grant authority. Upstream verifies tokens.
fn claims(token: &str) -> Result<serde_json::Value> {
    let parts: Vec<_> = token.split('.').collect();
    anyhow::ensure!(parts.len() == 3, "ChatGPT token claims invalid");
    let bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| anyhow::anyhow!("ChatGPT token claims invalid"))?;
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("ChatGPT token claims invalid"))
}

// Launch callers enforce executable compatibility before this reader; doctor
// reads the same bounded metadata without executing or admitting the vendor.
fn read_credentials(home: &Path, owner: u32) -> Result<serde_json::Value> {
    let file = std::fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(home.join("auth.json"))
        .map_err(|_| anyhow::anyhow!("ChatGPT file credentials unavailable; keyring logins unsupported; relaunch after host login"))?;
    let md = file.metadata()?;
    anyhow::ensure!(
        md.is_file()
            && md.nlink() == 1
            && md.uid() == owner
            && md.mode() & 0o7777 == 0o600
            && md.len() <= BOUND as u64,
        "ChatGPT credential identity or permissions refused (requires private mode 0600)"
    );
    let mut bytes = vec![0; BOUND + 1];
    let n = file
        .read_at(&mut bytes, 0)
        .context("ChatGPT credentials unreadable")?;
    anyhow::ensure!(n <= BOUND, "ChatGPT credentials exceed bound");
    // Do not propagate serde errors: a type mismatch can echo secret values.
    let value: serde_json::Value = serde_json::from_slice(&bytes[..n])
        .map_err(|_| anyhow::anyhow!("ChatGPT credentials invalid"))?;
    anyhow::ensure!(
        value.get("auth_mode").and_then(|v| v.as_str()) == Some("chatgpt"),
        "ChatGPT file login required; keyring and other auth modes unsupported"
    );
    Ok(value)
}

// trace:BUG-2486 | ai:codex
pub(crate) fn token_expiry(home: &Path, owner: u32) -> Result<i64> {
    access_expiry(&read_credentials(home, owner)?)
}

fn access_expiry(value: &serde_json::Value) -> Result<i64> {
    let access = value
        .pointer("/tokens/access_token")
        .and_then(|v| v.as_str())
        .context("ChatGPT access token missing")?;
    claims(access)?
        .get("exp")
        .and_then(|v| v.as_i64())
        .context("ChatGPT access-token expiry missing")
}

// trace:BUG-2486 | ai:codex — resolve only the caller's pinned trusted policy.
pub(super) fn minimum_grant(policy: &toml::Value) -> Result<i64> {
    policy
        .get("contained")
        .and_then(|c| c.get(hints::MIN_GRANT_KEY))
        .map(|v| {
            v.as_integer()
                .filter(|n| *n > 0)
                .context(hints::MIN_GRANT_INVALID)
        })
        .transpose()
        .map(|floor| floor.unwrap_or(DEFAULT_MIN_GRANT_SECS))
}

// trace:BUG-2486 | ai:codex
pub(super) fn grant_deadline(now: i64, exp: i64, ttl: i64, floor: i64) -> Result<i64> {
    anyhow::ensure!(floor > 0, "{}", hints::MIN_GRANT_INVALID);
    let requested = now
        .checked_add(if ttl > 0 { ttl } else { BASELINE })
        .context("ChatGPT deadline invalid")?;
    let cap = exp.saturating_sub(MARGIN);
    let deadline = requested.min(cap);
    anyhow::ensure!(
        cap >= requested || deadline.saturating_sub(now) >= floor,
        "{}",
        hints::floor_refusal(exp, exp.saturating_sub(now), floor)
    );
    Ok(deadline)
}

pub(super) fn prepare(home: &Path, owner: u32, ttl: i64, floor: i64) -> Result<Credential> {
    let value = read_credentials(home, owner)?;
    let tokens = value.get("tokens").context("ChatGPT tokens missing")?;
    let access = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .context("ChatGPT access token missing")?;
    let id = tokens
        .get("id_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .context("ChatGPT identity token missing")?;
    let identity = claims(id)?;
    let account = identity
        .pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .context("ChatGPT identity account routing missing")?;
    // Account ID is derived from the identity claim the approved CLI uses.
    // Refuse conflicting host routing rather than silently switching account.
    anyhow::ensure!(
        tokens
            .get("account_id")
            .and_then(|v| v.as_str())
            .is_none_or(|v| v == account),
        "ChatGPT account routing mismatch"
    );
    let exp = access_expiry(&value)?;
    let now = chrono::Utc::now().timestamp();
    let deadline = grant_deadline(now, exp, ttl, floor)?;
    // No other host-cache fields are copied. Codex needs explicit account
    // routing and a recent cache timestamp to avoid its refresh path. Derive
    // routing from the approved ID token and stamp this leaf's delivery time;
    // this neither refreshes the bearer nor extends its checked expiry.
    let reduced = serde_json::json!({"auth_mode":"chatgpt", "tokens": {
        "access_token":access, "id_token":id, "refresh_token":"", "account_id":account
    }, "last_refresh":chrono::Utc::now().to_rfc3339()});
    let fd = unsafe {
        libc::memfd_create(
            c"aida-codex-auth".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    anyhow::ensure!(fd >= 0, "ChatGPT memory leaf unavailable");
    let mut leaf = unsafe { File::from_raw_fd(fd) };
    use std::os::unix::fs::PermissionsExt;
    leaf.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    leaf.write_all(&serde_json::to_vec(&reduced)?)?;
    anyhow::ensure!(
        unsafe {
            libc::fcntl(
                leaf.as_raw_fd(),
                libc::F_ADD_SEALS,
                libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL,
            )
        } == 0,
        "ChatGPT memory leaf sealing failed"
    );
    leaf.rewind()?;
    Ok(Credential {
        file: leaf,
        deadline,
        expires_at: exp,
    })
}

pub(super) fn bind(
    profile: &mut WriteProfile,
    private_home: &Path,
    auth: Credential,
) -> Result<i64> {
    let config = private_home.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "cli_auth_credentials_store = \"file\"\n{}",
            profile.native()
        ),
    )?;
    profile.add(&config, false)?;
    let path = private_home.join("auth.json");
    std::fs::write(&path, "")?;
    profile.mounts.push(Mount {
        data: true,
        file: auth.file,
        path,
        writable: false,
    });
    Ok(auth.deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn bug2901_npm_refusal_reports_exact_path_mode_and_identity() {
        let npm = tempfile::tempdir().unwrap();
        let package = npm.path().canonicalize().unwrap().join("@openai/codex");
        let wrapper = package.join("bin/codex.js");
        let arch = std::env::consts::ARCH;
        let native = package.join(format!("vendor/{arch}-unknown-linux-musl/bin/codex"));
        for path in [&wrapper, &native] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "fixture").unwrap();
        }
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o644)).unwrap();
        let metadata = native.metadata().unwrap();
        // SAFETY: geteuid(2) has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let expected = format!(
            "contained Codex npm native executable refused (mode 0o0644, owner uid {}, gid {}, effective uid {}): {:?}",
            metadata.uid(), metadata.gid(), euid, native.as_os_str(),
        );
        assert_eq!(
            resolve_native_program(&wrapper).unwrap_err().to_string(),
            expected
        );
    }
}
