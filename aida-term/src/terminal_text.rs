//! Cleaning of untrusted text before it is shown in a terminal.

/// Strip ANSI/VT escape sequences (`\x1b[...`, `\x1b]...`, `\x1b(...)`, `\x1b<c>`,
/// and 8-bit CSI `\u{9b}...`) plus all C0/C1 control characters (`\x00`..`\x1f`
/// except `\n` and `\t` when `allow_newlines` is true, and `\x7f`..`\x9f`), plus
/// bidirectional override characters (`U+202A`..`U+202E`, `U+2066`..`U+2069`),
/// expanding `\t` to 4 spaces. Guarantees untrusted repo or LLM strings cannot
/// inject terminal escape codes.
// trace:STORY-3283 | ai:antigravity
// trace:TASK-HOME-2178 | ai:claude
pub fn sanitize_terminal_text(raw: &str, allow_newlines: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        chars.next();
                        if ('\x40'..='\x7e').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') | Some('P') | Some('X') | Some('^') | Some('_') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' || nc == '\u{9c}' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(') | Some(')') | Some('*') | Some('+') | Some('-') | Some('.')
                | Some('/') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\u{9b}' {
            while let Some(&nc) = chars.peek() {
                chars.next();
                if ('\x40'..='\x7e').contains(&nc) {
                    break;
                }
            }
            continue;
        }
        if c == '\r' {
            continue;
        }
        if c == '\n' {
            if allow_newlines {
                out.push('\n');
            } else {
                out.push(' ');
            }
            continue;
        }
        if c == '\t' {
            if allow_newlines {
                out.push_str("    ");
            } else {
                out.push(' ');
            }
            continue;
        }
        let code = c as u32;
        if c.is_control()
            || (0x7f..=0x9f).contains(&code)
            || (0x202a..=0x202e).contains(&code)
            || (0x2066..=0x2069).contains(&code)
        {
            continue;
        }
        out.push(c);
    }
    out
}

/// Make serialized JSON safe to show in a terminal line. serde_json already
/// escapes U+0000..U+001F; this also writes U+007F..U+009F and the direction
/// characters as `\uXXXX`. In valid JSON they can only stand inside a string,
/// so the result parses to the same value.
// trace:BUG-3072 | ai:claude
pub fn escape_json_for_terminal(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c as u32 {
            0x7f..=0x9f | 0x202a..=0x202e | 0x2066..=0x2069 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:BUG-3072 | ai:claude
    #[test]
    fn bug_3072_json_for_terminal_escapes_each_class_and_parses_back() {
        let value = serde_json::json!({
            "why": "a\nWAKE\u{1b}[2J\u{7f}\u{80}\u{9b}\u{9f}\u{202a}\u{202e}\u{2066}\u{2069} ⏸ → ü",
        });
        let json = serde_json::to_string(&value).unwrap();
        let shown = escape_json_for_terminal(&json);
        for raw in ['\n', '\u{1b}', '\u{7f}', '\u{80}', '\u{9b}', '\u{9f}'] {
            assert!(!shown.contains(raw), "{shown:?}");
        }
        for raw in ['\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}'] {
            assert!(!shown.contains(raw), "{shown:?}");
        }
        let escaped = [
            "007f", "0080", "009b", "009f", "202a", "202e", "2066", "2069",
        ];
        let escaped: String = escaped.iter().map(|h| format!("\\u{h}")).collect();
        assert!(shown.contains(&format!("{escaped} ⏸ → ü")), "{shown:?}");
        let back: serde_json::Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(back, value);
        assert_eq!(
            escape_json_for_terminal(r#"{"a":"⏸ → ü"}"#),
            r#"{"a":"⏸ → ü"}"#
        );
    }

    // trace:STORY-3283 | ai:antigravity
    #[test]
    fn story3283_ansi_osc_csi_injection_stripped() {
        let hostile =
            "bad\x1b[2J\x1b]52;c;aGVsbG8=\x07\u{9b}31m\x00\x08\x7f\u{202e}text\tline\nnext";
        let single = sanitize_terminal_text(hostile, false);
        assert_eq!(single, "badtext line next");
        assert!(!single.contains('\x1b') && !single.contains('\u{9b}'));

        let multi = sanitize_terminal_text(hostile, true);
        assert_eq!(multi, "badtext    line\nnext");
    }

    #[test]
    fn every_escape_family_is_stripped_up_to_its_own_end() {
        let strings = "\x1bPt\x1b\\ \x1bXt\x1b\\ \x1b^t\x1b\\ \x1b_t\x1b\\ \x1b]t\u{9c}";
        let others = "\x1b(0 \x1b)0 \x1b*0 \x1b+0 \x1b-0 \x1b.0 \x1b/0 \x1bc \r \u{80}\u{9f}";
        let bidi = "\u{202a} \u{202b} \u{202c} \u{202d} \u{2066} \u{2067} \u{2068} \u{2069}";
        for escape in [strings, others, bidi].join(" ").split(' ') {
            assert_eq!(sanitize_terminal_text(&format!("a{escape}b"), false), "ab");
        }
        assert_eq!(sanitize_terminal_text("ab\x1b", false), "ab");
    }
}
