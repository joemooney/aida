//! STORY-2894 S1: the generated files the merge train may regenerate at its
//! tip, and the checks on the one regeneration commit it writes. The
//! regeneration commands come from the host-embedded `REGISTRY` in
//! `scripts/repair-generated.py` (a ratchet test keeps both tables equal);
//! train eligibility comes only from this host-compiled table, on the
//! protected floor. Approval coverage is unchanged in S1.
// mandate-gate
// trace:TASK-3963 | ai:claude

use crate::gate::mandate_gates::{touches_gates, ProtectedPaths};

/// How an output relates to its inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrainClass {
    /// Every byte is generator output.
    Derived,
    /// The generator owns the rows; each row carries reviewed policy.
    KeyedLedger,
}

pub(crate) struct TrainEntry {
    pub name: &'static str,
    pub outputs: &'static [&'static str],
    pub inputs: &'static [&'static str],
    pub argv: &'static [&'static str],
    /// The generator's own files. The train runs the base's copy; a car that
    /// changes one disables the entry for that train.
    pub generators: &'static [&'static str],
    pub class: TrainClass,
    /// The train runs it. `cli-help` needs a cargo build (S3 decides).
    pub train_run: bool,
}

pub(crate) const TRAIN_GENERATED: &[TrainEntry] = &[
    TrainEntry {
        name: "showcase-search",
        outputs: &["docs/showcase/search-data.js"],
        inputs: &["docs/", "aida-core/templates/.aida/discipline/"],
        argv: &["python3", "docs/showcase/build.py"],
        generators: &["docs/showcase/build.py"],
        class: TrainClass::Derived,
        train_run: true,
    },
    TrainEntry {
        name: "store-writers",
        outputs: &["scripts/store-writers.toml"],
        inputs: &["**/*.rs", "scripts/", "aida-core/templates/", "hooks/", ".githooks/"],
        argv: &["python3", "scripts/check-store-writers.py", "--regenerate"],
        generators: &["scripts/check-store-writers.py"],
        class: TrainClass::KeyedLedger,
        train_run: true,
    },
    TrainEntry {
        name: "cli-help",
        outputs: &["aida-cli-lib/src/tests/golden/cli_help_snapshot.txt"],
        inputs: &["aida-cli-lib/src/", "Cargo.toml", "Cargo.lock"],
        argv: &[
            "env", "AIDA_UPDATE_SNAPSHOTS=1", "cargo", "test", "--locked", "--profile", "agent",
            "-p", "aida-cli-lib", "--lib", "--", "--exact",
            "command_registry::story_1728_command_registry_tests::help_surface_matches_golden_snapshot",
        ],
        generators: &["aida-cli-lib/src/", "Cargo.toml", "Cargo.lock"],
        class: TrainClass::Derived,
        train_run: false,
    },
];

pub(crate) const REGEN_SUBJECT: &str = "[AI:aida-train] chore(train): regenerate generated files";
pub(crate) const REGEN_BLOCK: &str = "aida-train-regenerated:";

/// One output in the driver's `train` report (sha256 before and after).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RegenOutput {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RegenEntry {
    pub name: String,
    pub argv: Vec<String>,
    pub status: i32,
    pub outputs: Vec<RegenOutput>,
}

/// The train's regeneration commit on top of its last car (journaled).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RegenCommit {
    pub commit: String,
    pub report: Vec<RegenEntry>,
}

/// The entries the train may run. An entry whose output the effective
/// protected set covers is disabled with a warning, never widened.
pub(crate) fn runnable(protected: &ProtectedPaths) -> (Vec<&'static TrainEntry>, Vec<String>) {
    let mut warnings = Vec::new();
    let entries = TRAIN_GENERATED
        .iter()
        .filter(|e| e.train_run)
        .filter(|e| {
            let outputs: Vec<String> = e.outputs.iter().map(|p| p.to_string()).collect();
            let hit = touches_gates(&outputs, protected);
            if let Some(hit) = &hit {
                warnings.push(format!(
                    "train regeneration of {} disabled: {} is protected by `{}`",
                    e.name, hit.path, hit.entry
                ));
            }
            hit.is_none()
        })
        .collect();
    (entries, warnings)
}

