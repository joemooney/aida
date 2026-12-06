// trace:TASK-3712 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-482.AC1 | ai:codex
// trace:BUG-b6b1278890774ef993d2ebc327862470-482.AC3 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn task_3712_recover_prepared_receipt_releases_scope() {
    let f = fixture();
    let root = f.project.path();
    let dir = runtime_dir(root).unwrap();
    let mut receipt = receipt_for(&f, "implementer", "TASK-1");
    let mut dispatcher = std::process::Command::new("true").spawn().unwrap();
    let pid = dispatcher.id();
    let start = aida_core::liveness::process_start_identity(pid);
    assert!(dispatcher.wait().unwrap().success());
    let dispatcher = ProcId {
        pid,
        start: start.expect("dispatcher start identity"),
    };
    assert_eq!(dispatcher.state(), ProcState::Gone);
    receipt.owner = Owner::Dispatcher(dispatcher.clone());
    receipt.dispatcher = Some(dispatcher);
    admit(&dir, &receipt, || Ok(())).unwrap();

    let path = receipt_path(&dir, &receipt.attempt).unwrap();
    let key = project_key(root);
    assert!(matches!(
        read_receipt_at(&path, root, &key),
        ReceiptRead::Known(prepared)
            if prepared.phase == Phase::Prepared && !prepared.released_before_transfer
    ));
    assert!(scope_entry_blocker(root, "implementer", "TASK-1").is_some());

    let own = crate::agent_launch::agent_codex_background::own_process_chain();
    let mut shell = std::process::Command::new("sh")
        .stdin(std::process::Stdio::piped())
        .current_dir(root)
        .spawn()
        .unwrap();
    let recovered = recover_launch_at(&dir, root, &receipt.attempt, &own);
    assert!(shell.try_wait().unwrap().is_none());
    shell.kill().unwrap();
    shell.wait().unwrap();
    recovered.unwrap();

    match read_receipt_at(&path, root, &key) {
        ReceiptRead::Known(recovered) => {
            assert_eq!(recovered.phase, Phase::Exited);
            assert_eq!(recovered.owner, Owner::Released);
            assert!(recovered.released_before_transfer);
            assert!(recovered.worker.is_none() && recovered.supervisor.is_none());
        }
        ReceiptRead::Unknown(why) => panic!("recovered receipt is unknown: {why}"),
    }
    assert!(scope_entry_blocker(root, "implementer", "TASK-1").is_none());
}
