//! Redaction of a vendor's whole answer: every written form of a secret goes,
//! and what was valid JSON before stays valid JSON.
// trace:STORY-3966 | ai:claude

use serde_json::Value;
use std::collections::HashMap;

const MARK: &str = "[REDACTED]";

/// `text` without `secrets`, raw or JSON-escaped (also twice, for JSON inside a
/// JSON string), and the number of places replaced. Secrets under 4 bytes are
/// skipped, as in every redaction.
pub(crate) fn redact_all_forms(text: &str, secrets: &[String]) -> (String, u64) {
    let mut needles = Vec::new();
    for secret in secrets.iter().filter(|s| s.len() >= 4) {
        let quoted = Value::from(secret.as_str()).to_string();
        needles.extend([secret.clone(), quoted[1..quoted.len() - 1].to_owned()]);
    }
    needles.sort_unstable();
    needles.dedup();
    let mut by_first: HashMap<char, Vec<&str>> = HashMap::new();
    for needle in &needles {
        let first = needle.chars().next().expect("at least 4 bytes");
        by_first.entry(first).or_default().push(needle);
    }
    let (out, places) = replace(text, &by_first);
    // A secret such as `8080` can also stand outside any string, where the mark
    // is not JSON: then each value is redacted on its own.
    if places > 0 && serde_json::from_str::<Value>(&out).is_err() {
        if let Ok(mut value) = serde_json::from_str::<Value>(text) {
            let mut places = 0;
            redact_value(&mut value, &by_first, &mut places);
            return (value.to_string(), places);
        }
    }
    (out, places)
}

fn redact_value(value: &mut Value, needles: &HashMap<char, Vec<&str>>, places: &mut u64) {
    let clean = |text: String, places: &mut u64| {
        let (out, n) = replace(&text, needles);
        *places += n;
        (out, n > 0)
    };
    match value {
        Value::Array(items) => {
            for item in items {
                redact_value(item, needles, places);
            }
        }
        Value::Object(map) => {
            for (key, mut item) in std::mem::take(map) {
                redact_value(&mut item, needles, places);
                map.insert(clean(key, places).0, item);
            }
        }
        Value::String(text) => *text = clean(std::mem::take(text), places).0,
        bare => {
            let (out, changed) = clean(bare.to_string(), places);
            if changed {
                *bare = Value::String(out);
            }
        }
    }
}

/// One pass over `text`. Overlapping secrets are one place, and a place always
/// covers whole escapes, so no half of one is left.
fn replace(text: &str, needles: &HashMap<char, Vec<&str>>) -> (String, u64) {
    let (mut out, mut places, mut copied) = (String::new(), 0, 0);
    let (mut start, mut end, mut decoded) = (0, 0, None);
    let mut hit: Option<(usize, usize)> = None;
    for (at, raw) in text.char_indices() {
        if let Some((from, to)) = hit.filter(|(_, to)| at >= *to) {
            out.push_str(&text[copied..from]);
            out.push_str(MARK);
            (places, copied, hit) = (places + 1, to, None);
        }
        if at >= end {
            start = at;
            (decoded, end) = unit(text, at);
            hit = hit.map(|(from, to)| (from, to.max(end)));
        }
        let unescaped = decoded.filter(|_| at == start);
        let longest = [Some(raw), unescaped.filter(|c| *c != raw)]
            .into_iter()
            .flatten()
            .filter_map(|first| needles.get(&first))
            .flatten()
            .filter_map(|needle| {
                let plain = text[at..].starts_with(needle).then(|| at + needle.len());
                plain.max(unescaped.and_then(|_| escaped_end(text, at, needle)))
            })
            .max();
        if let Some(to) = longest {
            let (from, reached) = hit.unwrap_or((start, end));
            hit = Some((from, to.max(reached)));
        }
    }
    if let Some((from, to)) = hit {
        out.push_str(&text[copied..from]);
        out.push_str(MARK);
        (places, copied) = (places + 1, to);
    }
    out.push_str(&text[copied..]);
    (out, places)
}

