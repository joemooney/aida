# TASK-3872 review engine closeout

All six behaviors and their regression tests are present at
`origin/integration` (`2282aa411f06b5d1dbf1365bb05498195498c66a`).

<!-- trace:TASK-3872 | ai:codex -->

| Acceptance item | Integration | Implementation | Behavioral test |
| --- | --- | --- | --- |
| AC1 · Compile globs once with bounded brace expansion | Met | `aida-core/src/review_engine.rs:549` stores compiled playbook matchers. `aida-cli-lib/src/review_prepare.rs:521` compiles exclusions before classification. `aida-core/src/review_engine.rs:785` bounds brace expansion by alternative count and expanded size. | `aida-core/src/review_engine.rs:5523` verifies matcher reuse and over-budget refusal. |
| AC1 · Normalize CRLF when trimming | Met | `aida-core/src/review_engine.rs:1526` strips CR and LF padding before splitting the snippet into lines. | `aida-core/src/review_engine.rs:5547` matches a CRLF-padded snippet exactly against LF source. |
| AC1 · Store resolved anchors separately from submitted hints | Met | `aida-core/src/review_engine.rs:1725` clears stale resolved coordinates and writes matched coordinates to `resolved_span`, preserving submitted hints. | `aida-core/src/review_engine.rs:5556` checks hint preservation, match location, and stale span clearing. |
| AC1 · Match line anchors in linear comparisons | Met | `aida-core/src/review_engine.rs:1568` uses a prefix table to avoid restarting the match at each candidate line. | `aida-core/src/review_engine.rs:5570` checks the match position and bounds the comparison count on repeated prefixes. |
| AC2 · Scope same-stem batching to the directory or package | Met | `aida-core/src/review_engine.rs:1189` includes the case-sensitive directory in the stem key and maps companion test directories. `aida-core/src/review_engine.rs:1330` also checks directory identity when packing by playbook. | `aida-core/src/review_engine.rs:6161` checks sibling test normalization and separate batches for equal stems in distinct directories. |
| AC2 · Select Rust facets by language | Met | `aida-core/src/review_engine.rs:623` selects samples by their case-insensitive Rust extension. `aida-cli-lib/src/review_prepare.rs:690` preserves each sample's path when grouping by playbook. | `aida-core/src/review_engine.rs:6145` exercises a Rust sample under a custom ID and a Python sample under a Rust-prefixed ID. |
