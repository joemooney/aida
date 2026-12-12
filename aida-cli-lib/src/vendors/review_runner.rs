// trace:STORY-3120 | ai:claude
//! Per-vendor review-runner contract for `launch::review_runner`: the program,
//! a fixed argv that never carries the prompt, and the only auth variables the
//! runner may inherit.

use aida_core::vendors::LaunchVendor;
use anyhow::{anyhow, Result};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReviewVendor {
    pub program: &'static str,
    pub argv: &'static [&'static str],
    pub auth: &'static [&'static str],
    /// Fixed environment variables always set on this vendor's child process
    /// (wins over `parent_env`), used to inject deny-all tool/permission config.
    // trace:STORY-3120 | ai:antigravity
    pub fixed_env: &'static [(&'static str, &'static str)],
    /// Reasoning-effort levels this vendor accepts.
    // trace:STORY-3120 | ai:claude
    pub efforts: &'static [&'static str],
    /// Codex takes effort as a `-c` config override; the rest take `effort_flag`.
    pub effort_as_config: bool,
    /// Optional CLI flag for reasoning effort (`"--effort"` for Claude/Agy, `"--thinking"` for Pi, `None` for OpenCode).
    // trace:STORY-3120 | ai:antigravity
    pub effort_flag: Option<&'static str>,
    /// The vendor's own print-mode time limit, set inside the runner deadline
    /// so the CLI ends its turn before the group kill.
    // trace:STORY-3202 | ai:claude
    pub print_timeout: Option<&'static str>,
    /// Lowercase stderr fragments meaning "not signed in for headless use".
    pub auth_failure: &'static [&'static str],
    /// A live, signed-in run has verified this vendor's print-mode tool
    /// confinement. An unverified vendor runs only when named explicitly: it is
    /// never the automatic challenger and refuses `--post-comment`.
    // trace:STORY-3202 | ai:claude
    pub confinement_verified: bool,
    /// Verified unable to read the user's files beyond the prompt. NOT "safe to
    /// publish": a confined codex or agy still reads its own auth token, so
    /// the publish gate is `RunnerCall::may_post` (this AND `post_allowed`).
    // trace:BUG-2783 | ai:claude
    pub no_read: bool,
    /// Run inside bubblewrap with an empty HOME holding only these auth files:
    /// the vendor's own tools can then read nothing else of the user's.
    // trace:BUG-2783 | ai:claude
    pub confined_auth: Option<ConfinedAuth>,
    /// May publish a PR comment. A confined runner can still read its own auth
    /// token, so only claude (no tools at all) posts until output redaction.
    // trace:BUG-2783 | ai:claude
    pub post_allowed: bool,
    /// The CLI's name as a new user knows it.
    // trace:TASK-3958 | ai:claude
    pub display: &'static str,
    /// How to install the CLI (a phrase following "install it with").
    pub install: &'static str,
    /// How to sign the CLI in.
    pub sign_in: &'static str,
}

/// Where a confined vendor's own auth and config live: `dir` under HOME, or
/// the directory `dir_env` names. Only `files` in it are bound, read-only, at
/// `$HOME/<dir>/<file>`; an absent file is skipped.
///
/// | vendor | dir (or env)                   | files                                 |
/// |--------|--------------------------------|---------------------------------------|
/// | codex  | `.codex` (`CODEX_HOME`)        | `auth.json`, `config.toml`            |
/// | agy    | `.gemini/antigravity-cli`      | `antigravity-oauth-token`, `settings.json` |
// trace:BUG-2783 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ConfinedAuth {
    pub dir: &'static str,
    pub dir_env: Option<&'static str>,
    pub files: &'static [&'static str],
    /// Optional `(service, username, scope_marker_rel)` in the host desktop
    /// Secret Service keyring used to stage `files[0]` into the per-run temp
    /// workdir when `files[0]` is not present on disk.
    // trace:TASK-3972 | ai:antigravity
    pub keyring_fallback: Option<(&'static str, &'static str, &'static str)>,
}

/// A review runner that exited because it is not signed in for headless use.
// trace:STORY-3202 | ai:claude
#[derive(Debug)]
pub(crate) struct AuthRequired {
    pub vendor: &'static str,
    /// The vendor's own words: its stderr tail, else its stdout tail.
    pub stderr: String,
    /// How to sign the vendor in. trace:TASK-3958 | ai:claude
    pub sign_in: &'static str,
    /// The run was bubblewrap-confined, so its auth file was read-only.
    // trace:BUG-2783 | ai:claude
    pub confined: bool,
    /// The exported key not passed on because a subscription login won
    /// (names only). trace:TASK-3972 | ai:claude
    pub key_hint: Option<String>,
}

