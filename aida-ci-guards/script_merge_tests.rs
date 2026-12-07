use regex::{Captures, Regex};
use std::{collections::VecDeque, fs, path::Path, process::Command};
const RELEASE: &str = "scripts/release.sh";
// trace:TASK-4274 | ai:codex
// Line-based guard. It cannot resolve variable-built commands or aliases.
fn scan(path: &str, source: &str) -> Result<(), String> {
    let shell = Regex::new(r#"<<<|<<(-?)[ \t]*('[^']+'|"[^"]+"|\\?\w+)|'[ \t]*'|"[ \t]*"|(\\.|'[^']+'|"(?:\\.|[^"\\])+")|((?:^|[\s;&|()])#.*)|(['"]).*$"#).unwrap();
    let merge = Regex::new(r#"(?:^|[;&|(])[ \t]*(?:(?:if|!|then|elif|else|do|while|until|\{|[A-Za-z_]\w*=[^\s;&|()]*)[ \t]+)*(?:timeout[ \t]+[0-9][\w.]*[ \t]+)?(gh[ \t]+pr|glab[ \t]+mr)[ \t]+merge([^\s;&|()<>]*)([ \t]+[^;&|()]*)?"#).unwrap();
    let pin = Regex::new(r#"(?:^|\s)--match-head-commit(?:\s+|=)[^\s<>'"\-]"#).unwrap();
    let squash = Regex::new(r"(?:^|\s)--squash(?:\s|$)").unwrap();
    let expansion = Regex::new(r"\\.|\$\(([^)]*)\)").unwrap();
    let mut docs = VecDeque::<(String, bool, bool)>::new();
    let (mut released, mut quote) = (path != RELEASE, ' ');
    let advice = "use aida pr ship or aida pr train";
    let mut lines = source.lines().enumerate();
    while let Some((line, first)) = lines.next() {
        let mut logical = format!("{quote}{first}");
        quote = ' ';
        while let Some(joined) = logical.strip_suffix('\\') {
            logical = format!("{joined}{}", lines.next().map_or("", |(_, next)| next));
        }
        let code = match docs.front() {
            Some((end, _, tabs))
                if first == end || (*tabs && first.trim_start_matches('\t') == end) =>
            {
                docs.pop_front();
                continue;
            }
            Some((_, true, _)) => continue,
            Some(_) => expansion
                .captures_iter(&logical)
                .filter_map(|m| Some(m.get(1)?.as_str()))
                .collect(),
            None if path == "Makefile" && !first.starts_with('\t') => continue,
            None => {
                let code = logical.trim_start();
                vec![code.trim_start_matches(|c| path == "Makefile" && "@-+".contains(c))]
            }
        };
        for code in code {
            let masked = shell.replace_all(code, |m: &Captures| {
                if let Some(end) = m.get(2) {
                    let delimiter = end.as_str().trim_matches(['\'', '"', '\\']);
                    docs.push_back((delimiter.into(), delimiter != end.as_str(), &m[1] == "-"));
                }
                quote = m.get(5).map_or(quote, |q| q.as_str().as_bytes()[0] as char);
                m.get(3)
                    .map_or_else(|| m.get(4).map_or("<", |_| " "), |_| "Q")
            });
            for m in merge.captures_iter(&masked).filter(|m| m[2].is_empty()) {
                let args = m.get(3).map_or("", |m| m.as_str());
                let pinned = m[1].starts_with("gh") && squash.is_match(args) && pin.is_match(args);
                if released || !pinned {
                    return Err(format!("{path}:{}: {advice}", line + 1));
                }
                released = true;
            }
        }
    }
    let missing = format!("{path}:1: remove release exception. {advice}");
    released.then_some(()).ok_or(missing)
}
#[test]
fn script_merge_scan() {
    let script = "scripts/sub/test.sh";
    #[rustfmt::skip]
    let cases = [
        (script, "if ! X=1 timeout 2 glab  mr merge 1", false),
        ("Makefile", "\t@-gh pr merge 1", false),
        (script, "true && gh \\\n pr merge 1", false),
        (script, "cat <<EOF\n$(gh pr merge 1)\nEOF", false),
        (RELEASE, "gh pr merge 1 --squash --match-head-commit 123; gh pr merge 2", false),
        (RELEASE, "gh pr merge 1 --squash --match-head-commit --delete-branch", false),
        (RELEASE, "", false),
        (script, "# gh pr merge 1\necho \"gh pr merge 1\ngh pr merge 1\"\ncat <<EOF\ngh pr merge 1\n$(echo '; gh pr merge 1')\nEOF", true),
    ];
    for (path, source, passes) in cases {
        assert_eq!(scan(path, source).is_ok(), passes, "{path}: {source}");
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    // Lane jobs have a Git-materialized snapshot without repository metadata.
    let inventory = r#"test -f scripts/release.sh || { echo 'scripts/release.sh:1: remove the exception and use aida pr ship or aida pr train' >&2; exit 1; }
    if test -e .git || test -z "${AIDA_HEADLESS_LANE:-}"; then
        exec git ls-files --error-unmatch -z -- ':(glob)scripts/**/*.sh' Makefile scripts/release.sh
    fi
    find Makefile scripts ! -type d \( -path Makefile -o -name '*.sh' \) -print0"#;
    let mut command = Command::new("sh");
    command.current_dir(&root).args(["-ec", inventory]);
    let files = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&files.stderr);
    assert!(files.status.success(), "{stderr}");
    let paths = std::str::from_utf8(&files.stdout).unwrap();
    for path in paths.split_terminator('\0') {
        let source = fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(scan(path, &source), Ok(()));
    }
}
