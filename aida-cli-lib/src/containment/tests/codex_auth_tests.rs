// trace:STORY-2593 | ai:codex
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::os::unix::fs::FileExt;

fn token(value: serde_json::Value) -> String {
    format!(
        "e30.{}.signature",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&value).unwrap())
    )
}
fn host_auth(home: &Path, exp: i64) -> serde_json::Value {
    let value = serde_json::json!({"auth_mode":"chatgpt", "OPENAI_API_KEY":"full-cache-sentinel",
        "tokens":{"access_token":token(serde_json::json!({"exp":exp,"synthetic_access_sentinel":"2593"})),
        "id_token":token(serde_json::json!({"exp":4102444800_i64,"email":"fixture@example.invalid","https://api.openai.com/auth":{"chatgpt_account_id":"account-sentinel","chatgpt_plan_type":"plus"}})),
        "account_id":"account-sentinel", "refresh_token":"host-refresh-sentinel"},
        "last_refresh":"2026-11-07T00:00:00Z"});
    let path = home.join("auth.json");
    std::fs::write(&path, value.to_string()).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    value
}
fn prepare_auth(home: &Path, ttl: i64) -> Result<codex_auth::Credential> {
    codex_auth::prepare(home, unsafe { libc::getuid() }, ttl, 1800)
}
fn error(home: &Path) -> String {
    match prepare_auth(home, 3600) {
        Ok(_) => panic!("unexpected credential admission"),
        Err(e) => format!("{e:#}"),
    }
}
// trace:BUG-2484 | ai:codex
fn npm_wrapper(root: &Path, layout: &str) -> (PathBuf, PathBuf) {
    let package = root.join("lib/node_modules/@openai/codex");
    let wrapper = package.join("bin/codex.js");
    std::fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
    let sentinel = root.join("wrapper-executed");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\ntouch '{}'\n", sentinel.display()),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (platform, target) = match std::env::consts::ARCH {
        "x86_64" => ("codex-linux-x64", "x86_64-unknown-linux-musl"),
        "aarch64" => ("codex-linux-arm64", "aarch64-unknown-linux-musl"),
        _ => panic!("unsupported test architecture"),
    };
    let vendor = match layout {
        "nested" => package.join("node_modules/@openai").join(platform),
        "hoisted" => package.parent().unwrap().join(platform),
        "bundled" => package.clone(),
        _ => panic!("unknown fixture layout"),
    };
    let native = vendor.join(format!("vendor/{target}/bin/codex"));
    std::fs::create_dir_all(native.parent().unwrap()).unwrap();
    std::fs::write(&native, b"synthetic native executable").unwrap();
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    let command = root.join("bin/codex");
    std::fs::create_dir_all(command.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(wrapper, &command).unwrap();
    (command, native)
}

#[test]
fn bug_2484_npm_layouts_resolve_without_execution_and_keep_pin() {
    use sha2::{Digest, Sha256};
    for layout in ["nested", "hoisted", "bundled"] {
        let root = tempfile::tempdir().unwrap();
        let (wrapper, native) = npm_wrapper(root.path(), layout);
        let env = BTreeMap::from([(
            "PATH".into(),
            root.path().join("bin").to_str().unwrap().into(),
        )]);
        let selected = resolve_program(&Command::new("codex"), &env).unwrap();
        let resolved = codex_auth::resolve_native_program(&selected).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&native).unwrap());
        assert_eq!(
            codex_auth::resolve_native_program(&native).unwrap(),
            resolved
        );
        let pin = format!("{:x}", Sha256::digest(std::fs::read(&native).unwrap()));
        codex_auth::require_program(&resolved, &pin).unwrap();
        assert!(codex_auth::require_program(&resolved, codex_auth::PROGRAM_SHA256).is_err());
        let diagnostic = crate::vendors::codex_binary_diagnostic(&wrapper);
        assert!(
            diagnostic.contains(resolved.to_str().unwrap()),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("re-probe this codex binary"));
        std::fs::write(&native, "different executable").unwrap();
        assert!(codex_auth::require_program(&resolved, &pin).is_err());
        std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(codex_auth::resolve_native_program(&wrapper).is_err());
        std::fs::remove_file(&native).unwrap();
        assert!(codex_auth::resolve_native_program(&wrapper)
            .unwrap_err()
            .to_string()
            .contains("native executable missing"));
        assert!(!root.path().join("wrapper-executed").exists());
    }
}

