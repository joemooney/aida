//! Redaction of a vendor's whole answer: every written form of a secret goes,
//! and what was valid JSON before stays valid JSON.
// trace:STORY-3966 | ai:claude

use serde::de::IgnoredAny;
use serde_json::Value;
use std::collections::HashMap;

const MARK: &str = "[REDACTED]";

/// `text` without `secrets`, raw or JSON-escaped (also twice, for JSON inside a
/// JSON string), and the number of places replaced. Secrets under 4 bytes are
/// skipped, as in every redaction. No byte of a place is ever returned, and all
/// text outside the places stays as it is.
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
    let places = find(text, &by_first);
    let out = marked(text, &places);
    // A secret can also stand outside any string (`8080`, or a whole JSON
    // object), where the plain mark is not JSON.
    if !places.is_empty() && !is_json(&out) && is_json(text) {
        let whole = whole_values(text, &places);
        let quoted = marked(text, &whole);
        if is_json(&quoted) {
            return (quoted, whole.len() as u64);
        }
    }
    (out, places.len() as u64)
}

/// The bytes `from..to` to replace; `bare` ones get a mark that is a JSON string.
#[derive(Clone, Copy)]
struct Place {
    from: usize,
    to: usize,
    bare: bool,
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<IgnoredAny>(text).is_ok()
}

fn marked(text: &str, places: &[Place]) -> String {
    let (mut out, mut copied) = (String::new(), 0);
    for place in places {
        out.push_str(&text[copied..place.from]);
        let quote = if place.bare { "\"" } else { "" };
        out.extend([quote, MARK, quote]);
        copied = place.to;
    }
    out.push_str(&text[copied..]);
    out
}

/// The same places in the JSON `text`: one that starts and ends outside any
/// string is widened to the whole numbers or words at its ends. A place never
/// shrinks, and those that then touch become one.
fn whole_values(text: &str, places: &[Place]) -> Vec<Place> {
    let bytes = text.as_bytes();
    let token = |at: usize| {
        let byte = bytes.get(at);
        byte.is_some_and(|b| b.is_ascii_alphanumeric() || b"+-.".contains(b))
    };
    let (mut at, mut in_string) = (0, false);
    let mut outside = |to: usize| {
        while at < to {
            match bytes[at] {
                b'\\' => at += 1,
                b'"' => in_string = !in_string,
                _ => {}
            }
            at += 1;
        }
        !in_string
    };
    let mut whole: Vec<Place> = Vec::new();
    for place in places {
        let mut new = *place;
        let (starts, ends) = (outside(new.from), outside(new.to));
        new.bare = starts && ends;
        if new.bare {
            while new.from > 0 && token(new.from - 1) {
                new.from -= 1;
            }
            while token(new.to) {
                new.to += 1;
            }
        }
        match whole.last_mut() {
            Some(last) if new.from < last.to || (new.from == last.to && new.bare && last.bare) => {
                last.from = last.from.min(new.from);
                last.to = last.to.max(new.to);
                last.bare &= new.bare;
            }
            _ => whole.push(new),
        }
    }
    whole
}

/// One pass over `text`. Overlapping secrets are one place, and a place always
/// covers whole escapes, so no half of one is left.
fn find(text: &str, needles: &HashMap<char, Vec<&str>>) -> Vec<Place> {
    let mut places = Vec::new();
    let place = |(from, to)| Place {
        from,
        to,
        bare: false,
    };
    let (mut start, mut end, mut decoded) = (0, 0, None);
    let mut hit: Option<(usize, usize)> = None;
    for (at, raw) in text.char_indices() {
        if hit.is_some_and(|(_, to)| at >= to) {
            places.extend(hit.take().map(place));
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
    places.extend(hit.map(place));
    places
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

    // trace:STORY-3966 | ai:claude
    #[test]
    fn story3966_a_secret_across_json_structure_leaves_whole_and_changes_nothing_else() {
        let key = r#"{"type":"service_account","private_key":"abc-1234"}"#;
        let check = |text: &str, secrets: &[&str], want: &str, places: u64| {
            assert!(is_json(want), "{want}");
            assert_eq!(redact(text, secrets), (want.to_owned(), places), "{text}");
        };
        let nested = format!(r#"{{"evidence":{key}, "n":1}}"#);
        let clean = r#"{"evidence":"[REDACTED]", "n":1}"#;
        // Also when a string inside the secret is a secret of its own.
        for secrets in [&[key][..], &[key, "abc-1234"], &["service_account", key]] {
            check(key, secrets, r#""[REDACTED]""#, 1);
            check(&nested, secrets, clean, 1);
        }
        check("[1234,5678]", &["1234,5678"], r#"["[REDACTED]"]"#, 1);
        // Widened to whole numbers; two places in one number are one.
        let wide = r#"["[REDACTED]", 7]"#;
        check("[91234,56789, 7]", &["1234,5678"], wide, 1);
        check("[-1234.5678e1]", &["1234", "5678"], r#"["[REDACTED]"]"#, 1);
        check("[1234,5678]", &["1234,", "5678"], r#"["[REDACTED]"]"#, 1);
        // Equal keys, order, spacing and long numbers stay as they were.
        check(
            r#"{"z-aaaa":1, "z-bbbb":2,"a":0.12345678901234567890123,"p":8080,"b":1e999}"#,
            &["aaaa", "bbbb", "8080"],
            r#"{"z-[REDACTED]":1, "z-[REDACTED]":2,"a":0.12345678901234567890123,"p":"[REDACTED]","b":1e999}"#,
            3,
        );
        // No JSON is possible: the plain marks stay, never the secret.
        let plain = |text: &str, secrets: &[&str], want: &str, places: u64| {
            assert_eq!(redact(text, secrets), (want.to_owned(), places), "{text}");
        };
        plain(r#"{"a":1234}"#, &[r#""a":1234"#], "{[REDACTED]}", 1);
        let (text, across) = (r#"["foo-",129999]"#, r#"foo-",12"#);
        plain(text, &[across, "9999"], r#"["[REDACTED][REDACTED]]"#, 2);
    }
}