/// Where `needle` ends when the text at `at` spells it with JSON escapes.
fn escaped_end(text: &str, mut at: usize, needle: &str) -> Option<usize> {
    for want in needle.chars() {
        let (got, end) = unit(text, at);
        if got != Some(want) {
            return None;
        }
        at = end;
    }
    Some(at)
}

/// The character or JSON escape at `at`: what it stands for, and its end.
fn unit(text: &str, at: usize) -> (Option<char>, usize) {
    let rest = &text[at..];
    let Some(raw) = rest.chars().next() else {
        return (None, at);
    };
    let hex = |from: usize| {
        let digits = rest.get(from..from + 6)?.strip_prefix("\\u")?;
        let all = digits.bytes().all(|b| b.is_ascii_hexdigit());
        all.then(|| u16::from_str_radix(digits, 16).ok()).flatten()
    };
    let simple = match rest.as_bytes().get(1).filter(|_| raw == '\\') {
        Some(b'b') => '\u{8}',
        Some(b'f') => '\u{c}',
        Some(b'n') => '\n',
        Some(b'r') => '\r',
        Some(b't') => '\t',
        Some(c @ (b'"' | b'\\' | b'/')) => *c as char,
        _ => {
            let Some(first) = hex(0) else {
                return (Some(raw), at + raw.len_utf8());
            };
            let pair = [Some(first), hex(6)].into_iter().flatten();
            return match char::decode_utf16(pair).next() {
                Some(Ok(c)) => (Some(c), at + 6 * c.len_utf16()),
                _ => (None, at + 6),
            };
        }
    };
    (Some(simple), at + 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(text: &str, secrets: &[&str]) -> (String, u64) {
        let secrets: Vec<_> = secrets.iter().map(|s| s.to_string()).collect();
        redact_all_forms(text, &secrets)
    }

    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_redaction_leaves_no_form_and_keeps_json_whole() {
        let secret = "p\"q\\z/é😀";
        let once = Value::from(secret).to_string();
        let twice = Value::from(once.as_str()).to_string();
        let unicode = r#""\u0070\"q\\z\/\u00e9\ud83d\ude00""#;
        for json in [&once, &twice, unicode] {
            let text = format!(r#"{{"a":"x"#) + &json[1..json.len() - 1] + r#"y","b":1}"#;
            let (out, places) = redact(&text, &[secret]);
            let value: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(places, 1, "{text}");
            let a = value["a"].as_str().unwrap();
            assert!(a.starts_with('x') && a.ends_with('y'), "{out}");
            assert!(!out.contains("p\\") && !out.contains("\\z"), "{out}");
        }
        // A match that starts or ends inside an escape takes the whole escape.
        for (text, secret) in [
            (r#"["\nabc"]"#, "nabc"),
            (r#"["abc\\"]"#, "abc\\"),
            (r#"["abc\""]"#, "abc\\"),
            (r#"["\ud83d\ude00"]"#, "ude00"),
        ] {
            let want = (r#"["[REDACTED]"]"#.to_owned(), 1);
            assert_eq!(redact(text, &[secret]), want, "{text}");
        }
        assert_eq!(redact("abcdefgh", &["abcd", "cdef"]).0, "[REDACTED]gh");
        assert_eq!(redact("abcdabcd abc", &["abcd", "abc"]).1, 2);
        // Outside a string the value becomes a string, so the JSON still parses.
        let bare = redact(r#"{"line":8080,"s":"8080","ok":true}"#, &["8080"]);
        let value: Value = serde_json::from_str(&bare.0).unwrap();
        let want = serde_json::json!({"line": MARK, "s": MARK, "ok": true});
        assert_eq!((value, bare.1), (want, 2));
        let untouched = r"C:\new \u12 \ud800 \";
        assert_eq!(redact(untouched, &["absent"]), (untouched.to_owned(), 0));
    }
}
