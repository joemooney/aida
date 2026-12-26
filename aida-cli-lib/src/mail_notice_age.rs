// trace:BUG-3028 | ai:codex
use super::*;
use aida_core::mailbox::{parse_message_file, SenderSource};
use std::fs;

const SENDERS: &str =
    "review-watch auto-train aida-throughput-guard schedule red-main-watch review-launch dispatch";
const CAP: usize = 500;

fn due(m: &Message, now: i64) -> bool {
    let extended = m.urgent || m.in_reply_to.is_some();
    let days = if extended { 14 } else { 2 };
    SENDERS.split_whitespace().any(|name| name == m.from)
        && m.from_source == SenderSource::Explicit
        && m.from_seat.is_none()
        && m.from_session.is_none()
        && m.from_vendor.is_none()
        && message_state_rank(m) == 0
        && m.timestamp <= now - days * 86_400_000
}

pub(crate) fn archive(root: &Path, dry_run: bool) -> Option<String> {
    let cfg = crate::read_project_config_value(root)?;
    let enabled = cfg.get("mailbox")?.get("archive_automatic_notices")?;
    enabled.as_bool()?.then_some(())?;
    let dir = mailbox_dir(root);
    let Ok((mut mail, bad)) = read_messages_with_failures(&dir) else {
        return Some("notices   : mailbox unreadable\n".into());
    };
    let now = chrono::Utc::now().timestamp_millis();
    mail.retain(|m| due(m, now));
    mail.sort_unstable_by(|a, b| (a.timestamp, &a.id).cmp(&(b.timestamp, &b.id)));
    let left = mail.len().saturating_sub(CAP);
    let (mut count, mut failed) = (0, 0);
    for m in mail.iter().take(CAP) {
        if !dry_run {
            let path = dir.join(format!("{}.json", sanitize_id(&m.id)));
            let Ok(bytes) = fs::read(&path) else { continue };
            let message = parse_message_file(&path, &bytes);
            let Ok(mut current) = message else { continue };
            if current.id != m.id || !due(&current, now) {
                continue;
            }
            current.archived = true;
            if write_message_marker(root, &current).is_err() {
                failed += 1;
                continue;
            }
        }
        count += 1;
    }
    let verb = if dry_run { "would archive" } else { "archived" };
    let mut line = format!("notices   : {verb} {count}, {left} left");
    if !bad.is_empty() {
        line.push_str(&format!(", {} unreadable", bad.len()));
    }
    if failed > 0 {
        line.push_str(&format!(", {failed} failed"));
    }
    Some(line + "\n")
}

#[cfg(unix)]
#[test]
fn backlog() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let config = "[mailbox]\narchive_automatic_notices=true";
    crate::test_env::write_project_config_fixture(root, config);
    let run = || archive(root, false).unwrap();
    for i in (0..=500).rev() {
        let mut m = crate::mailbox_view::tests::mail(&format!("{i:03}"), "advisor", 1, false);
        m.timestamp = 1_700_000_000_000 + i.min(499);
        m.from = "schedule".into();
        write_message(root, &m).unwrap();
    }
    assert_eq!(run(), "notices   : archived 500, 1 left\n");
    for m in read_local_messages(root).unwrap() {
        assert_eq!(m.archived, m.id != "500");
    }
    assert_eq!(run(), "notices   : archived 1, 0 left\n");
}