fn input_matches(pattern: &str, path: &str) -> bool {
    match pattern.strip_prefix("**/*") {
        Some(suffix) => path.ends_with(suffix),
        None if pattern.ends_with('/') => path.starts_with(pattern),
        None => path == pattern,
    }
}

/// The entries whose generator no car changes. Generators always run from
/// the train base; a car that edits one keeps that entry's strict check.
pub(crate) fn base_trusted(
    entries: &[&'static TrainEntry],
    car_paths: &[Vec<String>],
) -> (Vec<&'static TrainEntry>, Vec<String>) {
    let mut warnings = Vec::new();
    let trusted = entries
        .iter()
        .copied()
        .filter(|e| {
            let changed = car_paths
                .iter()
                .flatten()
                .find(|p| e.generators.iter().any(|g| input_matches(g, p)));
            if let Some(path) = changed {
                warnings.push(format!(
                    "train regeneration of {} disabled: a car changes its generator {path}",
                    e.name
                ));
            }
            changed.is_none()
        })
        .collect();
    (trusted, warnings)
}

/// A refusal reason as one bounded line, for the journal and PR body.
pub(crate) fn refusal_line(why: &str) -> String {
    let line = why.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(400) {
        Some((at, _)) => format!("{}...", &line[..at]),
        None => line,
    }
}

/// The keyed-ledger entry, unless the effective protected set disables it.
// trace:TASK-3966 | ai:claude
pub(crate) fn ledger_entry(protected: &ProtectedPaths) -> Option<&'static TrainEntry> {
    let (entries, _) = runnable(protected);
    entries
        .into_iter()
        .find(|e| e.class == TrainClass::KeyedLedger)
}

/// What a train may leave to its regeneration, as [`runnable`] leaves it
/// enabled: the keyed ledger's row merge (E2) and the derived outputs (E1).
// trace:TASK-3973 | ai:claude
#[derive(Clone, Copy, Default)]
pub(crate) struct Tolerance {
    pub ledger: Option<&'static TrainEntry>,
    /// Bit `i`: `TRAIN_GENERATED[i]` is an enabled `Derived` entry.
    derived: u64,
}

impl Tolerance {
    pub(crate) fn of(protected: &ProtectedPaths) -> Self {
        let (entries, _) = runnable(protected);
        let derived = TRAIN_GENERATED
            .iter()
            .enumerate()
            .filter(|(_, e)| e.class == TrainClass::Derived)
            .filter(|(_, e)| entries.iter().any(|r| r.name == e.name))
            .fold(0, |mask, (i, _)| mask | 1 << i);
        Self {
            ledger: ledger_entry(protected),
            derived,
        }
    }

    /// E1 off: every derived output is judged strictly.
    pub(crate) fn strict(self) -> Self {
        Self { derived: 0, ..self }
    }
}

impl From<Option<&'static TrainEntry>> for Tolerance {
    fn from(ledger: Option<&'static TrainEntry>) -> Self {
        Self { ledger, derived: 0 }
    }
}

fn generated(p: &String) -> bool {
    TRAIN_GENERATED
        .iter()
        .any(|e| e.outputs.contains(&p.as_str()))
}