#[test]
fn story_2593_binary_pin_never_executes_host_code() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let program = root.path().join("codex");
    let sentinel = root.path().join("executed");
    let script = format!(
        "#!/bin/sh\ntouch '{}'\necho 'codex-cli 0.167.0'\n",
        sentinel.display()
    );
    std::fs::write(&program, &script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let error = codex_auth::require_program(&program, codex_auth::PROGRAM_SHA256).unwrap_err();
    assert!(error.to_string().contains("re-probe this codex binary"));
    let pin = format!("{:x}", Sha256::digest(script.as_bytes()));
    codex_auth::require_program(&program, &pin).unwrap();
    // trace:STORY-2593 | ai:codex — metadata alone cannot establish that
    // executable bytes still match the approved digest between launches.
    let before = std::fs::metadata(&program).unwrap();
    let mut changed = script.as_bytes().to_vec();
    *changed.last_mut().unwrap() = b' ';
    std::fs::write(&program, changed).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&program)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    let after = std::fs::metadata(&program).unwrap();
    assert_eq!(before.dev(), after.dev());
    assert_eq!(before.ino(), after.ino());
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert!(codex_auth::require_program(&program, &pin).is_err());
    std::fs::write(&program, &script).unwrap();
    codex_auth::require_program(&program, &pin).unwrap();
    std::fs::write(&program, "changed executable").unwrap();
    assert!(codex_auth::require_program(&program, &pin).is_err());
    assert!(!sentinel.exists());
    assert!(codex_auth::require_program(root.path(), &pin).is_err());
    let link = root.path().join("linked-codex");
    std::os::unix::fs::symlink(&program, &link).unwrap();
    assert!(codex_auth::require_program(&link, &pin).is_err());
}
#[test]
fn story_2593_reduced_sealed_leaf_and_lifetime() {
    let home = tempfile::tempdir().unwrap();
    let original = host_auth(home.path(), chrono::Utc::now().timestamp() + 7200);
    let before = std::fs::read(home.path().join("auth.json")).unwrap();
    let credential = prepare_auth(home.path(), 3600).unwrap();
    assert!(credential.deadline <= chrono::Utc::now().timestamp() + 3600);
    let mut bytes = vec![0; 65536];
    let n = credential.file.read_at(&mut bytes, 0).unwrap();
    let reduced: serde_json::Value = serde_json::from_slice(&bytes[..n]).unwrap();
    assert_eq!(reduced.as_object().unwrap().len(), 3);
    assert_eq!(reduced["tokens"].as_object().unwrap().len(), 4);
    assert_eq!(reduced["tokens"]["refresh_token"], "");
    assert_eq!(reduced["tokens"]["account_id"], "account-sentinel");
    assert_ne!(reduced["last_refresh"], original["last_refresh"]);
    assert_eq!(
        reduced["tokens"]["access_token"],
        original["tokens"]["access_token"]
    );
    assert_eq!(
        reduced["tokens"]["id_token"],
        original["tokens"]["id_token"]
    );
    let text = String::from_utf8(bytes[..n].into()).unwrap();
    assert!(!text.contains("host-refresh-sentinel") && !text.contains("full-cache-sentinel"));
    assert!(credential.file.write_at(b"x", 0).is_err());
    assert_eq!(
        before,
        std::fs::read(home.path().join("auth.json")).unwrap()
    );
    assert!(
        prepare_auth(home.path(), 7200).unwrap().deadline <= chrono::Utc::now().timestamp() + 6900
    );
    assert!(prepare_auth(home.path(), i64::MAX).is_err());
    for exp in [0, chrono::Utc::now().timestamp() + 1800] {
        host_auth(home.path(), exp);
        assert!(error(home.path()).contains("relaunch"));
    }
}
#[test]
fn story_2593_credential_identity_schema_and_redaction() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("auth.json");
    assert!(error(home.path()).contains("keyring"));
    host_auth(home.path(), chrono::Utc::now().timestamp() + 7200);
    assert!(codex_auth::prepare(
        home.path(),
        unsafe { libc::getuid() }.wrapping_add(1),
        3600,
        1800
    )
    .is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(error(home.path()).contains("permissions"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let alias = home.path().join("alias");
    std::fs::hard_link(&path, &alias).unwrap();
    assert!(error(home.path()).contains("identity"));
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&alias, &path).unwrap();
    assert!(error(home.path()).contains("unavailable"));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(error(home.path()).contains("identity"));
    std::fs::remove_dir(&path).unwrap();
    let valid = host_auth(home.path(), chrono::Utc::now().timestamp() + 7200);
    for value in [
        serde_json::json!({}),
        serde_json::json!({"auth_mode":"keyring"}),
        serde_json::json!({"auth_mode":"chatgpt", "tokens":{"access_token":"secret-sentinel"}}),
    ] {
        std::fs::write(&path, value.to_string()).unwrap();
        assert!(!error(home.path()).contains("secret-sentinel"));
    }
    for bad in ["not-json-secret-sentinel".to_string(), "x".repeat(65537)] {
        std::fs::write(&path, bad).unwrap();
        assert!(!error(home.path()).contains("secret-sentinel"));
    }
    for access in [
        "secret-sentinel".into(),
        token(serde_json::json!({})),
        token(serde_json::json!({"exp":"secret-sentinel"})),
    ] {
        let mut invalid = valid.clone();
        invalid["tokens"]["access_token"] = access.into();
        std::fs::write(&path, invalid.to_string()).unwrap();
        assert!(!error(home.path()).contains("secret-sentinel"));
    }
    let mut invalid = valid;
    invalid["tokens"]["account_id"] = "different-account".into();
    std::fs::write(&path, invalid.to_string()).unwrap();
    assert!(error(home.path()).contains("routing mismatch"));
}

/// Ordinary failures retain their status; expiry and OAuth denial name relaunch.
// trace:STORY-2593 | ai:codex
#[test]
fn story_2593_vendor_exit_preserves_status_before_deadline() {
    use std::os::unix::process::ExitStatusExt;
    let mut run = ContainedChild {
        child: Command::new("/bin/true").spawn().unwrap(),
        cancellation: None,
        receipt: None,
        acceptance: None,
        credentials: None,
        chatgpt_deadline: Some(chrono::Utc::now().timestamp() + 3600),
        oauth_denial: {
            let file = tempfile::tempfile().unwrap();
            file.write_at(b"0", 0).unwrap();
            file
        },
        mutation: None,
        _state: tempfile::tempdir().unwrap(),
    };
    let success = std::process::ExitStatus::from_raw(0);
    let statuses = [
        std::process::ExitStatus::from_raw(1 << 8),
        std::process::ExitStatus::from_raw(31 << 8),
        std::process::ExitStatus::from_raw(libc::SIGTERM),
    ];
    for status in statuses {
        assert_eq!(run.vendor_exit(status).unwrap(), status);
    }
    assert_eq!(run.vendor_exit(success).unwrap(), success);
    run.oauth_denial.write_at(b"1", 0).unwrap();
    for status in statuses {
        assert_eq!(
            run.vendor_exit(status).unwrap_err().to_string(),
            codex_auth::RELAUNCH
        );
    }
    assert_eq!(run.vendor_exit(success).unwrap(), success);
    run.oauth_denial.write_at(b"0", 0).unwrap();
    run.chatgpt_deadline = Some(chrono::Utc::now().timestamp());
    for status in statuses {
        assert_eq!(
            run.vendor_exit(status).unwrap_err().to_string(),
            codex_auth::RELAUNCH
        );
    }
    assert_eq!(run.vendor_exit(success).unwrap(), success);
    run.chatgpt_deadline = None;
    for status in statuses {
        assert_eq!(run.vendor_exit(status).unwrap(), status);
    }
}

/// Real common wrapper: terminal reads only the reduced leaf, cannot modify
/// it, cannot recover host credentials through the masked relocation, and
/// cannot connect to the OAuth token endpoint even when policy listed it.
#[test]
fn story_2593_live_credential_and_refresh_sentinels() {
    if !live_available() {
        return;
    }
    let host = tempfile::tempdir().unwrap();
    let original = host_auth(host.path(), chrono::Utc::now().timestamp() + 7200);
    let before = std::fs::read(host.path().join("auth.json")).unwrap();
    let script = format!(
        r#"
import os,json,socket
from pathlib import Path
p=Path('private-codex/auth.json')
a=json.loads(p.read_text())
assert a['tokens']['refresh_token']==''
assert set(a['tokens'])=={{'id_token','access_token','refresh_token','account_id'}}
assert a['tokens']['account_id']=='account-sentinel'
mount=next(line for line in Path('/proc/self/mountinfo').read_text().splitlines() if line.split()[4]==str(p.resolve()))
assert ' - tmpfs ' in mount and 'ro' in mount.split()[5].split(',')
assert not Path({host:?},'auth.json').exists()
try:
    p.write_text('changed');raise AssertionError('credential writable')
except OSError: pass
s=socket.socket();s.settimeout(3);s.connect(('127.0.0.1',int(os.environ['HTTP_PROXY'].rsplit(':',1)[1])))
s.sendall(b'CONNECT auth.openai.com:443 HTTP/1.1\r\nHost: auth.openai.com:443\r\n\r\n')
assert b'200' not in s.recv(4096)
print('credential and refresh sentinels passed')
raise SystemExit(1)
"#,
        host = host.path().to_str().unwrap()
    );
    let mut plan = fixture(&script, "print('seat_grant_valid=true expected_seat=true')");
    let private = plan._state.path().join("private-codex");
    std::fs::create_dir(&private).unwrap();
    let credential = prepare_auth(host.path(), 3600).unwrap();
    let deadline = codex_auth::bind(&mut plan.profile, &private, credential).unwrap();
    let empty = plan._state.path().join("empty-mask");
    std::fs::create_dir(&empty).unwrap();
    plan.profile.add(host.path(), false).unwrap(); // readable positive control before masking
    plan.profile.mounts.push(Mount {
        data: false,
        file: File::open(empty).unwrap(),
        path: host.path().into(),
        writable: false,
    });
    let mut allowed = vec!["auth.openai.com".into(), "chatgpt.com".into()];
    codex_auth::exclude_oauth_hosts(&mut allowed);
    let args: Vec<_> = plan.command.get_args().collect();
    let mut cfg: serde_json::Value = serde_json::from_str(args[5].to_str().unwrap()).unwrap();
    cfg["allowed"] = serde_json::json!(allowed);
    cfg["chatgpt_deadline"] = deadline.into();
    cfg["oauth_hosts"] = serde_json::json!(codex_auth::OAUTH_HOSTS);
    cfg["bwrap"] = serde_json::json!(plan.profile.args(plan._state.path()));
    let env = plan
        .command
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.into(), v?.to_str()?.into())))
        .collect();
    let root = plan._state.path().to_path_buf();
    let mut plan = PreparedLaunch::from_config(
        plan.profile,
        plan._state,
        "synthetic-sha".into(),
        cfg,
        env,
        &root,
    )
    .unwrap();
    plan.chatgpt_deadline = Some(deadline);
    let mut output = tempfile::tempfile().unwrap();
    plan.command.stderr(output.try_clone().unwrap());
    let mut run = match plan.spawn(output.try_clone().unwrap().into()) {
        Ok(run) => run,
        Err(error) => {
            use std::io::{Seek, SeekFrom};
            output.seek(SeekFrom::Start(0)).unwrap();
            let mut diagnostic = String::new();
            output.read_to_string(&mut diagnostic).unwrap();
            panic!("credential fixture failed: {error:#}: {diagnostic}");
        }
    };
    run.release().unwrap();
    let failed = run.child.wait().unwrap();
    assert_eq!(failed.code(), Some(1));
    assert_eq!(
        run.vendor_exit(failed).unwrap_err().to_string(),
        codex_auth::RELAUNCH
    );
    use std::io::{Seek, SeekFrom};
    output.seek(SeekFrom::Start(0)).unwrap();
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();
    assert!(text.contains("credential and refresh sentinels passed"));
    assert!(!text.contains("host-refresh-sentinel") && !text.contains("full-cache-sentinel"));
    assert!(!text.contains(original["tokens"]["access_token"].as_str().unwrap()));
    assert_eq!(
        before,
        std::fs::read(host.path().join("auth.json")).unwrap()
    );
    assert_eq!(run.chatgpt_deadline, Some(deadline));
    assert_eq!(
        run.vendor_exit(failed).unwrap_err().to_string(),
        codex_auth::RELAUNCH
    );
    run.chatgpt_deadline = Some(chrono::Utc::now().timestamp() - 1);
    assert_eq!(
        run.vendor_exit(failed).unwrap_err().to_string(),
        codex_auth::RELAUNCH
    );
}

