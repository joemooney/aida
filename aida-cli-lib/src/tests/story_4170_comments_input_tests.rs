// trace:STORY-4170 | ai:codex
use super::*;

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn comment(fp: &str, line: u32, body: &str) -> String {
    let body = serde_json::to_string(body).unwrap();
    format!(
        r#"{{"path":"src/a.rs","line":{line},"side":"RIGHT","body":{body},"fingerprint":"{fp}"}}"#
    )
}

fn input_text(comments: &[String]) -> String {
    format!(
        r#"{{"schema":"{INPUT_SCHEMA}","forge":"github","pr":7,"head_sha":"{HEAD}","external_work_items":[],"comments":[{}]}}"#,
        comments.join(",")
    )
}

fn assert_refused(reader: impl Read) {
    assert!(matches!(read_input(reader), Err(InputError::Refused(_))));
}

#[test]
fn story_4170_invalid_fields_and_comments_are_refused() {
    let ok = comment("a", 1, "x");
    let valid = input_text(std::slice::from_ref(&ok));
    let missing = valid.replace(r#""external_work_items":[],"#, "");
    let err = read_input(missing.as_bytes()).expect_err("external_work_items must be required");
    assert!(matches!(err, InputError::Refused(_)));
    let message = err.to_string();
    assert!(message.contains("missing field `external_work_items`"));
    assert!(message.contains("[] when no external work-item text was given"));

    let too_many: Vec<_> = (0..201).map(|i| comment(&i.to_string(), 1, "x")).collect();
    for bad in [
        valid.replacen('{', r#"{"extra":1,"#, 1),
        input_text(&[ok.replacen('{', r#"{"extra":1,"#, 1)]),
        input_text(&[ok.clone(), comment("a", 2, "y")]),
        input_text(&[ok.replace("src/a.rs", "src/../a.rs")]),
        input_text(&[comment("a", 0, "x")]),
        input_text(&[comment("a-b", 1, "x")]),
        input_text(&[]),
        input_text(&too_many),
    ] {
        assert_refused(bad.as_bytes());
    }

    for keys in [vec![], vec!["PAY-1".into()], vec!["é".repeat(64); 100]] {
        let input = valid.replace("[]", &serde_json::to_string(&keys).unwrap());
        let parsed = read_input(input.as_bytes()).unwrap();
        assert_eq!(parsed.external_work_items, keys);
        assert_eq!(parsed.comments[0].body, "x");
    }
    for keys in [
        vec![String::new()],
        vec!["é".repeat(65)],
        vec!["PAY-1\n".into()],
        vec!["PAY-1".into(); 101],
    ] {
        let input = valid.replace("[]", &serde_json::to_string(&keys).unwrap());
        assert_refused(input.as_bytes());
    }
}

#[test]
fn story_4170_read_errors_and_refusals_are_distinct() {
    assert_refused(&[0xff][..]);
    let valid = input_text(&[comment("a", 1, "x")]);
    let padded = |bytes: usize| {
        let padding = io::repeat(b' ').take((bytes - valid.len()) as u64);
        valid.as_bytes().chain(padding)
    };
    assert!(read_input(padded(MAX_INPUT_BYTES)).is_ok());
    assert_refused(padded(MAX_INPUT_BYTES + 1));

    assert!(
        matches!(read_input(FailingReader), Err(InputError::Read(err))
        if err.to_string() == "reader failed")
    );
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("reader failed"))
    }
}

#[test]
fn story_4170_only_the_last_whole_marker_line_counts() {
    let tag = marker("A.1_b:c");
    assert_eq!(
        body_fingerprint(&format!("body\r\n\r\n{tag}  \r\n\r\n")),
        Some("A.1_b:c")
    );
    for body in [
        format!("> {tag}"),
        format!("body {tag}"),
        format!("{tag}\n\nprose"),
    ] {
        assert_eq!(body_fingerprint(&body), None, "{body}");
    }
}

#[test]
fn story_4170_markdown_must_hide_the_appended_marker() {
    for (body, hidden) in [
        ("plain", true),
        ("```rust\ncode\n```", true),
        ("- List item\n\n  ```\n  code\n  ```", true),
        ("```rust\ncode", false),
        ("~~~\ncode", false),
        ("<pre>\nraw text", false),
    ] {
        let finished = format!("{body}\n\n{}", marker("a"));
        assert_eq!(marker_is_hidden(&finished), hidden, "{body}");
    }
}
