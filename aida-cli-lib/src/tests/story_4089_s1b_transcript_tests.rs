//! The Antigravity transcript is read once, confined to its brain/ dir.
// trace:STORY-4089 | ai:claude

use super::{read_transcript, TranscriptRefusal as R, BRAIN_DIR, DEFAULT_TRANSCRIPT};
use std::path::{Path, PathBuf};

const TRANSCRIPT: &str = include_str!("fixtures/story_home_1054/agy-transcript.jsonl");
const ID: &str = "966fe5a3-3e60-4e79-9ab6-77be144878a2";

fn payload(transcript: Option<&Path>) -> String {
    let mut v = serde_json::json!({"conversationId": ID, "hookEventName": "PreInvocation"});
    if let Some(path) = transcript {
        v["transcriptPath"] = serde_json::json!(path);
    }
    v.to_string()
}

fn transcript_at(home: &Path) -> PathBuf {
    let path = home.join(BRAIN_DIR).join(ID).join(DEFAULT_TRANSCRIPT);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

fn tokens(home: &Path, transcript: Option<&Path>) -> Result<Option<u64>, R> {
    read_transcript(&payload(transcript), Some(home)).map(|t| t.context_tokens())
}

#[test]
fn story_4089_tokens_sum_input_and_cache_read_of_the_latest_planner_response() {
    let home = tempfile::tempdir().unwrap();
    let path = transcript_at(home.path());
    std::fs::write(&path, TRANSCRIPT).unwrap();
    // Turn 2: input 2432 + cache_read 7724 (turn 1's 9922 is older).
    assert_eq!(tokens(home.path(), Some(&path)), Ok(Some(10_156)));
    assert_eq!(tokens(home.path(), None), Ok(Some(10_156)));
}

#[test]
fn story_4089_token_overflow_is_refused_without_panic() {
    let home = tempfile::tempdir().unwrap();
    let path = transcript_at(home.path());
    let line = format!(
        "{{\"type\":\"PLANNER_RESPONSE\",\"input_tokens\":{},\"cache_read_tokens\":2}}\n",
        u64::MAX
    );
    std::fs::write(&path, line).unwrap();
    assert_eq!(tokens(home.path(), None), Ok(None));
}

#[test]
fn story_4089_a_brain_id_symlink_pointing_outside_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let logs = outside.path().join(".system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("transcript_full.jsonl"), TRANSCRIPT).unwrap();
    let brain = home.path().join(BRAIN_DIR);
    std::fs::create_dir_all(&brain).unwrap();
    std::os::unix::fs::symlink(outside.path(), brain.join(ID)).unwrap();
    assert_eq!(tokens(home.path(), None), Err(R::Link));
    // A transcriptPath outside brain/<id>/, or climbing out of it, is refused too.
    let elsewhere = logs.join("transcript_full.jsonl");
    assert_eq!(tokens(home.path(), Some(&elsewhere)), Err(R::Outside));
    let climb = brain.join(ID).join("../other/t.jsonl");
    assert_eq!(tokens(home.path(), Some(&climb)), Err(R::Outside));
}

#[test]
fn story_4089_a_fifo_transcript_is_refused_promptly() {
    let home = tempfile::tempdir().unwrap();
    let fifo = transcript_at(home.path());
    let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (send, recv) = std::sync::mpsc::channel();
    let child_home = home.path().to_path_buf();
    std::thread::spawn(move || send.send(tokens(&child_home, None)).unwrap());
    // A child deadline, not a timing assert: a blocking open never answers.
    let got = recv.recv_timeout(std::time::Duration::from_secs(20));
    if got.is_err() {
        // Release the regressed reader so the runner is not wedged.
        let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
    }
    assert_eq!(got.expect("the FIFO open blocked"), Err(R::NotRegular));
}

#[test]
fn story_4089_a_transcript_larger_than_the_bound_is_truncated_to_its_tail() {
    let home = tempfile::tempdir().unwrap();
    let path = transcript_at(home.path());
    // The only usage record lies before the 512 KiB tail, so it is not read.
    let mut big = String::from(
        "{\"type\":\"PLANNER_RESPONSE\",\"input_tokens\":7,\"cache_read_tokens\":0}\n",
    );
    big.push_str(&"{\"type\":\"USER_INPUT\"}\n".repeat(30_000));
    std::fs::write(&path, &big).unwrap();
    assert!(big.len() > 512 * 1024);
    let tail = read_transcript(&payload(None), Some(home.path())).unwrap();
    assert!(tail.lines().count() < 30_000);
    assert_eq!(tail.context_tokens(), None);
}

#[test]
fn story_4089_refusals_are_typed_and_never_fall_back() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(tokens(home.path(), None), Err(R::Missing));
    let bad = r#"{"conversationId":"../x"}"#;
    assert_eq!(
        read_transcript(bad, Some(home.path())).unwrap_err(),
        R::NoConversation
    );
    let rel = Path::new("relative");
    assert_eq!(
        read_transcript(&payload(None), Some(rel)).unwrap_err(),
        R::NoHome
    );
    let path = transcript_at(home.path());
    std::fs::create_dir(&path).unwrap();
    assert_eq!(tokens(home.path(), None), Err(R::NotRegular));
}
