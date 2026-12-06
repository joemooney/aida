//! Review features for AIDA, built below `aida-cli-lib`. Skeleton: it only
//! re-exports the `aida-core` and `aida-term` names the review modules already
//! use. `scripts/check-review-crate-direction.py` enforces dependency direction.
// trace:TASK-HOME-2112 | ai:claude

pub use aida_core::exec_context::Environment;
pub use aida_core::git_ops::host_git_command;
pub use aida_core::node_alias::display_spec_id;
pub use aida_core::vendors::LaunchVendor;
pub use aida_core::{agents_config, home, review_engine, Storage};
pub use aida_term::output_format::{output_format_is_json, output_format_override};
pub use aida_term::{git_arg_guard, glyphs, network_retry};