/// E1: the enabled derived outputs a member's own diff (`paths`) changes and
/// may leave to the train's regeneration: the member does not change that
/// entry's generator, and changes something outside the generated outputs.
/// Empty: the strict check stands. The caller also requires each path to be
/// a regular 100644 file at the fork, the tip and the head.
// trace:TASK-3973 | ai:claude
pub(crate) fn derived_excluded(tolerance: Tolerance, paths: &[String]) -> Vec<&'static str> {
    if !paths.iter().any(|p| !generated(p)) {
        return Vec::new();
    }
    TRAIN_GENERATED
        .iter()
        .enumerate()
        .filter(|(i, _)| tolerance.derived >> i & 1 == 1)
        .filter(|(_, e)| {
            !paths
                .iter()
                .any(|p| e.generators.iter().any(|g| input_matches(g, p)))
        })
        .flat_map(|(_, e)| e.outputs.iter().copied())
        .filter(|o| paths.iter().any(|p| p == o))
        .collect()
}

/// A member whose own diff (`paths`) may be row-merged (E2): it changes the
/// ledger, not the ledger's generator, and something outside the generated
/// outputs. Anything else keeps the strict check. trace:TASK-3966 | ai:claude
pub(crate) fn ledger_member(entry: &TrainEntry, paths: &[String]) -> bool {
    entry.outputs == [LEDGER]
        && paths.iter().any(|p| p == LEDGER)
        && !paths
            .iter()
            .any(|p| entry.generators.iter().any(|g| input_matches(g, p)))
        && paths.iter().any(|p| !generated(p))
}

/// Entries to run: those whose inputs two or more cars touched, and those
/// whose output a car row-merged (`row_merged`).
pub(crate) fn select(
    entries: &[&'static TrainEntry],
    car_paths: &[Vec<String>],
    row_merged: &[String],
) -> Vec<&'static str> {
    entries
        .iter()
        .filter(|e| {
            let touched = |paths: &Vec<String>| {
                paths
                    .iter()
                    .any(|p| e.inputs.iter().any(|i| input_matches(i, p)))
            };
            car_paths.iter().filter(|paths| touched(paths)).count() >= 2
                || row_merged.iter().any(|p| e.outputs.contains(&p.as_str()))
        })
        .map(|e| e.name)
        .collect()
}

/// The report covers exactly `selected`, with the table's argv and outputs.
pub(crate) fn check_report(selected: &[&str], report: &[RegenEntry]) -> Result<(), String> {
    let names: Vec<&str> = report.iter().map(|e| e.name.as_str()).collect();
    if names != selected {
        return Err(format!(
            "regeneration report names {names:?}, expected {selected:?}"
        ));
    }
    for got in report {
        let want = TRAIN_GENERATED
            .iter()
            .find(|e| e.name == got.name && e.train_run);
        let paths: Vec<&str> = got.outputs.iter().map(|o| o.path.as_str()).collect();
        match want {
            Some(w) if got.status == 0 && got.argv == w.argv && paths == w.outputs => {}
            _ => {
                return Err(format!(
                    "regeneration report entry {} is not canonical",
                    got.name
                ))
            }
        }
    }
    Ok(())
}

/// The outputs whose bytes changed, in report order.
pub(crate) fn changed(report: &[RegenEntry]) -> Vec<(&RegenEntry, &RegenOutput)> {
    report
        .iter()
        .flat_map(|e| e.outputs.iter().map(move |o| (e, o)))
        .filter(|(_, o)| o.before != o.after)
        .collect()
}

fn hash(h: &Option<String>) -> &str {
    h.as_deref().unwrap_or("absent")
}

/// The canonical regeneration commit message. No `(ID)`: it completes nothing.
pub(crate) fn regen_message(report: &[RegenEntry]) -> String {
    let mut trailers = Vec::new();
    let mut commands = Vec::new();
    for (e, o) in changed(report) {
        let (b, a) = (hash(&o.before), hash(&o.after));
        trailers.push(format!(
            "Aida-Train-Regenerated: {} {} {b} -> {a}",
            e.name, o.path
        ));
        let command = format!("Aida-Train-Regen-Command: {} {}", e.name, e.argv.join(" "));
        if !commands.contains(&command) {
            commands.push(command);
        }
    }
    trailers.extend(commands);
    format!("{REGEN_SUBJECT}\n\n{}\n", trailers.join("\n"))
}