#[test]
fn story_2593_oauth_policy_denies_before_resolution() {
    let oauth_hosts = codex_auth::OAUTH_HOSTS;
    let mut allowed: Vec<String> = oauth_hosts.iter().map(|h| (*h).into()).collect();
    allowed.push("chatgpt.com".into());
    codex_auth::exclude_oauth_hosts(&mut allowed);
    assert_eq!(allowed, vec!["chatgpt.com"]);
    let script = format!(
        r#"{COMMON}
{HOST}
a,b=socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)
request=dict(version=1,method='CONNECT',host='auth.openai.com',port=443,
             host_header='auth.openai.com:443',protocol='tcp')
resolve=lambda *_:[(socket.AF_INET,socket.SOCK_STREAM,socket.IPPROTO_TCP,'',('93.184.216.34',443))]
assert destination(request,{{('auth.openai.com',443)}},resolve)[-1]==('93.184.216.34',443)
try:
    destination(request,{{(h,443) for h in {allowed:?}}},lambda *_: (_ for _ in ()).throw(AssertionError('DNS reached')))
    raise AssertionError('OAuth destination admitted')
except RuntimeError as error:
    assert str(error)=='proxy destination refused'
request=json.dumps(request).encode()
proxy_request(request,[a.detach()],{{(h,443) for h in {allowed:?}}},None)
assert b.recv(100)==b'denied-v1'
# All excluded OAuth hosts record denial before replying; other refusals and
# launches without the ChatGPT channel do not produce refresh evidence.
fd=os.memfd_create('oauth-denial-test',os.MFD_CLOEXEC)
oauth_hosts={oauth_hosts:?}
for host,expected in [(h,b'1') for h in oauth_hosts]+[('other.example',b'0')]:
    os.pwrite(fd,b'0',0)
    request=dict(version=1,method='CONNECT',host=host,port=443,
                 host_header=host+':443',protocol='tcp')
    a,b=socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)
    proxy_request(json.dumps(request).encode(),[a.detach()],set(),None,fd,oauth_hosts)
    assert b.recv(100)==b'denied-v1'
    assert os.pread(fd,1,0)==expected
    b.close()
