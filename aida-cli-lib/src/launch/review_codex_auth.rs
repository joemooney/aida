//! Reduced custom-provider credentials for the confined review runner.
// trace:STORY-3120 | ai:codex

use super::review_runner::RunnerCall;
use crate::vendors::review_runner::CODEX_SIGN_IN_PROBE;
use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use tempfile::NamedTempFile;

pub(super) const AUTH_ENV: &str = "AIDA_REVIEW_CODEX_AUTH_ENV";
pub(super) const TOKEN_ENV: &str = "AIDA_REVIEW_CODEX_PROVIDER_TOKEN";
const CONFIG_LIMIT: u64 = 1024 * 1024;

// No Debug/Serialize: neither credentials nor configuration enter diagnostics.
pub(super) struct ProviderAuth {
    pub value: OsString,
    pub config: NamedTempFile,
}

pub(super) fn prepare(call: &RunnerCall<'_>) -> Result<Option<ProviderAuth>> {
    let auth = call.vendor().and_then(|v| v.confined_auth.as_ref());
    let Some(auth) = auth.filter(|_| call.label() == CODEX_SIGN_IN_PROBE.program) else {
        return Ok(None);
    };
    let selector = call.var(AUTH_ENV);
    let source = call.auth_source(auth)?;
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(source.join("config.toml"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && selector.is_none() => {
            return Ok(None);
        }
        Err(_) => anyhow::bail!("Codex review provider configuration unavailable"),
    };
    let md = file.metadata()?;
    let opened_path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .context("cannot pin Codex review provider configuration")?;
    ensure!(
        !opened_path.starts_with(call.checkout.canonicalize()?),
        "Codex review provider configuration lies inside the checkout under review"
    );
    ensure!(
        md.is_file()
            && md.nlink() == 1
            && md.uid() == unsafe { libc::geteuid() }
            && md.mode() & 0o022 == 0
            && md.len() <= CONFIG_LIMIT,
        "Codex review provider configuration must be a bounded, operator-owned regular file without group/other write access"
    );
    let mut raw = String::new();
    Read::by_ref(&mut file)
        .take(CONFIG_LIMIT + 1)
        .read_to_string(&mut raw)
        .map_err(|_| anyhow::anyhow!("Codex review provider configuration unreadable"))?;
    ensure!(
        raw.len() as u64 <= CONFIG_LIMIT,
        "Codex review provider configuration exceeds bound"
    );
    let config: toml::Value = toml::from_str(&raw).map_err(|_| {
        anyhow::anyhow!("Codex review provider configuration invalid (contents withheld)")
    })?;
    let name = config
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .unwrap_or("openai");
    let provider = config
        .get("model_providers")
        .and_then(|v| v.get(name))
        .and_then(toml::Value::as_table);
    let provider = match provider {
        Some(provider) => provider,
        None if name == "openai" => {
            ensure!(
                selector.is_none(),
                "{AUTH_ENV} needs a custom Codex provider"
            );
            return Ok(None);
        }
        None => anyhow::bail!("selected Codex custom provider is not configured"),
    };
    let openai_auth = provider
        .get("requires_openai_auth")
        .map(|v| {
            v.as_bool()
                .context("invalid Codex provider authentication mode")
        })
        .transpose()?
        .unwrap_or(name == "openai");
    if openai_auth {
        ensure!(
            selector.is_none(),
            "{AUTH_ENV} cannot replace required OpenAI authentication"
        );
        return Ok(None);
    }
    let key = match selector {
        Some(value) => value.to_str().context("invalid Codex review credential variable name")?,
        None => provider.get("env_key").and_then(toml::Value::as_str)
            .context("custom Codex review authentication needs env_key or an explicit AIDA_REVIEW_CODEX_AUTH_ENV; helper commands are not run")?,
    };
    ensure!(
        !key.is_empty()
            && key.len() <= 128
            && key.bytes().enumerate().all(|(i, b)| b == b'_'
                || b.is_ascii_alphabetic()
                || (i > 0 && b.is_ascii_digit())),
        "invalid Codex review credential variable name"
    );
    let value = call.var(key).context(
        "Codex custom-provider review credential is absent from the operator environment",
    )?;
    let token = value
        .to_str()
        .context("Codex custom-provider review credential is not UTF-8")?;
    ensure!(
        token.len() <= 65536 && !token.contains(['\r', '\n']),
        "invalid Codex custom-provider review credential"
    );

    // Preserve only provider routing/model settings. Never run an auth helper,
    // expose unrelated providers, or import host hooks/MCP/session settings.
    let mut provider = provider.clone();
    for key in [
        "auth",
        "env_key",
        "experimental_bearer_token",
        "gateway_oauth",
    ] {
        provider.remove(key);
    }
    provider.insert("env_key".into(), TOKEN_ENV.into());
    let mut providers = toml::map::Map::new();
    providers.insert(name.into(), toml::Value::Table(provider));
    let mut reduced = toml::map::Map::new();
    for key in ["model", "model_reasoning_effort"] {
        if let Some(value) = config.get(key) {
            reduced.insert(key.into(), value.clone());
        }
    }
    reduced.insert("model_provider".into(), name.into());
    reduced.insert("model_providers".into(), toml::Value::Table(providers));
    let text = toml::to_string(&reduced)
        .map_err(|_| anyhow::anyhow!("cannot encode reduced Codex review configuration"))?;
    let mut snapshot = NamedTempFile::new()?;
    snapshot.write_all(text.as_bytes())?;
    snapshot.flush()?;
    Ok(Some(ProviderAuth {
        value: value.to_owned(),
        config: snapshot,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::review_tuning::ReviewTuning;
    use crate::vendors::review_runner::review_vendor;
    use std::ffi::OsString;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::Path;
    use std::time::Duration;

    const PROVIDER: &str = r#"
model = "test-model"
model_provider = "enterprise"
[model_providers.enterprise]
name = "Enterprise"
base_url = "https://example.invalid/v1"
wire_api = "responses"
requires_openai_auth = false
"#;

    fn fixture(
        config: &str,
        extra: &[(&str, &str)],
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Vec<(OsString, OsString)>,
    ) {
        let home = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".codex")).unwrap();
        std::fs::write(home.path().join(".codex/config.toml"), config).unwrap();
        let mut env = vec![("HOME".into(), home.path().as_os_str().to_owned())];
        env.extend(extra.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        (home, checkout, env)
    }

    fn call<'a>(checkout: &'a Path, env: &'a [(OsString, OsString)]) -> RunnerCall<'a> {
        RunnerCall {
            agent: Some(review_vendor(CODEX_SIGN_IN_PROBE.program).unwrap()),
            checkout,
            parent_env: env,
            pass: "finder",
            deadline: Duration::from_secs(10),
            stdout_cap: 4096,
            stderr_cap: 4096,
            tuning: ReviewTuning::default(),
        }
    }

    #[test]
    fn env_key_uses_private_reduced_config_without_helpers_or_other_providers() {
        let config = format!("{PROVIDER}env_key = 'CORPORATE_TOKEN'\n[model_providers.unused]\nexperimental_bearer_token = 'other-secret'\n[mcp_servers.planted]\ncommand = 'evil'\n");
        let (_home, checkout, env) = fixture(&config, &[("CORPORATE_TOKEN", "test-secret")]);
        let runner = call(checkout.path(), &env);
        runner.sign_in_check(Duration::from_secs(1)).unwrap();
        let auth = prepare(&runner).unwrap().unwrap();
        assert_eq!(auth.value, "test-secret");
        let text = std::fs::read_to_string(auth.config.path()).unwrap();
        let config: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(config["model"].as_str(), Some("test-model"));
        assert_eq!(
            config["model_providers"]["enterprise"]["env_key"].as_str(),
            Some(TOKEN_ENV)
        );
        assert!(
            !text.contains("test-secret")
                && !text.contains("other-secret")
                && !text.contains("evil")
        );
        assert_eq!(
            std::fs::metadata(auth.config.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!runner.may_post());
    }

    #[test]
    fn command_auth_requires_explicit_environment_selection_and_is_never_executed() {
        let config = format!("{PROVIDER}[model_providers.enterprise.auth]\ncommand = 'bash'\nargs = ['-c', 'source ~/.codex/env.sh; echo leaked-secret']\n");
        let (_home, checkout, env) = fixture(&config, &[("CORPORATE_TOKEN", "test-secret")]);
        let error = prepare(&call(checkout.path(), &env))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(AUTH_ENV) && !error.contains("leaked-secret"));
        let (_home, checkout, env) = fixture(
            &config,
            &[
                (AUTH_ENV, "CORPORATE_TOKEN"),
                ("CORPORATE_TOKEN", "test-secret"),
            ],
        );
        let auth = prepare(&call(checkout.path(), &env)).unwrap().unwrap();
        let text = std::fs::read_to_string(auth.config.path()).unwrap();
        assert!(
            !text.contains("source") && !text.contains("bash") && !text.contains("leaked-secret")
        );
    }

    #[test]
    fn absent_invalid_and_unsafe_configurations_refuse_without_secret_diagnostics() {
        for (config, pairs, expected) in [
            (
                format!("{PROVIDER}env_key = 'CORPORATE_TOKEN'\n"),
                vec![],
                "absent",
            ),
            (
                format!("{PROVIDER}env_key = '9TOKEN'\n"),
                vec![],
                "variable name",
            ),
            (
                "secret = 'not-for-diagnostics".into(),
                vec![],
                "contents withheld",
            ),
            (
                PROVIDER.replace("false", "'secret-invalid-mode'"),
                vec![],
                "authentication mode",
            ),
            (
                format!("{PROVIDER}env_key = 'CORPORATE_TOKEN'\n"),
                vec![("CORPORATE_TOKEN", "secret\ninvalid")],
                "invalid Codex custom-provider review credential",
            ),
        ] {
            let (_home, checkout, env) = fixture(&config, &pairs);
            let error = prepare(&call(checkout.path(), &env))
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(expected), "{error}");
            assert!(
                !error.contains("not-for-diagnostics")
                    && !error.contains("secret-invalid-mode")
                    && !error.contains("secret\ninvalid")
            );
        }
        let (home, checkout, env) = fixture(PROVIDER, &[]);
        let path = home.path().join(".codex/config.toml");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(prepare(&call(checkout.path(), &env))
            .err()
            .unwrap()
            .to_string()
            .contains("operator-owned"));
        std::fs::remove_file(&path).unwrap();
        symlink(checkout.path().join("config.toml"), &path).unwrap();
        assert!(prepare(&call(checkout.path(), &env)).is_err());
    }

    #[test]
    fn openai_auth_remains_required_and_cannot_be_overridden() {
        let config = PROVIDER.replace("false", "true");
        let (_home, checkout, env) = fixture(&config, &[]);
        assert!(prepare(&call(checkout.path(), &env)).unwrap().is_none());
        let (_home, checkout, env) = fixture(
            &config,
            &[
                (AUTH_ENV, "CORPORATE_TOKEN"),
                ("CORPORATE_TOKEN", "test-secret"),
            ],
        );
        assert!(prepare(&call(checkout.path(), &env))
            .err()
            .unwrap()
            .to_string()
            .contains("required OpenAI"));
    }
}