/// The train PR body block recording each regenerated output.
pub(crate) fn pr_body_block(regen: &RegenCommit) -> String {
    let mut s = format!("{REGEN_BLOCK} {}\n", regen.commit);
    for (e, o) in changed(&regen.report) {
        let (b, a) = (hash(&o.before), hash(&o.after));
        s.push_str(&format!(
            "- {} `{}` {b} -> {a} (`{}`)\n",
            e.name,
            o.path,
            e.argv.join(" ")
        ));
    }
    s
}

/// `verify_structure`'s check of the trailing regeneration commit, given its
/// message and the paths it changes relative to the last car. Runs no
/// generator.
pub(crate) fn verify_regen(
    message: &str,
    touched: &[String],
    regen: &RegenCommit,
) -> Result<(), String> {
    let selected: Vec<&str> = regen.report.iter().map(|e| e.name.as_str()).collect();
    check_report(&selected, &regen.report)?;
    if message.trim_end() != regen_message(&regen.report).trim_end() {
        return Err("train regeneration commit message changed".to_string());
    }
    let mut want: Vec<String> = changed(&regen.report)
        .iter()
        .map(|(_, o)| o.path.clone())
        .collect();
    let mut got = touched.to_vec();
    want.sort();
    got.sort();
    if want.is_empty() || got != want {
        return Err(format!(
            "train regeneration commit touches {got:?}, expected {want:?}"
        ));
    }
    Ok(())
}

/// The keyed-ledger output (E2). trace:TASK-3966 | ai:claude
pub(crate) const LEDGER: &str = "scripts/store-writers.toml";
/// Its row tables, in file order, with each table's key field.
const LEDGER_TABLES: &[(&str, &str)] = &[
    ("writer", "id"),
    ("operation", "id"),
    ("mediated_route", "operation"),
];
/// The `operation` fields that carry reviewed policy. The generator derives
/// the rest (entrypoints, sites, resolution_note) from the code.
const OPERATION_POLICY: &[&str] = &[
    "disposition",
    "lock",
    "gate",
    "proposed_operation",
    "evidence_tests",
    "blocker",
];

/// E2 post-condition on the regenerated ledger: every reviewed row is kept
/// unchanged (an `operation` row's policy fields), new writer and operation
/// rows start `blocked`, no mediated route is added, and every other
/// top-level key (`version`) is unchanged. trace:TASK-3963 TASK-3966 | ai:claude
pub(crate) fn ledger_violation(before: &str, after: &str) -> Option<String> {
    let (Ok(mut before), Ok(mut after)) =
        (before.parse::<toml::Table>(), after.parse::<toml::Table>())
    else {
        return Some("store-writers inventory does not parse".to_string());
    };
    for (table, key) in LEDGER_TABLES {
        let rows =
            |t: &mut toml::Table| -> Option<std::collections::BTreeMap<String, toml::Value>> {
                match t.remove(*table) {
                    None => Some(Default::default()),
                    Some(toml::Value::Array(rows)) => rows
                        .into_iter()
                        .map(|r| Some((r.get(*key)?.as_str()?.to_string(), r)))
                        .collect(),
                    Some(_) => None,
                }
            };
        let (Some(old), Some(new)) = (rows(&mut before), rows(&mut after)) else {
            return Some(format!(
                "store-writers {table} is not an array of keyed rows"
            ));
        };
        let policy = |r: &toml::Value| -> toml::Value {
            match (*table, r.as_table()) {
                ("operation", Some(t)) => toml::Value::Table(
                    t.iter()
                        .filter(|(k, _)| OPERATION_POLICY.contains(&k.as_str()))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                ),
                _ => r.clone(),
            }
        };
        let blocked =
            |r: &toml::Value| r.get("disposition").and_then(|d| d.as_str()) == Some("blocked");
        let found = old.iter().find_map(|(id, row)| match new.get(id) {
            None => Some(format!("regeneration deleted reviewed {table} row {id}")),
            Some(got) if policy(got) != policy(row) => {
                Some(format!("regeneration changed reviewed row {id} ({table})"))
            }
            _ => None,
        });
        let found = found.or_else(|| {
            new.iter().find_map(|(id, row)| match old.contains_key(id) {
                false if *table == "mediated_route" || !blocked(row) => Some(format!(
                    "regeneration added a non-blocked row {id} ({table})"
                )),
                _ => None,
            })
        });
        if found.is_some() {
            return found;
        }
    }
    (before != after).then(|| "regeneration changed the store-writers header (version)".to_string())
}

