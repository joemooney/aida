// trace:BUG-2904 | ai:codex
use super::{open_confined_leaf, open_confined_output_dir_labeled, write_output_no_overwrite};
use super::{Confined, FinderProvenance, ReviewPreparationBundle};
use crate::launch::review_runner::STDOUT_CAP;
use aida_core::review_engine::{CompiledGlob, ReviewBatch};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, io::Read, os::unix::fs::MetadataExt, path::Path};

const SCHEMA: &str = "aida.review.finder-bundle";
pub(super) const CAP: usize = 16 * 1024 * 1024;
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub mode: String,
    pub head_sha: String,
    pub merge_base: String,
    pub base_ref: String,
    pub inventory_sha256: String,
    pub excludes_sha256: String,
    pub batches_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinderBundle {
    schema: String,
    version: u32,
    #[serde(flatten)]
    pub binding: Binding,
    pub finder: FinderProvenance,
    pub confinement_mode: String,
    pub outputs: Vec<BatchOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchOutput {
    pub batch_index: usize,
    pub primary: String,
    pub secondary: Option<String>,
}

fn hash_excludes(excludes: &[(&str, CompiledGlob)]) -> String {
    let mut hash = Sha256::new();
    for pattern in excludes.iter().map(|(p, _)| *p).collect::<BTreeSet<_>>() {
        hash.update((pattern.len() as u64).to_be_bytes());
        hash.update(pattern.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn hash_batches(batches: &[ReviewBatch]) -> Result<String> {
    let mut hash = Sha256::new();
    for batch in batches {
        let window = batch.chunk.as_ref().map(|c| (c.start, c.end));
        let plan = (batch.batch_index, &batch.label, &batch.files, window);
        hash.update(serde_json::to_vec(&plan)?);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(super) fn save(
    root: &Path,
    path: &Path,
    report: &ReviewPreparationBundle,
    excludes: &[(&str, CompiledGlob)],
    outputs: Vec<BatchOutput>,
) -> Result<()> {
    let complete = outputs.len() == report.batches.len();
    ensure!(complete, "Finder bundle exceeds 16 MiB");
    let run = report.run_provenance.as_ref();
    let run = run.context("missing Finder provenance")?;
    let bundle = FinderBundle {
        schema: SCHEMA.into(),
        version: 1,
        binding: Binding {
            mode: report.mode.clone(),
            head_sha: report.head_ref.clone().context("missing head")?,
            merge_base: report.merge_base.clone().context("missing merge base")?,
            base_ref: report.base_ref.clone().context("missing base ref")?,
            inventory_sha256: report.inventory.inventory_sha256.clone(),
            excludes_sha256: hash_excludes(excludes),
            batches_sha256: hash_batches(&report.batches)?,
        },
        finder: run.finder.clone(),
        confinement_mode: run.confinement_mode.clone(),
        outputs,
    };
    write(root, path, &bundle)
}

fn write(root: &Path, path: &Path, bundle: &FinderBundle) -> Result<()> {
    let json = serde_json::to_string(bundle)?;
    ensure!(json.len() <= CAP, "Finder bundle exceeds 16 MiB");
    write_output_no_overwrite(root, path, &json)
}

#[allow(dead_code)]
pub fn load_bound(root: &Path, path: &Path, want: &Binding, count: usize) -> Result<FinderBundle> {
    let label = "--resume-challenger";
    let (dir, name) = open_confined_output_dir_labeled(root, path, false, label, label)?;
    let Confined::File(file) = open_confined_leaf(dir, &name)? else {
        anyhow::bail!("Finder bundle must be a regular file");
    };
    let meta = file.file.metadata()?;
    ensure!(meta.nlink() == 1, "Finder bundle has hard links");
    ensure!(meta.len() <= CAP as u64, "Finder bundle exceeds 16 MiB");
    file.dir.verify_confined()?;
    let mut bytes = Vec::new();
    file.file.take(CAP as u64 + 1).read_to_end(&mut bytes)?;
    file.dir.verify_confined()?;
    ensure!(bytes.len() <= CAP, "Finder bundle exceeds 16 MiB");
    let bundle: FinderBundle = serde_json::from_slice(&bytes)?;
    let supported = bundle.schema == SCHEMA && bundle.version == 1;
    ensure!(supported, "unsupported Finder bundle schema/version");
    let indices: BTreeSet<_> = bundle.outputs.iter().map(|o| o.batch_index).collect();
    let exact_batches = bundle.outputs.len() == count && indices.into_iter().eq(1..=count);
    ensure!(exact_batches, "Finder bundle batch indices differ");
    for output in &bundle.outputs {
        for stream in output.secondary.iter().chain([&output.primary]) {
            ensure!(stream.len() <= STDOUT_CAP, "oversized Finder stdout");
        }
    }
    let got = &bundle.binding;
    let check = |same, label| -> Result<()> {
        ensure!(same, "Finder bundle {label} differs; re-run the Finder");
        Ok(())
    };
    check(got.mode == want.mode, "mode")?;
    check(got.head_sha == want.head_sha, "head")?;
    check(got.merge_base == want.merge_base, "merge base")?;
    check(got.base_ref == want.base_ref, "base ref")?;
    check(got.inventory_sha256 == want.inventory_sha256, "inventory")?;
    check(got.excludes_sha256 == want.excludes_sha256, "exclusion set")?;
    check(got.batches_sha256 == want.batches_sha256, "batch plan")?;
    Ok(bundle)
}

#[cfg(test)]
#[test]
fn finder_bundle_refuses_untrusted_inputs() {
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink, process::Command};
    const CHILD: &str = "FINDER_BUNDLE_TEST_CHILD";
    if super::Environment::capture().get(CHILD).is_none() {
        let test = std::thread::current();
        let exe = std::env::args_os().next().unwrap();
        let args = ["5s", exe.to_str().unwrap(), "--exact", test.name().unwrap()];
        let mut timeout = Command::new("timeout");
        let child = timeout.args(args).env(CHILD, "1").output().unwrap();
        assert!(child.status.success(), "{:?}", child);
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repo");
    fs::create_dir(&root).unwrap();
    let head = crate::test_git::commit_fixture(&root);
    let document = json!({
        "schema": SCHEMA, "version": 1, "mode": "range", "head_sha": head,
        "base_ref": "main", "merge_base": head, "inventory_sha256": "inventory",
        "excludes_sha256": hash_excludes(&[]), "batches_sha256": hash_batches(&[]).unwrap(),
        "finder": {}, "confinement_mode": "fixture", "outputs": []
    });
    let bundle: FinderBundle = serde_json::from_value(document.clone()).unwrap();
    let path = Path::new("finder.json");
    let leaf = root.join(path);
    write(&root, path, &bundle).unwrap();
    let original = fs::read(&leaf).unwrap();
    assert_eq!(fs::metadata(&leaf).unwrap().mode() & 0o777, 0o600);
    assert!(write(&root, path, &bundle).is_err());
    assert_eq!(fs::read(&leaf).unwrap(), original);
    let mut want = bundle.binding;
    let load = |p, want: &Binding| load_bound(&root, Path::new(p), want, 0);
    let refuse = |p, want: &Binding| load(p, want).unwrap_err().to_string();
    load("finder.json", &want).unwrap();
    let hard_link = root.join("hard-link");
    fs::hard_link(&leaf, &hard_link).unwrap();
    assert!(refuse("finder.json", &want).contains("hard links"));
    fs::remove_file(hard_link).unwrap();
    fs::write(temp.path().join(path), &original).unwrap();
    symlink(temp.path(), root.join("parent")).unwrap();
    symlink(&leaf, root.join("link")).unwrap();
    for bad in ["../finder.json", "parent/finder.json", "link"] {
        assert!(load(bad, &want).is_err(), "{bad}");
    }
    want.head_sha = crate::test_git::commit_fixture(&root);
    assert!(refuse("finder.json", &want).contains("head"));
    want.head_sha = head;
    let extra = super::compile_exclusions(&["unused".into()]).map(|p| hash_excludes(&p));
    want.excludes_sha256 = extra.unwrap();
    assert!(refuse("finder.json", &want).contains("exclusion set"));
    want.excludes_sha256 = hash_excludes(&[]);
    for (key, value) in [("version", json!(2)), ("unknown", json!(true))] {
        let mut bad = document.clone();
        bad[key] = value;
        fs::write(&leaf, bad.to_string()).unwrap();
        assert!(load("finder.json", &want).is_err(), "{key}");
    }
    let mut oversized = original;
    oversized.resize(CAP + 1, b' ');
    fs::write(&leaf, oversized).unwrap();
    assert!(refuse("finder.json", &want).contains("16 MiB"));
    let mut mkfifo = Command::new("mkfifo");
    assert!(mkfifo.arg(root.join("fifo")).status().unwrap().success());
    assert!(load("fifo", &want).is_err());
}