/// Why a confined run's auth can fail where an unconfined one would not: the
/// vendor's own token refresh cannot rewrite its read-only auth bind.
// trace:BUG-2783 | ai:claude
pub(crate) const CONFINED_AUTH_HINT: &str = "inside the review confinement its auth file is \
     read-only, and a token refresh needs a writable auth file; run the vendor CLI once \
     outside AIDA to refresh";

impl std::fmt::Display for AuthRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // trace:TASK-3958 | ai:claude
        write!(
            f,
            "{} is not signed in: {}, then retry ({} said: {})",
            self.vendor, self.sign_in, self.vendor, self.stderr
        )?;
        if self.confined {
            write!(f, "; {}: {CONFINED_AUTH_HINT}", self.vendor)?;
        }
        key_hint(f, &self.key_hint)
    }
}

impl std::error::Error for AuthRequired {}

/// A review runner that exited because the vendor account hit its usage or
/// rate limit.
// trace:TASK-3972 | ai:antigravity
#[derive(Debug)]
pub(crate) struct QuotaExceeded {
    pub vendor: &'static str,
    pub detail: String,
    pub pass: String,
    /// As [`AuthRequired::key_hint`]. trace:TASK-3972 | ai:claude
    pub key_hint: Option<String>,
}

/// `; <hint>` at the end of an auth or quota error, when a key was withheld.
// trace:TASK-3972 | ai:claude
fn key_hint(f: &mut std::fmt::Formatter<'_>, hint: &Option<String>) -> std::fmt::Result {
    match hint {
        Some(hint) => write!(f, "; {hint}"),
        None => Ok(()),
    }
}

impl std::fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let switch_flag = if self.pass == "challenger" {
            "--challenger-agent"
        } else {
            "--agent"
        };
        let others: Vec<_> = REVIEW_VENDORS
            .iter()
            .filter(|v| v.program != self.vendor && v.confinement_verified)
            .map(|v| format!("{switch_flag} {}", v.program))
            .collect();
        if others.is_empty() {
            write!(
                f,
                "{} hit its usage or rate limit ({}); retry after the limit resets",
                self.vendor, self.detail
            )?;
        } else {
            write!(
                f,
                "{} hit its usage or rate limit ({}); pick another agent with {}, or retry after the limit resets",
                self.vendor,
                self.detail,
                others.join(" or ")
            )?;
        }
        key_hint(f, &self.key_hint)
    }
}

impl std::error::Error for QuotaExceeded {}

const QUOTA_MARKERS: [&str; 8] = [
    "hit your usage limit",
    "reached your usage limit",
    "usage limit exceeded",
    "quota exceeded",
    "rate limit exceeded",
    "insufficient_quota",
    "resource_exhausted",
    "credits are depleted",
];

impl ReviewVendor {
    /// The fixed argv plus `--model`/effort flags, inserted before any `--`.
    /// Callers pass only values validated by `launch::review_tuning`.
    pub(crate) fn argv_with(&self, model: Option<&str>, effort: Option<&str>) -> Vec<String> {
        let mut extra = Vec::new();
        if let Some(model) = model {
            extra.extend(["--model".to_owned(), model.to_owned()]);
        }
        if let Some(effort) = effort {
            self.append_effort_args(&mut extra, effort);
        }
        let mut argv: Vec<String> = self.argv.iter().map(|a| (*a).to_owned()).collect();
        let at = self
            .argv
            .iter()
            .position(|a| *a == "--")
            .unwrap_or(argv.len());
        argv.splice(at..at, extra);
        argv
    }

    pub(crate) fn append_effort_args(&self, args: &mut Vec<String>, effort: &str) {
        if self.effort_as_config {
            args.extend(["-c".to_owned(), format!("model_reasoning_effort={effort}")]);
        } else if let Some(flag) = self.effort_flag {
            args.extend([flag.to_owned(), effort.to_owned()]);
        }
    }

    /// Whether [`Self::append_effort_args`] puts an effort setting on the argv.
    // trace:STORY-3765 | ai:claude
    pub(crate) fn applies_effort(&self) -> bool {
        self.effort_as_config || self.effort_flag.is_some()
    }