/// A ledger row key: table index (0 is the header) and row id.
type RowKey = (usize, String);

/// The ledger in generator form: the header and one line per row, keyed, in
/// file order. `None` unless rendering it gives back exactly `text`.
fn ledger_rows(text: &str) -> Option<Vec<(RowKey, String)>> {
    let start = match text.strip_prefix("writer = [\n") {
        Some(_) => 0,
        None => text.find("\nwriter = [\n")? + 1,
    };
    let mut rows = vec![((0, String::new()), text[..start].to_string())];
    let mut rest = &text[start..];
    for (i, (table, key)) in LEDGER_TABLES.iter().enumerate() {
        let Some(body) = rest.strip_prefix(&format!("{table} = [\n")) else {
            continue;
        };
        let end = if body.starts_with("]\n") {
            0
        } else {
            body.find("\n]\n")? + 1
        };
        for line in body[..end].lines() {
            let row: toml::Table = format!("r = {}", line.trim().strip_suffix(',')?)
                .parse()
                .ok()?;
            let id = row
                .get("r")?
                .get(*key)?
                .as_str()
                .filter(|id| !id.is_empty())?;
            rows.push(((i + 1, id.to_string()), line.to_string()));
        }
        rest = &body[end + 2..];
        rest = rest.strip_prefix('\n').unwrap_or(rest);
    }
    let unique = rows
        .iter()
        .map(|(k, _)| k)
        .collect::<std::collections::HashSet<_>>()
        .len();
    (rest.is_empty() && unique == rows.len() && render(rows.iter().map(|(k, l)| (k, l))) == text)
        .then_some(rows)
}

/// The generator's layout: header, then each non-empty table.
fn render<'a>(rows: impl Iterator<Item = (&'a RowKey, &'a String)>) -> String {
    let mut header = String::new();
    let mut tables = vec![String::new(); LEDGER_TABLES.len()];
    for ((i, _), line) in rows {
        match i.checked_sub(1) {
            None => header.push_str(line),
            Some(t) => tables[t].push_str(&format!("{line}\n")),
        }
    }
    let tables: Vec<String> = LEDGER_TABLES
        .iter()
        .zip(tables)
        .filter(|(_, lines)| !lines.is_empty())
        .map(|((name, _), lines)| format!("{name} = [\n{lines}]\n"))
        .collect();
    header + &tables.join("\n")
}

type Delta = std::collections::BTreeSet<(RowKey, Option<String>, Option<String>)>;

/// The keyed row delta `from` -> `to` (E2's coverage identity).
fn row_delta(from: &[(RowKey, String)], to: &[(RowKey, String)]) -> Delta {
    let (a, b): (
        std::collections::BTreeMap<_, _>,
        std::collections::BTreeMap<_, _>,
    ) = (from.iter().cloned().collect(), to.iter().cloned().collect());
    a.keys()
        .chain(b.keys())
        .filter(|k| a.get(*k) != b.get(*k))
        .map(|k| (k.clone(), a.get(k).cloned(), b.get(k).cloned()))
        .collect()
}

