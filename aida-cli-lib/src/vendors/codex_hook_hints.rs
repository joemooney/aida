// trace:BUG-3067 | ai:codex
pub(crate) const FILE: &str = ".codex/hooks.json";
pub(crate) const MARKER: &str = ".codex/hooks/aida-";
pub(crate) const REPORT_FIELD: &str = "codex_hook_trust";
pub(crate) const NOTICE: &str = "This project's Codex hooks have no trust entry and do not run. Open `codex` in this folder and review them with `/hooks`. A changed hook needs a new review.";
