//! Slice-A contract: closed input, typed capability/policy, real fixed lane.
// trace:TASK-2705 | ai:codex
use super::*;

#[test]
fn bug_3005_namespace_teardown() {
    use std::{io::Error, time::Duration};
    let owned = Path::new("pid:[1]");
    let limit = Duration::from_millis(50);
    let mut answers = [libc::EACCES, libc::ESRCH, libc::ENOENT].into_iter();
    let read = || Err(Error::from_raw_os_error(answers.next().unwrap()));
    supervisor::namespace_gone(read, owned, limit).unwrap();

    for code in [libc::EACCES, libc::ESRCH, libc::EPERM, libc::EIO] {
        let mut reads = 0;
        let read = || {
            reads += 1;
            Err(Error::from_raw_os_error(code))
        };
        let error = supervisor::namespace_gone(read, owned, limit).unwrap_err();
        assert_eq!(error.to_string(), "verify owned namespace teardown");
        assert!(format!("{error:#}").contains(&Error::from_raw_os_error(code).to_string()));
        if matches!(code, libc::EPERM | libc::EIO) {
            assert_eq!(reads, 1);
        } else {
            assert!(reads > 1);
        }
    }
    let error = supervisor::namespace_gone(|| Ok(owned.into()), owned, limit).unwrap_err();
    assert_eq!(error.to_string(), "namespace init survived owned teardown");
    supervisor::namespace_gone(|| Ok("pid:[2]".into()), owned, limit).unwrap();
}
/// Deliberately no skip/optional-live branch: this slice's regression requires
/// the real kernel path. Unsupported userns/seccomp/Landlock hosts must refuse,
/// and cannot produce successful acceptance evidence.
// trace:TASK-2706 | ai:codex
#[test]
fn task_2706_egress_ipc_live() {
    let checks = supervisor::run_egress_probe("normal").expect("required-live slice-B tracer");
    for name in [
        "allowed_fixture_via_typed_proxy",
        "private_pathname_ipc_allowed",
        "direct_tcp_denied",
        "direct_ipv6_denied",
        "udp_dns_quic_denied",
        "unix_sendto_denied",
        "unix_dgram_socketpair_denied",
        "io_uring_denied",
        "x32_socket_bypass_denied",
        "host_dbus_denied",
        "host_ssh_agent_denied",
        "host_codex_daemon_denied",
        "host_abstract_socket_denied",
        "host_socket_rename_into_runtime_denied",
        "host_socket_link_into_runtime_denied",
        "private_endpoint_symlink_denied",
        "mutable_sockaddr_and_rename_races_confined",
        "target_fd_swap_confined",
        "host_port_protocol_bypass_denied",
        "tunnel_reconnect_denied",
        "proxy_policy_negative_controls",
        "ambient_proxy_scrubbed",
        "inherited_host_socket_absent",
        "egress_namespace_init_reaped",
    ] {
        assert!(
            checks.iter().any(|c| c == name),
            "missing {name}: {checks:?}"
        );
    }
    for fault in [
        "proxy_before",
        "proxy_after",
        "broker_before",
        "broker_after",
        "timeout",
    ] {
        let error = supervisor::run_egress_probe(fault).unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains("owned egress wrapper and namespace init reaped"),
            "{fault}: {text}"
        );
        assert!(
            text.contains(if fault == "timeout" {
                "synthetic lane deadline"
            } else {
                fault
            }),
            "{text}"
        );
    }
    let error = supervisor::run_egress_probe("supervisor_timeout").unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains(
            "fixed egress helper timeout; owned egress wrapper and namespace init reaped"
        ),
        "{text}"
    );
    // trace:TASK-2735 | ai:codex — exercise the preflight's own timeout,
    // rather than only the later full lane's teardown.
    let error = supervisor::preflight_timeout_fixture().unwrap_err();
    assert!(
        format!("{error:#}").contains("preflight timeout; wrapper and namespace init reaped"),
        "{error:#}"
    );
}