    /// Add the effort setting before any `--` in an assembled launch argv.
    // trace:STORY-3801 | ai:claude
    pub(crate) fn insert_effort_args(&self, args: &mut Vec<String>, effort: &str) {
        let at = args.iter().position(|a| a == "--").unwrap_or(args.len());
        let mut setting = Vec::new();
        self.append_effort_args(&mut setting, effort);
        args.splice(at..at, setting);
    }

    /// Number of arguments occupied by an existing effort setting at this position.
    // trace:STORY-3801 | ai:codex
    pub(crate) fn effort_arg_count(&self, args: &[String]) -> usize {
        let Some(arg) = args.first().map(String::as_str) else {
            return 0;
        };
        if arg == "--effort" {
            return 1 + usize::from(args.get(1).is_some_and(|value| !value.starts_with('-')));
        }
        if arg.starts_with("--effort=") {
            return 1;
        }
        if !self.effort_as_config {
            return 0;
        }
        let (value, count) = match arg {
            "-c" | "--config" => (args.get(1).map(String::as_str), 2),
            _ => (
                arg.strip_prefix("--config=")
                    .or_else(|| arg.strip_prefix("-c=").or_else(|| arg.strip_prefix("-c"))),
                1,
            ),
        };
        if let Some((key, _)) = value.and_then(|value| value.split_once('=')) {
            if key.trim() == "model_reasoning_effort" {
                return count;
            }
        }
        0
    }

    /// The "this CLI is missing" refusal, checked before any review starts.
    /// `flag` is the option that picks another vendor (`--agent` for the
    /// finder, `--challenger-agent` for the challenger).
    // trace:TASK-3958 TASK-3592 | ai:claude
    pub(crate) fn missing_message(&self, flag: &str) -> String {
        let others: Vec<_> = (REVIEW_VENDORS.iter())
            .filter(|v| v.program != self.program && v.confinement_verified)
            .map(|v| format!("{flag} {}", v.program))
            .collect();
        format!(
            "reviewing with {} needs the `{}` command, which is not on your PATH: install it \
             with {}, or pick another agent with {}",
            self.display,
            self.program,
            self.install,
            others.join(" or ")
        )
    }

    /// The plain line `--run-review` starts with. `named` is true for
    /// `--agent`; `configured` for a vendor from the user's agent settings.
    // trace:TASK-3670 | ai:claude
    pub(crate) fn start_line(&self, named: bool, configured: bool) -> String {
        let others: Vec<_> = (REVIEW_VENDORS.iter())
            .filter(|v| v.program != self.program && v.confinement_verified)
            .map(|v| format!("--agent {} to use {}", v.program, v.display))
            .collect();
        match (named, configured) {
            (true, _) => format!("Reviewing with {}.", self.display),
            (false, true) => format!(
                "Reviewing with {}, set in your agent settings (pass {}).",
                self.display,
                others.join(" or ")
            ),
            (false, false) => {
                format!(
                    "Reviewing with {} (pass {}).",
                    self.display,
                    others.join(" or ")
                )
            }
        }
    }

    /// Whether `output` carries one of this vendor's not-signed-in messages.
    pub(crate) fn auth_failed(&self, output: &[u8]) -> bool {
        let lower = String::from_utf8_lossy(output).to_ascii_lowercase();
        self.auth_failure.iter().any(|m| lower.contains(m))
    }

    /// Extract a bounded, single-line usage/quota limit diagnostic if `output`
    /// carries a quota or rate-limit failure, stripping unrelated startup noise
    /// (such as `codex-code-mode-host` warnings). Callers must redact secrets
    /// from `output` before calling this method.
    // trace:TASK-3972 | ai:antigravity
    pub(crate) fn quota_failed(&self, output: &[u8]) -> Option<String> {
        const QUOTA_DETAIL_CAP: usize = 240;
        let bound_detail = |raw: &str| -> String {
            let single: String = raw
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let trimmed = single.trim();
            if trimmed.len() <= QUOTA_DETAIL_CAP {
                return trimmed.to_owned();
            }
            let mut end = QUOTA_DETAIL_CAP;
            while end > 0 && !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}...", &trimmed[..end])
        };
        let text = String::from_utf8_lossy(output);
        let lower = text.to_ascii_lowercase();
        if !QUOTA_MARKERS.iter().any(|m| lower.contains(m)) {
            return None;
        }
        let matching_line = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .find(|l| {
                let l_low = l.to_ascii_lowercase();
                QUOTA_MARKERS.iter().any(|m| l_low.contains(m))
            })
            .map(|l| {
                let cleaned = l
                    .strip_prefix("ERROR:")
                    .or_else(|| l.strip_prefix("error:"))
                    .or_else(|| l.strip_prefix("Error:"))
                    .unwrap_or(l)
                    .trim();
                if let Some(idx) = cleaned.find("Message: ") {
                    let msg = &cleaned[idx + "Message: ".len()..];
                    let msg = msg
                        .split(" , Status:")
                        .next()
                        .unwrap_or(msg)
                        .split("\",")
                        .next()
                        .unwrap_or(msg)
                        .trim();
                    if !msg.is_empty() {
                        return bound_detail(msg);
                    }
                }
                bound_detail(cleaned)
            });
        matching_line.or_else(|| Some(bound_detail(text.trim())))
    }
}

