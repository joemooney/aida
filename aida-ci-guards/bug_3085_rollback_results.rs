// trace:BUG-3085 | ai:codex
use crate::seat_clone::clone_git_ratchet_tests::workspace_sources;
use std::collections::BTreeMap;
use syn::visit::{self, Visit};
use syn::{Expr, Pat};

const LEGACY: &[(&str, usize)] = &[
    ("aida-core/src/advisor_goal.rs", 1),
    ("aida-core/src/alias.rs", 1),
    ("aida-core/src/allocation_lineage.rs", 2),
    ("aida-core/src/node_alias.rs", 1),
    ("aida-core/src/team.rs", 3),
];

fn calls(call: &syn::ExprCall, name: &str) -> bool {
    matches!(&*call.func, Expr::Path(path)
        if path.path.segments.last().is_some_and(|s| s.ident == name))
}

fn rollback(expr: &Expr) -> bool {
    match expr {
        Expr::Call(call) => calls(call, "rollback_commit_if_head_matches"),
        Expr::Paren(inner) => rollback(&inner.expr),
        _ => false,
    }
}

#[derive(Default)]
struct Discarded(usize);

impl<'ast> Visit<'ast> for Discarded {
    fn visit_stmt(&mut self, stmt: &'ast syn::Stmt) {
        if matches!(stmt, syn::Stmt::Expr(expr, Some(_)) if rollback(expr)) {
            self.0 += 1;
        }
        visit::visit_stmt(self, stmt);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if matches!(local.pat, Pat::Wild(_))
            && local.init.as_ref().is_some_and(|init| rollback(&init.expr))
        {
            self.0 += 1;
        }
        visit::visit_local(self, local);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "ok" && rollback(&call.receiver) {
            self.0 += 1;
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if calls(call, "drop") && call.args.first().is_some_and(rollback) {
            self.0 += 1;
        }
        visit::visit_expr_call(self, call);
    }
}

fn count(source: &str) -> usize {
    let mut discarded = Discarded::default();
    discarded.visit_file(&syn::parse_file(source).unwrap());
    discarded.0
}

#[test]
fn bug_3085_only_listed_rollback_results_are_discarded() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let actual: BTreeMap<_, _> = workspace_sources(root)
        .into_iter()
        .filter(|(_, src)| src.contains("rollback_commit_if_head_matches"))
        .map(|(path, src)| (path, count(&src)))
        .filter(|(_, n)| *n > 0)
        .collect();
    assert!(matches_legacy(&actual), "rollback result counts changed. Remove stale entries when fixing callers. Expected {LEGACY:?}, got {actual:?}");
}

fn matches_legacy(actual: &BTreeMap<String, usize>) -> bool {
    actual.len() == LEGACY.len()
        && LEGACY
            .iter()
            .all(|(path, count)| actual.get(*path) == Some(count))
}

#[test]
fn bug_3085_r2_counts_bare_rollback_statement() {
    assert_eq!(
        count("fn f() { crate::git_ops::rollback_commit_if_head_matches(repo, sha); }"),
        1
    );
}

#[test]
fn bug_3085_guard_rejects_growth_and_stale_counts() {
    let call = "git_ops::rollback_commit_if_head_matches(repo, sha)";
    let source = format!("fn f() {{ let _ =\n{call}; }}");
    assert_eq!(count(&source), 1);
    let mut actual: BTreeMap<_, _> = LEGACY
        .iter()
        .map(|&(path, n)| (path.to_owned(), n))
        .collect();
    assert!(matches_legacy(&actual));
    let team = "aida-core/src/team.rs";
    actual.insert(team.into(), count(&source.repeat(4)));
    assert!(!matches_legacy(&actual));
    actual.insert(team.into(), count(&source.repeat(2)));
    assert!(!matches_legacy(&actual));
    assert_eq!(
        count(&format!(
            "fn f() {{ {call}\n.ok(); drop(\n{call}); {call}?; }}"
        )),
        2
    );
}