#[cfg(test)]
#[test]
fn task_2705_closed_containment_tracer() {
    let data: Capabilities = toml::from_str(include_str!("vendors.toml")).unwrap();
    assert_eq!(data.version, 1);
    assert!(matches!(
        data.vendor["opencode"].native,
        NativeAdapter::None
    ));
    assert!(supervisor::terminal_preflight(true, Some("1")).is_err());
    assert!(supervisor::terminal_preflight(true, None).is_err());
    assert!(supervisor::terminal_preflight(true, Some("0\n")).is_ok());
    assert!(supervisor::terminal_preflight(false, None).is_ok());
    let tmp = tempfile::tempdir().unwrap();
    let unknown = probe(tmp.path(), "unregistered");
    assert_eq!(unknown.status, ProbeStatus::Unsupported);
    assert!(!unknown.aida_containment_applied);
    assert!(!unknown.ordinary_launch_supported);
    let no_policy = probe(tmp.path(), "codex");
    assert_eq!(no_policy.status, ProbeStatus::Refused);
    assert!(no_policy.cause.contains("trusted"));

    // Required-live runs never turn missing prerequisites into a pass/skip.
    let required = std::env::var("AIDA_REQUIRE_BWRAP_LIVE").as_deref() == Ok("1")
        || std::env::var("AIDA_REQUIRE_CODEX_CONTAINMENT_LIVE").as_deref() == Ok("1");
    // Only nested unshare(CLONE_NEWUSER) failures are host properties; a
    // nested mount/unmount failure is an ordinary (possibly boundary) failure.
    // trace:TASK-2705 | ai:claude
    use supervisor::classify_preflight_failure as classify;
    assert_eq!(
        classify("unshare", libc::EPERM),
        Some(IsolationReason::HostPolicyDenied)
    );
    assert_eq!(
        classify("unshare", libc::EACCES),
        Some(IsolationReason::HostPolicyDenied)
    );
    assert_eq!(
        classify("unshare", libc::ENOSPC),
        Some(IsolationReason::HostResourceLimit)
    );
    assert_eq!(classify("unshare", libc::EINVAL), None);
    for phase in ["mount_positive", "unmount_positive"] {
        for errno in [libc::EPERM, libc::EACCES, libc::ENOSPC] {
            assert_eq!(classify(phase, errno), None, "{phase} {errno}");
        }
    }

    match supervisor::run_probe(|| {}) {
        // Host lacks nested userns: assert the typed result, never a pass.
        // Required-live runs must prove the full lane, so they fail here.
        // trace:TASK-2705 | ai:claude
        Ok(supervisor::TracerOutcome::IsolationUnavailable {
            reason,
            phase,
            errno,
        }) => {
            assert_eq!(phase, "unshare");
            assert_eq!(classify(&phase, errno), Some(reason), "{phase} {errno}");
            // The stalled lane hits the same up-front probe, never a pass.
            assert!(matches!(
                supervisor::timeout_probe(),
                Ok(supervisor::TracerOutcome::IsolationUnavailable { .. })
            ));
            assert!(
                !required,
                "required-live containment tracer: isolation unavailable \
                 ({reason:?}, phase={phase}, errno={errno}); the full lane did not run"
            );
            eprintln!(
                "ISOLATION-UNAVAILABLE live containment tracer (typed result asserted, \
                 not acceptance evidence): {reason:?} phase={phase} errno={errno}"
            );
        }
        Ok(supervisor::TracerOutcome::Passed(checks)) => {
            let timeout = supervisor::timeout_probe().unwrap_err();
            assert!(
                format!("{timeout:#}").contains("owned wrapper and namespace init reaped"),
                "{timeout:#}"
            );
            for name in [
                "write_workspace",
                "write_store",
                "write_cache",
                "write_state",
                "outside_write",
                "protected_modify_.aida",
                "protected_create_.git",
                "protected_rename_.codex",
                "no_new_privs",
                "capabilities_dropped",
                "no_host_pid_visible",
                "host_proc_environ_unreachable",
                "exec_boundary_only_standard_fds_present",
                "only_standard_fds_present",
                "host_controls_unchanged",
                "wrapper_reaped",
                "namespace_init_reaped",
                "nested_userns_cannot_unmount_protected",
                "inherited_fd_write",
                "inherited_file_fd_write",
                "inherited_directory_fd_create",
                "private_namespace_cgroup",
                "no_authority_env_forwarded",
                "reaper_has_no_host_handles",
            ] {
                assert!(
                    checks.iter().any(|c| c == name),
                    "missing {name}: {checks:?}"
                );
            }
        }
        Err(error)
            if !required && {
                let cause = format!("{error:#}");
                cause.contains("bubblewrap unavailable")
                    || cause.contains("Creating new namespace failed")
                    || cause.contains("No permissions to create new namespace")
            } =>
        {
            eprintln!("SKIP live containment tracer (not acceptance evidence): {error:#}")
        }
        Err(error) => panic!("required-live containment tracer refused: {error:#}"),
    }
}