/// Claude: user settings only, hooks off, no MCP servers, no tools, no
/// commands; `--print` reads the prompt from stdin.
const CLAUDE: ReviewVendor = ReviewVendor {
    program: "claude",
    argv: &[
        "--print",
        "--setting-sources=user",
        "--settings",
        r#"{"disableAllHooks":true}"#,
        "--strict-mcp-config",
        "--tools",
        "",
        "--disable-slash-commands",
        "--no-session-persistence",
    ],
    auth: &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CONFIG_DIR",
    ],
    fixed_env: &[],
    efforts: &["low", "medium", "high", "xhigh", "max"],
    effort_as_config: false,
    effort_flag: Some("--effort"),
    print_timeout: None,
    // Claude prints this on stdout. trace:TASK-3958 | ai:claude
    auth_failure: &["not logged in", "invalid api key"],
    confinement_verified: true,
    // `--tools ""` leaves the session with no file-read tool at all.
    no_read: true,
    confined_auth: None,
    post_allowed: true,
    display: "Claude Code",
    install: "`npm install -g @anthropic-ai/claude-code`",
    sign_in: "run `claude` and use /login",
};

/// Codex: read-only sandbox, no session file; `-` reads the prompt from stdin.
const CODEX: ReviewVendor = ReviewVendor {
    program: "codex",
    argv: &[
        "exec",
        "--sandbox=read-only",
        "--skip-git-repo-check",
        "--ephemeral",
        "--",
        "-",
    ],
    auth: &["OPENAI_API_KEY", "CODEX_HOME"],
    fixed_env: &[],
    efforts: &["low", "medium", "high", "xhigh"],
    effort_as_config: true,
    effort_flag: None,
    print_timeout: None,
    // A rejected or unrefreshable token: inside bubblewrap its auth.json is a
    // read-only bind, so a refresh that must rewrite it fails. trace:BUG-2783 | ai:claude
    auth_failure: &[
        "could not be refreshed",
        "refresh token",
        "401 unauthorized",
        "not logged in",
    ],
    // Tool use is confined; its whole-disk read scope is BUG-2783's.
    confinement_verified: true,
    // `--sandbox=read-only` reads anything visible, so the runner sees only
    // the bubblewrap view: system dirs, TLS/DNS files and its own auth.
    no_read: true,
    confined_auth: Some(ConfinedAuth {
        dir: ".codex",
        dir_env: Some("CODEX_HOME"),
        files: &["auth.json", "config.toml"],
        keyring_fallback: None,
    }),
    post_allowed: false,
    display: "the Codex CLI",
    install: "`npm install -g @openai/codex`",
    sign_in: "run `codex login`",
};

