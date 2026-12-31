// trace:BUG-3151 | ai:codex
use sha2::{Digest, Sha256};

const OPEN: &str = "<!-- aida-lane-text sha=";
const CLOSE: &str = "<!-- /aida-lane-text -->";
const GATE: &str = "<!-- aida-fast-gate -->";
type Outcome = Option<String>;

fn checksum(text: &str) -> String {
    let lf = text.replace("\r\n", "\n");
    let mut lines: Vec<_> = lf.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let normalized = lines
        .into_iter()
        .skip_while(|line| line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    format!("{:x}", Sha256::digest(normalized))[..12].to_owned()
}

fn opening(line: &str) -> Option<&str> {
    line.strip_prefix(OPEN)?.strip_suffix(" -->")
}

pub(crate) fn visible(body: &str) -> String {
    body.split_inclusive('\n')
        .filter(|line| !matches!(line.trim_end(), CLOSE) && opening(line.trim_end()).is_none())
        .collect()
}

pub(crate) fn replace(old: &str, text: &str, round: bool) -> Outcome {
    let escape = regex::Regex::new(r"(?i)<!--\s*/?\s*aida-").unwrap();
    let bare = regex::Regex::new(r"(?im)^([^\S\n]*)fast_gate[^\S\n]*=").unwrap();
    let text = escape.replace_all(text, "<!-- (aida-");
    let text = bare.replace_all(&text, "${1}fast_gate =");
    let sha = checksum(&text);
    let block = format!("{OPEN}{sha} -->\n{text}\n{CLOSE}");
    if !round {
        return Some(block);
    }

    let mut start = None;
    let mut valid = None;
    let mut count = 0;
    let mut offset = 0;
    for raw in old.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some(hash) = opening(line) {
            count += 1;
            start = Some((offset, offset + raw.len(), hash));
        } else if line == CLOSE {
            count += 1;
            if let Some((from, content, hash)) = start.take() {
                if checksum(&old[content..offset]) == hash {
                    valid = Some((from, offset + line.len(), hash));
                }
            }
        }
        offset += raw.len();
    }
    if let Some((from, to, hash)) = valid {
        if count == 2 || old[..from].trim_end().ends_with("## Repair round") {
            return (hash != sha).then(|| format!("{}{block}{}", &old[..from], &old[to..]));
        }
    }
    let at = old.find(GATE).unwrap_or(old.len());
    let (before, after) = old.split_at(at);
    Some(format!("{before}\n\n## Repair round\n\n{block}\n\n{after}"))
}
