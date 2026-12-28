//! One inbox call shows the 50 newest unread mails and marks only those.
// trace:BUG-3040 | ai:claude
use std::process::{Command, Stdio};

struct Project(tempfile::TempDir, tempfile::TempDir);

impl Project {
    fn aida(&self, user: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        cmd.current_dir(self.0.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.1.path())
            .env("AIDA_USER", user)
            .args(args);
        cmd
    }

    fn put(&self, user: &str, count: usize, body: &str) {
        let dir = self.0.path().join(".aida/mailbox");
        std::fs::create_dir_all(&dir).unwrap();
        for n in 0..count {
            let id = format!("{user}-{n:04}");
            let mail = serde_json::json!({
                "id": id, "thread_id": id, "from": "sender",
                "to": {"kind": "agent", "agent": user},
                "timestamp": 1_790_000_000_000_i64 + n as i64,
                "body": format!("<{n}>{body}"),
            });
            std::fs::write(dir.join(format!("{id}.json")), mail.to_string()).unwrap();
        }
    }

    /// The numbers of the mails shown, in order, and the whole output.
    fn inbox(&self, user: &str, args: &[&str]) -> (Vec<usize>, String) {
        let args = [&["mailbox", "inbox"], args].concat();
        let out = self.aida(user, &args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let shown = text.split('<').skip(1);
        let shown = shown.filter_map(|s| s.split('>').next()?.parse().ok());
        (shown.collect(), text)
    }
}

#[test]
fn one_call_shows_and_marks_the_fifty_newest_unread() {
    let p = Project(tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let init = p.aida("setup", &["init", "--git-init"]).output().unwrap();
    assert!(init.status.success(), "{init:?}");

    for count in [0, 2, 50, 51, 1000] {
        let user = format!("reader{count}");
        p.put(&user, count, "");
        let first = count.saturating_sub(50);
        for args in [&["--unread", "--peek"][..], &["--unread"]] {
            let (shown, text) = p.inbox(&user, args);
            assert_eq!(shown, (first..count).collect::<Vec<_>>(), "{args:?}");
            let note = format!("{first} older unread not shown; `--no-limit` shows all");
            assert_eq!(text.contains(&note), first > 0, "{args:?}: {text}");
            assert_eq!(text.contains("not shown"), first > 0, "{args:?}: {text}");
        }
        // Another reader's look at this inbox has the same limit.
        let next = first.saturating_sub(50)..first;
        let (shown, _) = p.inbox("other", &[&user, "--unread"]);
        assert_eq!(shown, next.clone().collect::<Vec<_>>(), "inspected {count}");
        // Only the shown mails were marked: the rest is still there, and the
        // default view shows the next ones, newest first.
        let (rest, text) = p.inbox(&user, &["--unread", "--peek", "--no-limit"]);
        assert_eq!(rest, (0..first).collect::<Vec<_>>(), "left of {count}");
        assert!(!text.contains("not shown"), "{text}");
        let (shown, text) = p.inbox(&user, &["--recent-read-tail", "0"]);
        let note = format!("{} older unread not shown", next.start);
        assert_eq!(text.contains(&note), next.start > 0, "{text}");
        assert_eq!(shown, next.clone().rev().collect::<Vec<_>>(), "{count}");
        let (rest, _) = p.inbox(&user, &["--unread", "--no-limit"]);
        assert_eq!(rest, (0..next.start).collect::<Vec<_>>(), "{count}");
        assert!(p.inbox(&user, &["--unread"]).0.is_empty(), "{count}");
    }
}

#[cfg(unix)]
#[test]
fn a_closed_pipe_marks_nothing() {
    use std::io::Read;
    let p = Project(tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let init = p.aida("setup", &["init", "--git-init"]).output().unwrap();
    assert!(init.status.success(), "{init:?}");
    p.put("reader", 51, &"x".repeat(64 * 1024));
    let mut cmd = p.aida("reader", &["mailbox", "inbox", "--unread"]);
    let mut child = cmd.stdout(Stdio::piped()).spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    out.read_exact(&mut [0; 16]).unwrap();
    drop(out);
    assert!(!child.wait().unwrap().success());
    let (left, _) = p.inbox("reader", &["--unread", "--peek", "--no-limit"]);
    assert_eq!(left.len(), 51);
}