/// Whether the generator sorts table `i` (the header is index 0): it sorts
/// `writer` and `operation` rows by id, and writes `mediated_route` rows in
/// the file order it read them in. trace:TASK-3966 | ai:claude
fn generator_sorts(i: usize) -> bool {
    LEDGER_TABLES
        .get(i.wrapping_sub(1))
        .is_some_and(|(table, _)| *table != "mediated_route")
}

/// The keys of the file-ordered (unsorted) tables, in file order.
fn file_order<'a>(rows: &'a [(RowKey, String)]) -> Vec<&'a RowKey> {
    rows.iter()
        .map(|(k, _)| k)
        .filter(|k| k.0 != 0 && !generator_sorts(k.0))
        .collect()
}

/// E2's row-level 3-way merge of the ledger: each row (and the header) the
/// member changed between `fork` and `head` is applied to `tip`, in the
/// generator's order: `writer` and `operation` rows sorted by id, and
/// `mediated_route` rows kept in the tip's order, with a row the member added
/// placed after the row it follows in the member's file. A row the train also
/// changed is a hand-written conflict. The result must carry exactly the
/// member's row delta and the tip's route order. trace:TASK-3966 | ai:claude
pub(crate) fn ledger_merge(fork: &str, tip: &str, head: &str) -> Result<String, String> {
    let parse =
        |text| ledger_rows(text).ok_or("the store-writers inventory is not in generator form");
    let (f, t, h) = (parse(fork)?, parse(tip)?, parse(head)?);
    let tip_rows: std::collections::BTreeMap<RowKey, String> = t.iter().cloned().collect();
    let mut merged = t.clone();
    for (key, before, after) in row_delta(&f, &h) {
        if tip_rows.get(&key) != before.as_ref() {
            return Err(format!(
                "an earlier change also edits store-writers row `{}`",
                key.1
            ));
        }
        let at = merged.iter().position(|(k, _)| *k == key);
        match (at, after) {
            (Some(i), Some(line)) => merged[i].1 = line,
            (Some(i), None) => {
                merged.remove(i);
            }
            (None, Some(line)) => {
                // A file-ordered row goes after the nearest row of its table
                // that precedes it in the member's file and is still present,
                // else first. The sort below groups tables and orders the
                // sorted ones, so their rows can go anywhere.
                let pos = match generator_sorts(key.0) {
                    true => merged.len(),
                    false => h
                        .iter()
                        .take_while(|(k, _)| *k != key)
                        .filter(|(k, _)| k.0 == key.0)
                        .filter_map(|(k, _)| merged.iter().position(|(m, _)| m == k))
                        .last()
                        .map_or(0, |i| i + 1),
                };
                merged.insert(pos, (key, line));
            }
            (None, None) => {}
        }
    }
    // Stable: rows of a file-ordered table keep their relative order.
    merged.sort_by(|(a, _), (b, _)| {
        a.0.cmp(&b.0).then_with(|| match generator_sorts(a.0) {
            true => a.1.cmp(&b.1),
            false => std::cmp::Ordering::Equal,
        })
    });
    let out = render(merged.iter().map(|(k, l)| (k, l)));
    let c = parse(&out)?;
    if row_delta(&t, &c) != row_delta(&f, &h) {
        return Err(
            "the merged store-writers rows do not carry the member's row delta".to_string(),
        );
    }
    // The delta is order-blind; the generator keeps route order, so the merge
    // must too.
    let (kept, tip_order) = (file_order(&c), file_order(&t));
    let both = |order: &[&RowKey], other: &[&RowKey]| -> Vec<RowKey> {
        order
            .iter()
            .filter(|k| other.contains(k))
            .map(|k| (*k).clone())
            .collect()
    };
    if both(&kept, &tip_order) != both(&tip_order, &kept) {
        return Err("the merged store-writers rows reorder mediated_route".to_string());
    }
    Ok(out)
}

#[cfg(test)]
#[path = "../tests/task_3963_train_generated_tests.rs"]
mod tests;