// trace:TASK-3048 | ai:codex
#[test]
fn task_3048_only_signed_agy_descriptor_selects_outer_only() {
    assert_eq!(native_layer("agy").unwrap(), NativeLayer::None);
    for vendor in ["claude", "codex", "opencode"] {
        assert_eq!(native_layer(vendor).unwrap(), NativeLayer::Required);
    }
    assert!(native_layer("unregistered").is_err());
    let data: Capabilities = toml::from_str(include_str!("vendors.toml")).unwrap();
    assert!(matches!(data.vendor["agy"].native, NativeAdapter::None));
    assert!(matches!(
        data.vendor["agy"].credentials,
        CredentialLayout::Unverified
    ));
    // A common-wrapper row is preparation data, not launch admission.
    let runtime = runtime_policy("agy").unwrap();
    assert!(runtime
        .require_auth_policy(&runtime.auth_hosts)
        .unwrap_err()
        .to_string()
        .contains("inventory is incomplete"));
    assert!(crate::launch::agy::AGY.require_conformance().is_err());
}

// Same fixture never reads the live repo/config or executes config commands.
#[cfg(test)]
fn trusted_fixture(root: &Path, policy: &str) {
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(root.join(".aida/config.toml"), policy).unwrap();
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.name", "probe-test"],
        vec!["config", "user.email", "probe@example.invalid"],
        vec!["add", ".aida/config.toml"],
        vec!["commit", "-q", "-m", "trusted"],
        vec!["update-ref", "refs/remotes/origin/main", "HEAD"],
        vec!["remote", "add", "origin", "/nonexistent/aida-origin"],
        vec![
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    ] {
        let out = crate::test_git::git_command()
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-c")
            .arg("core.hooksPath=/dev/null")
            .arg("-c")
            .arg("core.fsmonitor=false")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(test)]
#[test]
fn task_2705_policy_and_partial_backend_remain_closed() {
    let root = tempfile::tempdir().unwrap();
    trusted_fixture(root.path(), "[contained.vendors]\ncodex = \"invalid\"\n");
    let report = probe(root.path(), "codex");
    assert_eq!(report.status, ProbeStatus::Refused);
    assert!(report.cause.contains(r#""aida" or "native""#));
    // An uncommitted self-widening edit cannot replace the pinned policy.
    std::fs::write(
        root.path().join(".aida/config.toml"),
        "[contained.vendors]\ncodex = \"aida\"\ncommand = \"touch NEVER\"\n",
    )
    .unwrap();
    let report = probe(root.path(), "codex");
    assert_eq!(report.status, ProbeStatus::Refused);
    assert!(report.cause.contains(r#""aida" or "native""#));
    assert!(!root.path().join("NEVER").exists());
    assert!(!report.aida_containment_applied);
    assert!(!report.ordinary_launch_supported);
}

/// Full isolation path when the host allows it; otherwise the typed
/// `isolation=unavailable` refusal (`host_policy_denied` or
/// `host_resource_limit`) with phase and errno, closed with no checks or
/// credit. Never a silent pass, and never a pass at all when `required`.
// trace:TASK-2705 | ai:claude
#[cfg(test)]
fn assert_ready_or_isolation_unavailable(report: &ProbeReport, required: bool) {
    match report.isolation.state {
        IsolationState::Unavailable => {
            assert_eq!(report.status, ProbeStatus::Refused, "{}", report.cause);
            let reason = report.isolation.reason.expect("typed reason");
            assert_eq!(report.isolation.phase.as_deref(), Some("unshare"));
            assert!(report.isolation.errno.is_some_and(|e| e != 0));
            let (text, wire) = match reason {
                IsolationReason::HostPolicyDenied => ("host policy denied", "host_policy_denied"),
                IsolationReason::HostResourceLimit => {
                    ("host resource limit", "host_resource_limit")
                }
            };
            assert!(report.cause.contains(text), "{}", report.cause);
            assert!(report.checks.is_empty());
            assert!(!report.aida_containment_applied);
            let json = serde_json::to_value(report).unwrap();
            assert_eq!(json["isolation"]["state"], "unavailable");
            assert_eq!(json["isolation"]["reason"], wire);
            assert!(
                !required,
                "required-live probe: isolation unavailable, full lane not run: {}",
                report.cause
            );
        }
        IsolationState::Available => {
            assert_eq!(report.status, ProbeStatus::Ready, "{}", report.cause);
        }
        IsolationState::Unknown => assert!(
            !required,
            "required-live probe refused before isolation: {}",
            report.cause
        ),
    }
}

#[cfg(test)]
#[test]
fn task_2705_trusted_snapshot_cannot_execute_stored_shell() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("NEVER");
    trusted_fixture(
        root.path(),
        &format!(
            "[contained.vendors]\ncodex = \"native\"\ncommand = \"touch {}\"\n",
            marker.display()
        ),
    );
    std::fs::write(
        root.path().join(".aida/config.toml"),
        "[contained.vendors]\ncodex = \"aida\"\n",
    )
    .unwrap();
    let report = probe(root.path(), "codex");
    assert_eq!(report.configured_posture, Some(ConfiguredPosture::Native));
    assert!(report.policy_sha.is_some());
    assert!(!report.ordinary_launch_supported);
    assert!(!report.aida_containment_applied);
    assert!(!marker.exists());
    let required = std::env::var("AIDA_REQUIRE_BWRAP_LIVE").as_deref() == Ok("1")
        || std::env::var("AIDA_REQUIRE_CODEX_CONTAINMENT_LIVE").as_deref() == Ok("1");
    // Any host-policy denial must be the typed report, whether or not required.
    assert_ready_or_isolation_unavailable(&report, required);
    let other = probe(root.path(), "opencode");
    assert!(matches!(
        other.capability.as_ref().unwrap().native,
        NativeAdapter::None
    ));
    assert!(!other.ordinary_launch_supported);
    assert!(!other.aida_containment_applied);
    assert_ready_or_isolation_unavailable(&other, required);
    if other.status == ProbeStatus::Ready {
        assert!(other.checks.iter().any(|c| c == "write_workspace"));
        assert!(other
            .checks
            .iter()
            .any(|c| c == "allowed_fixture_via_typed_proxy"));
        assert!(!other
            .remaining_protections
            .contains(&"egress_and_local_ipc"));
    }
    // Production selector is deliberately still refused for partial AIDA Codex.
    // This snapshot is native and retains its existing successful selection.
    assert_eq!(
        crate::session::containment_posture_in(root.path(), "codex", true).unwrap(),
        crate::session::ContainmentPosture::Native
    );
}

#[cfg(test)]
#[test]
fn task_2705_readiness_channels_are_bounded() {
    // Exercise the production nonblocking collector's hard cap, without a
    // subprocess or arbitrary command hook for testing.
    assert!(supervisor::channel_limit_fixture());
}

#[cfg(test)]
#[test]
fn task_2705_public_probe_has_no_command_override() {
    use clap::Parser;
    assert!(crate::config_cmd::ConfigArgs::try_parse_from([
        "config",
        "permissions",
        "probe",
        "--vendor",
        "codex",
        "--json"
    ])
    .is_ok());
    for argument in ["--command", "--executable", "--state-path", "--"] {
        assert!(crate::config_cmd::ConfigArgs::try_parse_from([
            "config",
            "permissions",
            "probe",
            "--vendor",
            "codex",
            argument,
            "/bin/sh"
        ])
        .is_err());
    }
    assert!(toml::from_str::<Capability>(
        "native = \"shell\"\nipc = \"private_runtime\"\ncredentials = \"unverified\""
    )
    .is_err());
}

#[cfg(test)]
#[test]
fn task_2705_policy_errors_are_redacted_and_aida_selector_stays_closed() {
    let malformed = tempfile::tempdir().unwrap();
    trusted_fixture(
        malformed.path(),
        "[contained]\nvalue = \"SYNTHETIC_MUST_NOT_PRINT\n",
    );
    let report = probe(malformed.path(), "codex");
    assert_eq!(report.status, ProbeStatus::Refused);
    assert!(report.cause.contains("malformed TOML"));
    assert!(!report.cause.contains("SYNTHETIC_MUST_NOT_PRINT"));
    let partial = tempfile::tempdir().unwrap();
    trusted_fixture(partial.path(), "[contained.vendors]\ncodex = \"aida\"\n");
    // trace:TASK-2708 | ai:claude — the selector resolves (TASK-2707 wires the
    // receipt-owning headless boundary), and every other Codex surface stays
    // closed at the shared finalizer with the named refusal.
    assert_eq!(
        crate::session::containment_posture_in(partial.path(), "codex", true).unwrap(),
        crate::session::ContainmentPosture::Aida
    );
    let mut unwired = std::process::Command::new("codex");
    unwired.env("AIDA_PROJECT_ROOT", partial.path());
    assert!(crate::vendors::profile::finalize_codex(&mut unwired)
        .unwrap_err()
        .to_string()
        .contains(crate::codex_tool_env::UNWIRED_AIDA_POSTURE));
    assert_eq!(
        crate::session::containment_posture_in(partial.path(), "claude", true).unwrap(),
        crate::session::ContainmentPosture::Aida
    );
}

// Exercise the actual Python host preflight with closed capability fixtures.
// Any attempt to proceed past preflight is a test failure, including fallback.
// trace:TASK-2706 | ai:codex
fn kernel_refusal(fault: &str) -> String {
    assert!(matches!(
        fault,
        "arch" | "abi0" | "abi9" | "no_notif" | "notif_size"
    ));
    const FIXTURE: &str = r#"
fault = sys.argv[1]
C.set_errno(0)
platform.machine = lambda: 'unsupported' if fault == 'arch' else 'x86_64'
class KernelFixture:
    def syscall(self, number, *args):
        if number == 444:
            return {'abi0': 0, 'abi9': 9}.get(fault, 8)
        assert number == 317, 'unexpected syscall or fallback'
        if fault == 'no_notif':
            return -1
        sizes = C.cast(args[2], C.POINTER(C.c_ushort))
        for i, value in enumerate([C.sizeof(Notification), C.sizeof(Response), C.sizeof(Data)]):
            sizes[i] = value + (1 if fault == 'notif_size' else 0)
        return 0
LIBC = KernelFixture()
def forbid_fallback():
    raise AssertionError('preflight continued or fell back')
policy_checks = forbid_fallback
host([], '/unused-kernel-refusal-fixture', -1, 'normal')
"#;
    let output = std::process::Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-c"])
        .arg(format!("{}\n{FIXTURE}", include_str!("egress_probe.py")))
        .arg(fault)
        .env_clear()
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty(), "refusal must not emit checks");
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(!error.contains("AssertionError"), "{error}");
    error.lines().last().unwrap().to_owned()
}

// trace:TASK-2706 | ai:codex
#[test]
fn task_2706_unsupported_kernel_refuses_without_fallback() {
    for (fault, reason) in [
        ("arch", "socket broker architecture unsupported"),
        (
            "abi0",
            "Landlock capability unavailable; socket-policy selection refused",
        ),
        (
            "abi9",
            "Landlock Unix-connect backend required on ABI>=9; broker not selected",
        ),
        (
            "no_notif",
            "seccomp notification size probe unavailable (errno 0)",
        ),
        ("notif_size", "seccomp notification ABI unsupported"),
    ] {
        assert_eq!(kernel_refusal(fault), format!("RuntimeError: {reason}"));
    }
}

// trace:TASK-2706 | ai:codex
#[test]
fn task_2706_slice_b_refusal_preserves_only_slice_a_credit() {
    let root = tempfile::tempdir().unwrap();
    trusted_fixture(root.path(), "[contained.vendors]\ncodex = \"aida\"\n");
    let slice_a = vec![
        "write_workspace".to_owned(),
        "supervisor_teardown".to_owned(),
    ];
    let refusal = kernel_refusal("abi9");
    let report = probe_with_runners(
        root.path(),
        "codex",
        |isolation| {
            isolation.state = IsolationState::Available;
            Ok(supervisor::TracerOutcome::Passed(slice_a.clone()))
        },
        || anyhow::bail!("{refusal}"),
    );
    assert_eq!(report.status, ProbeStatus::Refused);
    assert!(matches!(report.stage, ProbeStage::EgressLocalIpc));
    assert_eq!(report.cause, refusal);
    assert_eq!(report.checks, slice_a);
    assert_eq!(
        report.remaining_protections,
        vec![
            "egress_and_local_ipc",
            "delegated_grant",
            "native_composition",
            "vendor_lifecycle",
        ]
    );
    assert_eq!(report.isolation.state, IsolationState::Available);
    assert!(!report.aida_containment_applied);
    assert!(!report.ordinary_launch_supported);
}

// The doctor reads the trusted value the launch reads: Antigravity's committed
// "none" is a valid choice under either key, Codex's is not, and setting both
// Antigravity keys is refused. trace:STORY-HOME-1053 | ai:claude
#[cfg(test)]
fn story_home_1053_trace(vendors: &str, vendor: &str) -> ProbeReport {
    let root = tempfile::tempdir().unwrap();
    trusted_fixture(root.path(), &format!("[contained.vendors]\n{vendors}\n"));
    // Stop at the filesystem stage: the policy read is what is under test.
    probe_with_runners(
        root.path(),
        vendor,
        |_| anyhow::bail!("filesystem stage reached"),
        || unreachable!(),
    )
}

#[cfg(test)]
#[test]
fn story_home_1053_doctor_accepts_committed_agy_none() {
    for key in ["agy", "antigravity"] {
        let report = story_home_1053_trace(&format!("{key} = \"none\""), "agy");
        assert_eq!(report.cause, "filesystem stage reached", "{key}");
        assert!(matches!(report.stage, ProbeStage::FilesystemSupervisor));
        assert_eq!(
            report.configured_posture,
            Some(ConfiguredPosture::Uncontained)
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["configured_posture"], "none");
    }
}

#[cfg(test)]
#[test]
fn story_home_1053_doctor_refuses_codex_none_and_both_agy_keys() {
    let codex = story_home_1053_trace("codex = \"none\"", "codex");
    assert!(
        codex
            .cause
            .contains(r#"codex in trusted config must be "aida" or "native""#),
        "{}",
        codex.cause
    );
    let both = story_home_1053_trace("agy = \"none\"\nantigravity = \"none\"", "agy");
    assert!(
        both.cause.contains("sets both agy and antigravity"),
        "{}",
        both.cause
    );
    for report in [codex, both] {
        assert_eq!(report.status, ProbeStatus::Refused);
        assert!(matches!(report.stage, ProbeStage::TrustedPolicy));
        assert_eq!(report.configured_posture, None);
    }
}

// A setting committed only on local main is not the operator's pushed choice,
// so the doctor reports it as not granting. trace:STORY-HOME-1053 | ai:claude
#[cfg(test)]
#[test]
fn story_home_1053_doctor_local_only_setting_not_granting() {
    let root = tempfile::tempdir().unwrap();
    trusted_fixture(root.path(), "[contained.vendors]\nagy = \"none\"\n");
    for args in [
        ["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
        ["update-ref", "-d", "refs/remotes/origin/main"],
    ] {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let report = probe_with_runners(
        root.path(),
        "agy",
        |_| anyhow::bail!("filesystem stage reached"),
        || unreachable!(),
    );
    assert_eq!(report.cause, "filesystem stage reached");
    assert!(report.policy_sha.is_some());
    assert_eq!(report.configured_posture, None);
}

// The diagnostic probe reads local refs only: with origin/HEAD absent, an
// origin transport that marks any use is never started, while the launch's
// reader does start it. trace:STORY-4076 | ai:claude
#[cfg(test)]
#[test]
fn story_home_1053_doctor_never_asks_origin() {
    let root = tempfile::tempdir().unwrap();
    trusted_fixture(root.path(), "[contained.vendors]\nagy = \"none\"\n");
    let marker = root.path().join("transport-used");
    let transport = format!("touch '{}'; false", marker.display());
    let url = root.path().to_str().unwrap();
    for args in [
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"][..],
        &["remote", "set-url", "origin", url],
        &["config", "remote.origin.uploadpack", &transport],
    ] {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(root.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let report = probe_with_runners(
        root.path(),
        "agy",
        |_| anyhow::bail!("filesystem stage reached"),
        || unreachable!(),
    );
    assert_eq!(report.cause, "filesystem stage reached");
    assert_eq!(report.configured_posture, None);
    assert!(!marker.exists(), "the diagnostic probe asked origin");
    // Control: the launch's reader does ask, so the transport is live.
    assert!(crate::trusted_config::consent_default_branch_sha(root.path(), true).is_none());
    assert!(marker.exists());
}
