// The Finder's parsed, redacted findings beside the SARIF. trace:BUG-2904 | ai:claude
use super::{open_confined_leaf, open_confined_output_dir_labeled as open_dir, Confined};
use super::{write_output_no_overwrite, FinderProvenance, ReviewPreparationBundle};
use crate::launch::review_runner::RunnerCall;
use aida_core::review_engine::{CompiledGlob, RawReviewFinding};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, ffi::OsString, io::Read, os::unix::fs::MetadataExt, path::Path};

const SCHEMA: &str = "aida.review.finder-bundle";
const CAP: usize = 16 * 1024 * 1024;
/// Compared in this order on load, so the first mismatch names itself.
const BOUND: &str = "mode head_sha merge_base base_ref inventory_sha256 excludes_sha256";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub mode: String,
    pub head_sha: String,
    pub merge_base: String,
    pub base_ref: String,
    pub inventory_sha256: String,
    pub excludes_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinderBundle {
    schema: String,
    version: u32,
    pub binding: Binding,
    pub finder: FinderProvenance,
    pub confinement_mode: String,
    pub outputs: Vec<BatchFindings>,
}

/// One batch's Finder rows as parsed and checked; never the runner's stdout.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchFindings {
    pub batch_index: usize,
    pub findings: Vec<RawReviewFinding>,
}

/// sha256 of the value's JSON, which frames every string unambiguously.
fn sha<T: Serialize>(value: &T) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

fn excludes_sha(excludes: &[(&str, CompiledGlob)]) -> Result<String> {
    sha(&excludes.iter().map(|(p, _)| *p).collect::<BTreeSet<_>>())
}

pub(crate) fn binding(r: &ReviewPreparationBundle, ex: &[(&str, CompiledGlob)]) -> Result<Binding> {
    let refs = [&r.head_ref, &r.merge_base, &r.base_ref].map(Option::as_deref);
    bind(&r.mode, refs, &r.inventory.inventory_sha256, ex)
}

/// A run's binding from its parts: mode, [head, merge base, base], inventory.
// trace:BUG-2904 | ai:claude
pub(crate) fn bind(
    mode: &str,
    [head, merge_base, base]: [Option<&str>; 3],
    inventory_sha256: &str,
    ex: &[(&str, CompiledGlob)],
) -> Result<Binding> {
    Ok(Binding {
        mode: mode.into(),
        head_sha: head.context("missing head")?.into(),
        merge_base: merge_base.context("missing merge base")?.into(),
        base_ref: base.context("missing base ref")?.into(),
        inventory_sha256: inventory_sha256.into(),
        excludes_sha256: excludes_sha(ex)?,
    })
}

/// Refuse an output that names the bundle: the same normal path, or the
/// same file through any alias. trace:BUG-2904 | ai:claude
pub(crate) fn refuse_outputs_over<'a>(
    root: &Path,
    bundle: &Path,
    outputs: impl IntoIterator<Item = &'a Path>,
) -> Result<()> {
    // `components` drops every `.` after the root.
    let at = |p: &Path| root.join(p).components().collect::<std::path::PathBuf>();
    let id = |p: &Path| std::fs::metadata(at(p)).ok().map(|m| (m.dev(), m.ino()));
    let (path, file) = (at(bundle), id(bundle));
    for out in outputs {
        let alias = file.is_some() && id(out) == file;
        ensure!(
            at(out) != path && !alias,
            "output would overwrite the --resume-challenger bundle: {}",
            out.display()
        );
    }
    Ok(())
}

/// Pass every text field through the runner's diagnostic redaction.
fn redact(value: &mut Value, env: &[(OsString, OsString)]) {
    match value {
        Value::String(text) => *text = RunnerCall::redact_credentials_in_env(env, text),
        Value::Array(items) => items.iter_mut().for_each(|v| redact(v, env)),
        Value::Object(map) => map.values_mut().for_each(|v| redact(v, env)),
        _ => {}
    }
}

