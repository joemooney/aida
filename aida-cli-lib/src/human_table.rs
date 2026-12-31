// trace:STORY-4483 | ai:codex
use unicode_width::UnicodeWidthStr;

pub(crate) fn use_table(
    pin: Option<aida_term::output_format::OutputFormat>,
    agent_env: Option<&str>,
    is_terminal: bool,
) -> bool {
    is_terminal && !aida_term::output_format::resolve_agent_mode(pin, agent_env, is_terminal)
}

pub(crate) fn clean(s: &str) -> String {
    s.replace(char::is_control, " ")
}

pub(crate) fn cut(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let full = |&(i, c): &(usize, char)| s[..i + c.len_utf8()].width() >= width;
    let end = s.char_indices().find(full).unwrap().0;
    format!("{}…", &s[..end])
}

pub(crate) fn wrap(text: &str, width: usize, limit: usize) -> (Vec<String>, bool) {
    assert!(width >= 2 && limit > 0);
    let cleaned = clean(text);
    let mut rest = cleaned.as_str();
    let mut lines = Vec::new();
    loop {
        let overflow = rest
            .char_indices()
            .find(|&(i, c)| rest[..i + c.len_utf8()].width() > width);
        let Some((end, _)) = overflow else {
            lines.push(rest.to_owned());
            return (lines, false);
        };
        if lines.len() + 1 == limit {
            lines.push(cut(rest, width));
            return (lines, true);
        }
        let split = if rest[end..].starts_with(' ') {
            end
        } else {
            rest[..end].rfind(' ').filter(|&i| i > 0).unwrap_or(end)
        };
        lines.push(rest[..split].to_owned());
        rest = rest[split..].strip_prefix(' ').unwrap_or(&rest[split..]);
    }
}

#[test]
fn story_4483_wrap() {
    let (lines, cut) = wrap(&"word ".repeat(320), 82, 4);
    assert_eq!(lines.len(), 4);
    assert!(cut && lines[3].ends_with('…'));
    assert!(lines.iter().all(|s| s.width() <= 82));
    assert_eq!(wrap("a\nb\x1bc", 82, 4), (vec!["a b c".into()], false));
    let word = wrap(&"x".repeat(200), 82, 4).0;
    assert_eq!(word.len(), 3);
    assert_eq!(word.concat(), "x".repeat(200));
    assert_eq!(wrap("界界界", 4, 4).0, ["界界", "界"]);
}

struct Column {
    index: usize,
    cells: Vec<String>,
    width: usize,
    drop: Option<usize>,
}

// Return the retained column indices alongside the lines for overflow notes.
// trace:STORY-4551 | ai:codex
pub(crate) fn render<'a>(
    columns: impl Iterator<Item = (usize, &'a str, Option<usize>)>,
    rows: &[Vec<String>],
    width: usize,
) -> (Vec<String>, Vec<usize>) {
    let mut cols: Vec<_> = columns
        .map(|(i, title, drop)| {
            let mut cells = vec![clean(title)];
            for row in rows {
                cells.push(clean(row.get(i).map_or("", String::as_str)));
            }
            let width = cells.iter().map(|s| s.width()).max().unwrap();
            Column {
                index: i,
                cells,
                width,
                drop,
            }
        })
        .collect();
    let mut total = 1 + cols.iter().map(|c| c.width + 3).sum::<usize>();
    while total > width {
        let drop = cols.iter().filter_map(|c| c.drop).min();
        let widest = cols.iter().enumerate().max_by_key(|(_, c)| c.width);
        if let Some(i) = cols.iter().position(|c| c.drop.is_some() && c.drop == drop) {
            total -= cols.remove(i).width + 3;
        } else if let Some((i, _)) = widest.filter(|(_, c)| c.width > 4) {
            cols[i].width -= 1;
            total -= 1;
        } else {
            let mut lines = Vec::new();
            for r in 1..=rows.len() {
                for c in &cols {
                    lines.push(cut(&format!("{}: {}", c.cells[0], c.cells[r]), width));
                }
            }
            return (lines, cols.iter().map(|c| c.index).collect());
        }
    }
    let bars: Vec<_> = cols.iter().map(|c| "─".repeat(c.width + 2)).collect();
    let mut lines = vec![format!("╭{}╮", bars.join("┬"))];
    for r in 0..=rows.len() {
        let mut line = String::from("│");
        for c in &cols {
            let value = cut(&c.cells[r], c.width);
            let pad = " ".repeat(c.width - value.width());
            line.push_str(&format!(" {value}{pad} │"));
        }
        lines.push(line);
        if r == 0 {
            lines.push(format!("├{}┤", bars.join("┼")));
        }
    }
    lines.push(format!("╰{}╯", bars.join("┴")));
    (lines, cols.iter().map(|c| c.index).collect())
}

#[test]
fn story_4483_wide_and_controls() {
    let row = vec!["界\n\t\x1b[31m".to_string()];
    let (lines, _) = render(std::iter::once((0, "A", None)), &[row], 20);
    assert_eq!(lines[1], "│ A         │");
    assert_eq!(lines[3], "│ 界   [31m │");
}