os.close(fd)
"#
    );
    assert!(Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-c", &script])
        .status()
        .unwrap()
        .success());
}

#[test]
fn story_2593_live_host_deadline_stops_lane() {
    if !live_available() {
        return;
    }
    let plan = fixture(
        "import time;time.sleep(30)",
        "print('seat_grant_valid=true expected_seat=true')",
    );
    let args: Vec<_> = plan.command.get_args().collect();
    let mut cfg: serde_json::Value = serde_json::from_str(args[5].to_str().unwrap()).unwrap();
    cfg["chatgpt_deadline"] = (chrono::Utc::now().timestamp() + 3).into();
    let env = plan
        .command
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.into(), v?.to_str()?.into())))
        .collect();
    let root = plan._state.path().to_path_buf();
    let plan = PreparedLaunch::from_config(
        plan.profile,
        plan._state,
        "synthetic-sha".into(),
        cfg,
        env,
        &root,
    )
    .unwrap();
    let mut output = tempfile::tempfile().unwrap();
    // spawn() deliberately inherits stderr; use the explicit IO seam to
    // capture the host's expiry diagnostic as well as the exit status.
    let mut run = plan
        .spawn_io(
            Stdio::null(),
            Stdio::null(),
            output.try_clone().unwrap().into(),
        )
        .unwrap();
    run.release().unwrap();
    let end = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = run.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < end,
            "host credential deadline did not stop lane"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    use std::io::{Seek, SeekFrom};
    output.seek(SeekFrom::Start(0)).unwrap();
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();
    assert!(text.contains("relaunch"), "{text}");
}

