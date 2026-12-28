//! The PostgreSQL backend is gone. A `postgres://` address (by `--file`, as a
//! `db` target path or in the project registry) and `db migrate --from/--to
//! postgres` get one error, printed once, that names v0.17.0, exits non-zero,
//! creates nothing, and never repeats the address or the password in it. For
//! `--file`, a `db` target path and `--from/--to` it comes before the JSON and
//! role gates; a registry entry is resolved later, so a JSON request for a
//! command with no JSON projection gets that refusal first. The YAML and
//! SQLite migration that stays keeps every record.
// trace:TASK-4420 | ai:claude

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const SECRET: &str = "s3cretPW";
const ADDRESSES: [&str; 2] = [
    "postgres://alice:s3cretPW@db.example:5432/aida",
    "POSTGRESQL://alice:s3cretPW@db.example/aida",
];

struct Fixture {
    temp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("home")).unwrap();
        Self { temp }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Runs the binary with `args`, plus `extra` variables set after the
    /// defaults.
    fn run_with(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aida"));
        // No inherited AIDA_, GIT_ or registry variable reaches the run.
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(self.root())
            .args(args)
            .env("HOME", self.root().join("home"))
            .env("XDG_CONFIG_HOME", self.root().join("home/config"))
            .env("XDG_CACHE_HOME", self.root().join("home/cache"))
            .env("AIDA_SESSION_ROLE", "guest")
            .env("AIDA_TELEMETRY", "1")
            .envs(extra.iter().copied())
            .output()
            .unwrap()
    }

    /// Every path under the fixture except the isolated home, whose
    /// telemetry and config are checked separately.
    fn tree(&self) -> BTreeSet<PathBuf> {
        fn walk(dir: &Path, root: &Path, out: &mut BTreeSet<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                if rel == Path::new("home") {
                    continue;
                }
                if path.is_dir() {
                    walk(&path, root, out);
                }
                out.insert(rel);
            }
        }
        let mut out = BTreeSet::new();
        walk(self.root(), self.root(), &mut out);
        out
    }

    /// Everything written under the isolated home, as text, except the
    /// registry file a test writes there itself.
    fn home_text(&self) -> String {
        fn walk(dir: &Path, out: &mut String) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.file_name().is_some_and(|n| n == ".aida.config") {
                    continue;
                }
                if path.is_dir() {
                    walk(&path, out);
                } else if let Ok(bytes) = fs::read(&path) {
                    out.push_str(&path.to_string_lossy());
                    out.push('\n');
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
        }
        let mut out = String::new();
        walk(&self.root().join("home"), &mut out);
        out
    }
}

fn assert_refused(fx: &Fixture, args: &[&str]) {
    assert_refused_with(fx, args, &[]);
}

fn assert_refused_with(fx: &Fixture, args: &[&str], extra: &[(&str, &str)]) {
    let before = fx.tree();
    let out = fx.run_with(args, extra);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let both = format!("{stdout}{stderr}");
    assert!(!out.status.success(), "{args:?} must fail:\n{both}");
    assert!(
        both.contains("PostgreSQL support was removed") && both.contains("v0.17.0"),
        "{args:?} must name the removal and v0.17.0:\n{both}"
    );
    assert_eq!(
        both.matches("PostgreSQL support was removed").count(),
        1,
        "{args:?} must print the message once:\n{both}"
    );
    for leak in [SECRET, "alice", "db.example"] {
        assert!(!both.contains(leak), "{args:?} printed `{leak}`:\n{both}");
    }
    assert_eq!(fx.tree(), before, "{args:?} created or removed a path");
    let home = fx.home_text();
    for leak in [SECRET, "alice", "db.example"] {
        assert!(!home.contains(leak), "{args:?} recorded `{leak}`:\n{home}");
    }
}

#[test]
fn a_postgres_address_with_file_is_refused_by_every_command() {
    let fx = Fixture::new();
    for address in ADDRESSES {
        let attached = format!("--file={address}");
        for args in [
            vec!["--file", address, "list"],
            vec!["--file", address, "add", "--title", "x", "--type", "task"],
            vec!["--file", address, "db", "info"],
            vec!["--file", address, "db", "export-git", "--output", "out"],
            vec![
                "--file", address, "db", "migrate", "--from", "postgres", "--to", "yaml",
            ],
            vec!["--format", "json", "--file", address, "list"],
            vec![attached.as_str(), "list"],
        ] {
            assert_refused(&fx, &args);
        }
    }
}