/// Antigravity: piped text on stdin selects print mode. In a live agy 1.5.18
/// probe with the argv below and the runner's print timeout, piping
/// `Reply with only PONG.` returned `PONG` with exit 0. Bare `--print` required
/// an argument, and `--print=` failed with an empty-prompt error.
/// The runner requests plan mode and disables slash commands. In the probe,
/// agy warned that plan mode has no effect with slash commands disabled.
/// The runner uses an empty cwd, requests `--sandbox`, and supplies
/// `--settings` to deny every tool rule agy names. The probe only checked
/// print mode, so `confinement_verified` stays false.
// trace:STORY-3202 | ai:claude
// trace:TASK-3686 TASK-3972 | ai:codex+antigravity
pub(crate) const AGY: ReviewVendor = ReviewVendor {
    program: "agy",
    argv: &[
        "--output-format=text",
        "--mode=plan",
        "--sandbox",
        AGY_DENY_ALL_SETTINGS,
        "--disable-slash-commands",
    ],
    auth: &["GEMINI_API_KEY"],
    fixed_env: &[],
    efforts: &["low", "medium", "high", "xhigh", "max"],
    effort_as_config: false,
    effort_flag: Some("--effort"),
    print_timeout: Some("--print-timeout"),
    auth_failure: &[
        "authentication failed",
        "authentication required",
        "please sign in",
        "not logged into antigravity",
    ],
    confinement_verified: false,
    // Reads were seen allowed anywhere, so it runs in the bubblewrap view.
    no_read: true,
    confined_auth: Some(ConfinedAuth {
        dir: ".gemini/antigravity-cli",
        dir_env: None,
        files: &["antigravity-oauth-token", "settings.json"],
        keyring_fallback: Some((
            "gemini",
            "antigravity",
            ".config/antigravity/credential-user-scope",
        )),
    }),
    post_allowed: false,
    display: "the Antigravity CLI",
    install: "the Antigravity installer",
    sign_in: "run `agy` and sign in",
};

/// OpenCode (`opencode run`): non-interactive run mode reading the prompt from stdin,
/// with `OPENCODE_CONFIG_CONTENT` disabling every tool and denying every permission
/// rule (v1 `permission` map, v2 `permissions` array, and `tools` booleans).
/// Tool confinement and read restriction are not verified live and it does not use
/// the BUG-2783 bwrap wrapper, so `confinement_verified`, `no_read`, and `post_allowed`
/// stay `false`.
// trace:STORY-3120 | ai:antigravity
pub(crate) const OPENCODE: ReviewVendor = ReviewVendor {
    program: "opencode",
    argv: &["run"],
    auth: &[
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "OPENCODE_API_KEY",
    ],
    fixed_env: &[("OPENCODE_CONFIG_CONTENT", OPENCODE_DENY_ALL_CONFIG)],
    efforts: &["low", "medium", "high", "xhigh"],
    effort_as_config: false,
    effort_flag: None,
    print_timeout: None,
    auth_failure: &["authentication failed", "unauthorized", "api key"],
    confinement_verified: false,
    no_read: false,
    confined_auth: None,
    post_allowed: false,
    display: "OpenCode",
    install: "`npm install -g opencode-ai`",
    sign_in: "run `opencode auth login`",
};

/// OpenCode runtime configuration override (`OPENCODE_CONFIG_CONTENT`): disables
/// every built-in tool (`tools`) and denies every permission in both OpenCode v1
/// (`permission`) and v2 (`permissions`) schemas so a hostile prompt cannot run
/// shell commands, edit files, read local files, or fetch URLs.
const OPENCODE_DENY_ALL_CONFIG: &str = concat!(
    r#"{"tools":{"bash":false,"shell":false,"edit":false,"write":false,"patch":false,"#,
    r#""read":false,"glob":false,"grep":false,"list":false,"webfetch":false,"#,
    r#""todowrite":false,"todoread":false,"task":false,"mcp":false},"#,
    r#""permission":{"*":"deny","bash":"deny","shell":"deny","edit":"deny","write":"deny","#,
    r#""patch":"deny","read":"deny","glob":"deny","grep":"deny","list":"deny","#,
    r#""webfetch":"deny","todowrite":"deny","todoread":"deny","task":"deny","mcp":"deny"},"#,
    r#""permissions":[{"action":"*","resource":"*","effect":"deny"},"#,
    r#"{"action":"shell","resource":"*","effect":"deny"},"#,
    r#"{"action":"bash","resource":"*","effect":"deny"},"#,
    r#"{"action":"edit","resource":"*","effect":"deny"},"#,
    r#"{"action":"write","resource":"*","effect":"deny"},"#,
    r#"{"action":"read","resource":"*","effect":"deny"},"#,
    r#"{"action":"webfetch","resource":"*","effect":"deny"}]}"#
);