#[test]
fn story_2593_bind_keeps_secrets_off_disk_and_out_of_command() {
    let host = tempfile::tempdir().unwrap();
    let original = host_auth(host.path(), chrono::Utc::now().timestamp() + 7200);
    let private = tempfile::tempdir().unwrap();
    let mut profile = WriteProfile::new();
    profile.add(private.path(), true).unwrap();
    let credential = prepare_auth(host.path(), 3600).unwrap();
    codex_auth::bind(&mut profile, private.path(), credential).unwrap();
    let leaf = profile
        .mounts
        .iter()
        .find(|m| m.path == private.path().join("auth.json"))
        .unwrap();
    assert!(!leaf.writable);
    assert!(leaf.data);
    assert_eq!(std::fs::read(&leaf.path).unwrap(), b"");
    let config = std::fs::read_to_string(private.path().join("config.toml")).unwrap();
    assert!(config.contains("cli_auth_credentials_store = \"file\""));
    let diagnostic = format!("{:?}{}", profile.args(private.path()), config);
    for secret in [
        original["tokens"]["access_token"].as_str().unwrap(),
        "host-refresh-sentinel",
        "full-cache-sentinel",
    ] {
        assert!(!diagnostic.contains(secret));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn story_2593_production_prepare_uses_private_chatgpt_leaf() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !Path::new("/usr/bin/bwrap").exists() {
        skip_under(live_required(), "prepare requires bwrap");
        return;
    }
    if let Err(error) = host_prerequisites() {
        skip_under(live_required(), &format!("{error:#}"));
        return;
    }
    let home = crate::home_dir().unwrap();
    let root = tempfile::tempdir().unwrap();
    trusted_policy(root.path(), "codex = \"aida\"");
    for path in crate::contained_boundary::contained_store_write_paths(root.path()) {
        std::fs::create_dir_all(path).unwrap();
    }
    let relocated = home.join("relocated-codex");
    for dir in [home.join(".codex"), relocated.clone()] {
        std::fs::create_dir_all(&dir).unwrap();
    }
    let original = host_auth(&relocated, chrono::Utc::now().timestamp() + 7200);
    std::fs::write(home.join(".codex/host-sentinel"), "default-secret").unwrap();
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let (wrapper, program) = npm_wrapper(&home, "nested");
    let sentinel = home.join("host-vendor-executed");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\ntouch '{}'\necho 'codex-cli 0.167.0'\n",
            sentinel.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _env = crate::test_env::EnvVarsGuard::set(&[("CODEX_HOME", relocated.to_str().unwrap())]);
    let mut child = Command::new(&wrapper);
    child
        .args(["exec", "synthetic"])
        .env("AIDA_HEADLESS", "1")
        .env("AIDA_SESSION_GRANT", "")
        .env("AIDA_SESSION_ROLE", "companion")
        .env("AIDA_ROLE_INSTANCE", "companion")
        .env("OPENAI_API_KEY", "alternate-credential-sentinel");
    // Only this fixture supplies a synthetic binary pin. Production entry
    // points always use the recorded compatibility-probe digest.
    use sha2::{Digest, Sha256};
    let pin = format!("{:x}", Sha256::digest(std::fs::read(&program).unwrap()));
    let plan = PreparedLaunch::prepare_with_io(
        &mut child,
        root.path(),
        None,
        unsafe { libc::getuid() },
        LaunchIo::Headless,
        &pin,
        None,
    )
    .unwrap();
    assert!(plan.chatgpt_deadline.is_some());
    assert!(
        !sentinel.exists(),
        "prepare executed vendor code on the host"
    );
    let env: BTreeMap<_, _> = plan
        .command
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
        .collect();
    assert!(!env.contains_key("OPENAI_API_KEY"));
    let private = Path::new(env["CODEX_HOME"]);
    assert!(private.starts_with(plan._state.path()));
    assert!(plan
        .profile
        .mounts
        .iter()
        .any(|m| m.path == private.join("auth.json") && !m.writable));
    for path in [home.join(".codex"), relocated.clone()] {
        let mount = plan.profile.mounts.iter().find(|m| m.path == path).unwrap();
        assert!(!mount.writable);
        assert!(
            std::fs::read_dir(format!("/proc/self/fd/{}", mount.file.as_raw_fd()))
                .unwrap()
                .next()
                .is_none()
        );
    }
    let args: Vec<_> = plan.command.get_args().collect();
    let cfg: serde_json::Value = serde_json::from_str(args[5].to_str().unwrap()).unwrap();
    // trace:BUG-2484 | ai:codex
    assert_eq!(
        cfg["argv"][0],
        std::fs::canonicalize(&program).unwrap().to_str().unwrap()
    );
    assert!(!home.join("wrapper-executed").exists());
    assert_eq!(cfg["chatgpt_deadline"].as_i64(), plan.chatgpt_deadline);
    assert_eq!(
        cfg["oauth_hosts"],
        serde_json::json!(codex_auth::OAUTH_HOSTS)
    );
    assert!(plan.chatgpt_deadline.unwrap() > chrono::Utc::now().timestamp());
    let diagnostic = format!("{:?}", plan.command);
    for secret in [
        original["tokens"]["access_token"].as_str().unwrap(),
        "host-refresh-sentinel",
        "alternate-credential-sentinel",
    ] {
        assert!(!diagnostic.contains(secret));
    }
    drop(plan);
    // trace:BUG-2486 | ai:codex — production preparation persists the cap and
    // refuses a below-floor token before changing the delegated grant.
    use crate::gate::seat_authority as authority;
    let parent_id = authority::test_support::mint_grant_for(
        root.path(),
        "credential-fixture",
        "advisor",
        &["reviewer"],
    );
    let parent = authority::read_grant(&parent_id).unwrap();
    let mut delegated = parent.clone();
    delegated.id = uuid::Uuid::new_v4().to_string();
    delegated.parent_grant_id = Some(parent_id.clone());
    let path = authority::grant_dir()
        .unwrap()
        .join(format!("{}.json", delegated.id));
    std::fs::write(&path, serde_json::to_vec(&delegated).unwrap()).unwrap();
    child.env("AIDA_SESSION_GRANT", &delegated.id);
    let exp = codex_auth::token_expiry(&relocated, unsafe { libc::getuid() }).unwrap();
    let capped = PreparedLaunch::prepare_with_io(
        &mut child,
        root.path(),
        None,
        unsafe { libc::getuid() },
        LaunchIo::Headless,
        &pin,
        None,
    )
    .unwrap();
    assert_eq!(capped.chatgpt_deadline, Some(exp - 300));
    assert_eq!(
        authority::read_grant(&delegated.id)
            .unwrap()
            .expires_at
            .timestamp(),
        exp - 300
    );
    assert_eq!(
        authority::read_grant(&parent_id).unwrap().expires_at,
        parent.expires_at
    );
    drop(capped);
    let before = std::fs::read(&path).unwrap();
    host_auth(&relocated, chrono::Utc::now().timestamp() + 1900);
    let refused = PreparedLaunch::prepare_with_io(
        &mut child,
        root.path(),
        None,
        unsafe { libc::getuid() },
        LaunchIo::Headless,
        &pin,
        None,
    );
    assert!(match refused {
        Ok(_) => false,
        Err(e) => e.to_string().contains("codex login"),
    });
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::write(&program, "#!/bin/sh\necho 'codex-cli 0.166.1'\n").unwrap();
    let result = PreparedLaunch::prepare(&mut child, root.path(), None);
    assert!(match result {
        Ok(_) => false,
        Err(e) => format!("{e:#}").contains("re-probe this codex binary"),
    });
}

#[test]
fn story_2593_installed_codex_exact_leaf_probe() {
    if !installed_codex_required() {
        eprintln!("SKIP: exact installed-Codex credential probe requires AIDA_REQUIRE_CODEX_INSTALLED_LIVE=1");
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    let env = BTreeMap::from([("PATH".into(), environment.var("PATH").unwrap().into())]);
    let program = resolve_program(&Command::new("codex"), &env).unwrap();
    let program = codex_auth::resolve_native_program(&program).unwrap();
    let host = tempfile::tempdir().unwrap();
    host_auth(host.path(), 4102444800);
    let credential = prepare_auth(host.path(), 3600).unwrap();
    let fd = credential.file.as_raw_fd();
    let mut probe = Command::new("/usr/bin/python3");
    probe
        .env_clear()
        .args(["-I", "-S", "-c", include_str!("codex_auth_probe.py")])
        .arg(program)
        .arg(fd.to_string());
    unsafe {
        probe.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    assert!(probe.status().unwrap().success());
}

#[test]
#[ignore = "watchdog child only"]
fn story_2593_fifo_reader_child() {
    let home = tempfile::tempdir().unwrap();
    let name = std::ffi::CString::new(home.path().join("auth.json").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(error(home.path()).contains("identity"));
}

#[test]
fn story_2593_fifo_refusal_has_watchdog() {
    let mut child = Command::new(crate::aida_bin::current_executable_path().unwrap())
        .args([
            "--exact",
            "launch::contained::tests::codex_auth_tests::story_2593_fifo_reader_child",
            "--ignored",
            "--nocapture",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("FIFO credential open blocked");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// trace:BUG-2486 | ai:codex
#[test]
fn bug_2486_capped_floor_and_ample_lifetimes() {
    let now = 1_800_000_000;
    assert_eq!(
        codex_auth::grant_deadline(now, now + 10 * 3600, 86400, 1800).unwrap(),
        now + 10 * 3600 - 300
    );
    assert_eq!(
        codex_auth::grant_deadline(now, now + 90000, 86400, 1800).unwrap(),
        now + 86400
    );
    assert_eq!(
        codex_auth::grant_deadline(now, now + 2100, 86400, 1800).unwrap(),
        now + 1800
    );
    for exp in [0, now - 1, now + 2099] {
        let error = codex_auth::grant_deadline(now, exp, 86400, 1800)
            .unwrap_err()
            .to_string();
        assert!(error.contains(&exp.to_string()) && error.contains("codex login"));
    }
    assert!(codex_auth::grant_deadline(now, now + 4000, 86400, 4000).is_err());
    assert!(codex_auth::grant_deadline(now, now + 4000, 86400, 0).is_err());
    assert_eq!(
        codex_auth::grant_deadline(now, now + 7200, 0, 1800).unwrap(),
        now + 3600
    );
    // A short inherited grant is allowed when the token does not shorten it,
    // including equality at the token's safe deadline.
    for exp in [now + 86400, now + 900] {
        assert_eq!(
            codex_auth::grant_deadline(now, exp, 600, 1800).unwrap(),
            now + 600
        );
    }
    let home = tempfile::tempdir().unwrap();
    let exp = chrono::Utc::now().timestamp() + 36000;
    host_auth(home.path(), exp);
    assert_eq!(
        codex_auth::token_expiry(home.path(), unsafe { libc::getuid() }).unwrap(),
        exp
    );
    assert_eq!(
        prepare_auth(home.path(), 86400).unwrap().deadline,
        exp - 300
    );
}

// trace:BUG-2486 | ai:codex
#[test]
fn bug_2486_trusted_floor_policy_and_launch_diagnostic() {
    let default: toml::Value = toml::from_str("").unwrap();
    assert_eq!(codex_auth::minimum_grant(&default).unwrap(), 1800);
    let policy: toml::Value = toml::from_str("[contained]\ncodex_min_grant_secs = 600").unwrap();
    let floor = codex_auth::minimum_grant(&policy).unwrap();
    assert_eq!(floor, 600);
    let home = tempfile::tempdir().unwrap();
    let exp = chrono::Utc::now().timestamp() + 1200;
    host_auth(home.path(), exp);
    assert!(prepare_auth(home.path(), 86400).is_err());
    let auth = codex_auth::prepare(home.path(), unsafe { libc::getuid() }, 86400, floor).unwrap();
    assert_eq!(auth.deadline, exp - 300);
    let now = chrono::Utc::now().timestamp();
    let (effective, diagnostic) = auth.launch_lifetime(86400, now);
    assert!(effective > 600 && effective <= 900);
    assert_eq!(effective, auth.deadline - now);
    assert_eq!(diagnostic,
        format!("contained Codex ChatGPT grant: requested 86400s, effective {effective}s, deadline {} (Unix seconds), token expiry {exp} (300s margin)", exp - 300));
    // Exercise the same argument computation PreparedLaunch uses when the token
    // is ample: the diagnostic deadline must be the grant's, not the token cap.
    let exp = now + 90000;
    host_auth(home.path(), exp);
    let auth = codex_auth::prepare(home.path(), unsafe { libc::getuid() }, 3600, floor).unwrap();
    let (effective, diagnostic) = auth.launch_lifetime(3600, now);
    assert_eq!(effective, auth.deadline - now);
    assert!(auth.deadline < exp - codex_auth::MARGIN);
    assert_eq!(diagnostic,
        format!("contained Codex ChatGPT grant: requested 3600s, effective {effective}s, deadline {} (Unix seconds), token expiry {exp} (300s margin)", auth.deadline));
    for value in ["0", "-1", "1.5", "\"600\"", "true"] {
        let policy: toml::Value =
            toml::from_str(&format!("[contained]\ncodex_min_grant_secs = {value}")).unwrap();
        assert_eq!(
            codex_auth::minimum_grant(&policy).unwrap_err().to_string(),
            crate::vendors::codex_auth_hints::MIN_GRANT_INVALID
        );
    }
}
