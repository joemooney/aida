// trace:TASK-4385 | ai:codex

/// One parsed line of a unified file diff.
pub(crate) struct PrDiffRow {
    pub(crate) old_line: Option<usize>,
    pub(crate) new_line: Option<usize>,
}

/// Parse unified `git diff` output into structured rows with exact 1-based line numbers.
// trace:STORY-b6b1278890774ef993d2ebc327862470-913 | ai:antigravity
pub(crate) fn parse_unified_diff_rows(diff_text: &str) -> Vec<PrDiffRow> {
    let mut rows = Vec::new();
    let mut old_ln = 0usize;
    let mut new_ln = 0usize;
    let mut in_hunk = false;

    for line in diff_text.lines() {
        if line.starts_with("@@ ") {
            if let Some((o, n)) = parse_hunk_header_starts(line) {
                old_ln = o;
                new_ln = n;
                in_hunk = true;
                rows.push(PrDiffRow {
                    old_line: None,
                    new_line: None,
                });
                continue;
            }
        }
        // A file that became a link has a second section, with its own header.
        in_hunk &= !line.starts_with("diff --git ");
        if !in_hunk {
            continue;
        }
        if line.starts_with('+') {
            rows.push(PrDiffRow {
                old_line: None,
                new_line: Some(new_ln),
            });
            new_ln += 1;
        } else if line.starts_with('-') {
            rows.push(PrDiffRow {
                old_line: Some(old_ln),
                new_line: None,
            });
            old_ln += 1;
        } else if line.starts_with(' ') {
            rows.push(PrDiffRow {
                old_line: Some(old_ln),
                new_line: Some(new_ln),
            });
            old_ln += 1;
            new_ln += 1;
        } else if line.starts_with('\\') {
            rows.push(PrDiffRow {
                old_line: None,
                new_line: None,
            });
        }
    }
    rows
}

fn parse_hunk_header_starts(header: &str) -> Option<(usize, usize)> {
    // Format: `@@ -<old_start>[,<old_len>] +<new_start>[,<new_len>] @@...`
    let after = header.strip_prefix("@@ -")?;
    let (old_part, rest) = after.split_once(" +")?;
    let new_part = rest.split_once(" @@")?.0;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:TASK-4385 | ai:codex
    #[test]
    fn review_diff_rows_reset_at_each_file_section() {
        let diff = "\
diff --git a/file b/file
--- a/file
+++ b/file
@@ -3,2 +5,2 @@
-old
+new
 context
@@ -10 +20 @@
-old again
+new again
diff --git a/other b/other
--- a/other
+++ b/other
@@ -1 +2 @@
 other context";
        let numbers: Vec<_> = parse_unified_diff_rows(diff)
            .into_iter()
            .map(|row| (row.old_line, row.new_line))
            .collect();
        assert_eq!(
            numbers,
            [
                (None, None),
                (Some(3), None),
                (None, Some(5)),
                (Some(4), Some(6)),
                (None, None),
                (Some(10), None),
                (None, Some(20)),
                (None, None),
                (Some(1), Some(2)),
            ]
        );
    }
}