/// Write once, mode 0600, never over an existing file; when `ignore`, hide
/// only this exact path from Git, never its directory.
pub(super) fn save(
    root: &Path,
    path: &Path,
    report: &ReviewPreparationBundle,
    excludes: &[(&str, CompiledGlob)],
    outputs: &[BatchFindings],
    env: &[(OsString, OsString)],
    ignore: bool,
) -> Result<()> {
    let rel = path.to_str().context("non-UTF-8 path")?;
    ensure!(!rel.contains(['\n', '\r']), "line break in path");
    if ignore {
        let special = |c: char| matches!(c, '\\' | '*' | '?' | '[' | ']' | ' ' | '!' | '#');
        let escaped = |c: char| special(c).then_some('\\').into_iter().chain([c]);
        let rule: String = rel.chars().flat_map(escaped).collect();
        super::ensure_review_telemetry_ignored(root, &[rel], &format!("/{rule}"))?;
    }
    let run = report.run_provenance.as_ref().context("no provenance")?;
    let mut outputs = serde_json::to_value(outputs)?;
    redact(&mut outputs, env);
    let bundle = serde_json::json!({
        "schema": SCHEMA, "version": 1, "binding": binding(report, excludes)?,
        "finder": run.finder, "confinement_mode": run.confinement_mode, "outputs": outputs,
    });
    let json = serde_json::to_string(&bundle)?;
    ensure!(json.len() <= CAP, "Finder bundle exceeds 16 MiB");
    write_output_no_overwrite(root, path, &json)
}

/// Read a saved bundle as untrusted input, bound to this run.
pub(crate) fn load_bound(root: &Path, path: &Path, want: &Binding) -> Result<FinderBundle> {
    let label = "--resume-challenger";
    let (dir, name) = open_dir(root, path, false, label, label)?;
    let Confined::File(file) = open_confined_leaf(dir, &name)? else {
        anyhow::bail!("Finder bundle must be a regular file");
    };
    let links = file.file.metadata()?.nlink();
    ensure!(links == 1, "Finder bundle has another hard link");
    let mut bytes = Vec::new();
    file.dir.verify_confined()?;
    (&file.file).take(CAP as u64 + 1).read_to_end(&mut bytes)?;
    file.dir.verify_confined()?;
    ensure!(bytes.len() <= CAP, "Finder bundle exceeds 16 MiB");
    let bundle: FinderBundle = serde_json::from_slice(&bytes)?;
    let supported = bundle.schema == SCHEMA && bundle.version == 1;
    ensure!(supported, "unsupported Finder bundle schema or version");
    let got = serde_json::to_value(&bundle.binding)?;
    let want = serde_json::to_value(want)?;
    for key in BOUND.split(' ') {
        let same = got[key] == want[key];
        ensure!(same, "Finder bundle {key} differs; re-run the Finder");
    }
    Ok(bundle)
}

#[cfg(test)]
#[test]
fn bug2904_finder_bundle_binds_and_refuses_a_hard_link() {
    let temp = tempfile::tempdir().unwrap();
    let (root, path) = (temp.path(), Path::new("f.json"));
    crate::test_git::commit_fixture(root);
    let patterns = ["x/**".to_string()];
    let globs = aida_core::review_engine::compile_exclusions(&patterns).unwrap();
    let want: Binding = serde_json::from_value(serde_json::json!({"mode": "range",
        "head_sha": "h", "merge_base": "m", "base_ref": "main", "inventory_sha256": "i",
        "excludes_sha256": excludes_sha(&globs).unwrap()}))
    .unwrap();
    let doc = serde_json::json!({"schema": SCHEMA, "version": 1, "binding": want, "outputs": [],
        "finder": {"agent": null, "effort": null, "model": null, "program": null},
        "confinement_mode": "bwrap"});
    write_output_no_overwrite(root, path, &doc.to_string()).unwrap();
    assert_eq!(load_bound(root, path, &want).unwrap().binding, want);
    let refuse = |edit: fn(&mut Binding)| {
        let mut changed = want.clone();
        edit(&mut changed);
        format!("{:#}", load_bound(root, path, &changed).unwrap_err())
    };
    assert!(refuse(|b| b.head_sha.push('2')).contains("head_sha differs"));
    assert!(refuse(|b| b.merge_base.push('2')).contains("merge_base differs"));
    let no_excludes = |b: &mut Binding| b.excludes_sha256 = excludes_sha(&[]).unwrap();
    assert!(refuse(no_excludes).contains("excludes_sha256 differs"));
    std::fs::hard_link(root.join(path), root.join("alias")).unwrap();
    assert!(refuse(|_| {}).contains("hard link"));
}