/// Pi coding agent (`pi --print --no-tools --no-session --no-extensions --no-skills --no-prompt-templates`):
/// non-interactive print mode reading the prompt from stdin with all tools, extensions,
/// skills, and prompt templates disabled, taking reasoning effort via `--thinking <LEVEL>`.
/// `confinement_verified`, `no_read`, and `post_allowed` stay `false` unless run through the BUG-2783 bwrap wrapper.
// trace:STORY-3120 | ai:antigravity
pub(crate) const PI: ReviewVendor = ReviewVendor {
    program: "pi",
    argv: &[
        "--print",
        "--no-tools",
        "--no-session",
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
    ],
    auth: &[
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "PI_CODING_AGENT_DIR",
    ],
    fixed_env: &[],
    efforts: &["low", "medium", "high", "xhigh"],
    effort_as_config: false,
    effort_flag: Some("--thinking"),
    print_timeout: None,
    auth_failure: &["authentication failed", "unauthorized", "api key"],
    confinement_verified: false,
    no_read: false,
    confined_auth: None,
    post_allowed: false,
    display: "the Pi coding agent CLI",
    install: "`npm install -g @mariozechner/pi-coding-agent`",
    sign_in: "run `pi` and sign in",
};

/// agy's session-only settings: deny every permission rule kind it names
/// (file reads at any path, writes, shell commands, MCP tools and URL access).
pub(crate) const AGY_DENY_ALL_SETTINGS: &str = concat!(
    r#"--settings={"permissions":{"deny":["read_file(*)","read_file(/)","#,
    r#""write_file(*)","write_file(/)","command(*)","mcp(*)","read_url(*)","#,
    r#""execute_url(*)","download_url(*)"]}}"#
);

/// agy's session-only settings when running with `GEMINI_API_KEY` / `GOOGLE_API_KEY`:
/// adds `"modelProvider":"gemini"` so `agy` authenticates directly with the
/// API key instead of requiring an OAuth login session.
// trace:TASK-3972 | ai:antigravity
pub(crate) const AGY_GEMINI_API_KEY_SETTINGS: &str = concat!(
    r#"--settings={"permissions":{"deny":["read_file(*)","read_file(/)","#,
    r#""write_file(*)","write_file(/)","command(*)","mcp(*)","read_url(*)","#,
    r#""execute_url(*)","download_url(*)"]},"modelProvider":"gemini"}"#
);

/// `agy models` for the lane-host auth probe: needs sign-in, sends no prompt,
/// so it carries no untrusted input to confine.
pub(crate) const AGY_AUTH_PROBE: ReviewVendor = ReviewVendor {
    argv: &["models"],
    print_timeout: None,
    confined_auth: None,
    ..AGY
};

/// `codex login status`: answers from the local auth file in milliseconds,
/// `Not logged in` on stderr with exit 1. A signed-out `codex exec` never says
/// so: it retries its connection until the review deadline. Confined like the
/// review, so it checks the same auth files the review would see.
// trace:TASK-3955 | ai:claude
pub(crate) const CODEX_SIGN_IN_PROBE: ReviewVendor = ReviewVendor {
    argv: &["login", "status"],
    auth_failure: &["not logged in"],
    ..CODEX
};

/// The finder when neither `--agent` nor `[agents] vendor` names one.
// trace:BUG-2775 | ai:claude
pub(crate) const DEFAULT_REVIEW_VENDOR: &ReviewVendor = &CLAUDE;

/// Every vendor with a hardened review contract.
// trace:STORY-3120 | ai:claude
pub(crate) const REVIEW_VENDORS: [&ReviewVendor; 5] = [&CLAUDE, &CODEX, &AGY, &OPENCODE, &PI];

/// The review contract for `raw`. Unknown names are refused, never defaulted;
/// every launch vendor has a hardened review contract.
// trace:STORY-3202 | ai:claude
pub(crate) fn review_vendor(raw: &str) -> Result<&'static ReviewVendor> {
    match LaunchVendor::parse(raw).map_err(|e| anyhow!("{e}"))? {
        LaunchVendor::Claude => Ok(&CLAUDE),
        LaunchVendor::Codex => Ok(&CODEX),
        LaunchVendor::Agy => Ok(&AGY),
    }
}

/// Look up a review vendor by CLI name (`claude`, `codex`, `agy`/`antigravity`,
/// `opencode`, or `pi`).
// trace:STORY-3120 | ai:antigravity
pub(crate) fn review_vendor_ext(raw: &str) -> Result<&'static ReviewVendor> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("opencode") {
        return Ok(&OPENCODE);
    }
    if trimmed.eq_ignore_ascii_case("pi") {
        return Ok(&PI);
    }
    review_vendor(trimmed)
        .map_err(|_| anyhow!("`{trimmed}` is not a vendor AIDA can launch for code review; use claude, codex, antigravity, opencode or pi"))
}