#[test]
fn db_migrate_refuses_postgres_as_either_side() {
    let fx = Fixture::new();
    fs::write(fx.root().join("requirements.yaml"), "requirements: []\n").unwrap();
    for (from, to) in [
        ("yaml", "postgres"),
        ("yaml", "postgresql"),
        ("yaml", "pg"),
        ("pg", "yaml"),
        ("yaml", "sqlite"),
        ("yaml", "yaml"),
    ] {
        assert_refused(
            &fx,
            &[
                "--file",
                "requirements.yaml",
                "db",
                "migrate",
                "--from",
                from,
                "--to",
                to,
                "--output",
                ADDRESSES[0],
            ],
        );
    }
    // An address as the TARGET of an export is refused before anything is
    // printed or created.
    for address in ADDRESSES {
        assert_refused(
            &fx,
            &[
                "--file",
                "requirements.yaml",
                "db",
                "export-git",
                "--output",
                address,
            ],
        );
    }
}

/// A registry entry that names an old PostgreSQL store, reached with
/// `-p <project>`, gets the same refusal.
#[test]
fn a_registry_project_with_a_postgres_address_is_refused() {
    let fx = Fixture::new();
    fs::write(
        fx.root().join("home/.aida.config"),
        format!(
            "projects:\n  pg:\n    path: {}\n    description: old\n",
            ADDRESSES[0]
        ),
    )
    .unwrap();
    assert_refused(&fx, &["-p", "pg", "list"]);
    assert_refused(&fx, &["-p", "pg", "db", "info"]);
}

/// Each spelling on either side is refused with ordinary local paths and no
/// `--output`: only the format check stands between these and the guest
/// role's own refusal, so switching that check off turns this red.
#[test]
fn each_postgres_alias_is_refused_on_either_side_with_local_paths() {
    let fx = Fixture::new();
    fs::write(fx.root().join("requirements.yaml"), "requirements: []\n").unwrap();
    for alias in ["postgres", "postgresql", "pg", "PG"] {
        for (from, to) in [("yaml", alias), (alias, "yaml"), ("sqlite", alias)] {
            assert_refused(
                &fx,
                &[
                    "--file",
                    "requirements.yaml",
                    "db",
                    "migrate",
                    "--from",
                    from,
                    "--to",
                    to,
                ],
            );
        }
    }
}

/// A JSON request does not hide the removal behind "has no JSON
/// projection": the PostgreSQL check answers first, by flag and by
/// environment.
#[test]
fn a_json_request_still_gets_the_removal_message() {
    let fx = Fixture::new();
    fs::write(fx.root().join("requirements.yaml"), "requirements: []\n").unwrap();
    let migrate = [
        "--file",
        "requirements.yaml",
        "db",
        "migrate",
        "--from",
        "yaml",
        "--to",
        "pg",
    ];
    let mut flagged = vec!["--format", "json"];
    flagged.extend(migrate);
    assert_refused(&fx, &flagged);
    assert_refused_with(&fx, &migrate, &[("AIDA_OUTPUT_FORMAT", "json")]);
    assert_refused_with(
        &fx,
        &["--file", ADDRESSES[0], "db", "info"],
        &[("AIDA_OUTPUT_FORMAT", "json")],
    );
}

/// The YAML and SQLite migration that stays works through the command, both
/// ways, and keeps every record.
#[test]
fn yaml_to_sqlite_and_back_keeps_every_record() {
    use aida_core::{DatabaseBackend, Requirement, RequirementsStore, SqliteBackend, YamlBackend};
    let fx = Fixture::new();
    let mut store = RequirementsStore::new();
    store.name = "Round trip".to_string();
    for i in 1..=3 {
        store.requirements.push(Requirement::new(
            format!("Round trip spec {i}"),
            format!("Body of spec {i}."),
        ));
    }
    YamlBackend::new(fx.root().join("seed.yaml"))
        .save(&store)
        .unwrap();
    let writer = [("AIDA_SESSION_ROLE", "advisor")];
    for args in [
        [
            "--file",
            "seed.yaml",
            "db",
            "migrate",
            "--from",
            "yaml",
            "--to",
            "sqlite",
            "--output",
            "mid.db",
        ],
        [
            "--file",
            "mid.db",
            "db",
            "migrate",
            "--from",
            "sqlite",
            "--to",
            "yaml",
            "--output",
            "back.yaml",
        ],
    ] {
        let out = fx.run_with(&args, &writer);
        assert!(
            out.status.success(),
            "{args:?}:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let key = |s: RequirementsStore| {
        let mut rows: Vec<_> = s
            .requirements
            .into_iter()
            .map(|r| (r.id, r.title, r.description))
            .collect();
        rows.sort();
        rows
    };
    let want = key(store);
    assert_eq!(want.len(), 3);
    let mid = SqliteBackend::new(fx.root().join("mid.db"))
        .unwrap()
        .load()
        .unwrap();
    let back = YamlBackend::new(fx.root().join("back.yaml"))
        .load()
        .unwrap();
    assert_eq!(key(mid), want);
    assert_eq!(key(back), want);
}
