# Sketch: core posts the Review Workbench's inline PR/MR comments (STORY-4170)

Spec: STORY-4170 (filed as STORY-HOME-1069). Status: design sketch, waits for
advisor signoff. No code until it is signed.

## Why this is engine (ADR-602 point 7)

The workbench holds no forge credentials. Posting uses core's gh/glab sign-in
and core's private-tracker guard. Both stay in core under the ADR-602 point 3
veto. A copy of the guard in the workbench is what ADR-602 forbids. Core gets
no whole-review command: these two commands post and read single comments.

## 1. Commands, placement, exit codes

- `aida review comments publish --input <file|-> [--dry-run] --format json`
- `aida review comments status --pr <N> [--fingerprint <FP>]... --format json`

Both are nested under the existing `review` group. `review` is already in
`command_registry::REGISTRY` (`&crate::review_cmd::REVIEW`), so the registry and
the legacy `Command` enum in `cli.rs` stay unchanged. New: clap types in
`aida-cli-lib/src/review_comments_args.rs` (`ReviewCommentsArgs`, subcommands
`Publish` and `Status`), handlers, schema types and marker code in
`aida-cli-lib/src/review_comments.rs`, one `Comments(ReviewCommentsArgs)`
variant in `review_cmd_args.rs` and one dispatch arm in `review_cmd.rs`.

Exit codes. The two named codes are added to `orchestrator_leases::EXIT_CODES`
(42 and 43 are unused today), so the existing exit-code table test covers them:

| Code | Meaning | JSON on stdout |
|---|---|---|
| 0 | every comment posted, skipped as duplicate, or (dry run) would post | yes |
| 1 | error: forge unreachable, not signed in, listing failed | no |
| 2 | usage or input refused (clap, schema, unknown field, bad value) | no |
| 42 | batch refused, nothing posted (head moved, forge mismatch, guard) | yes |
| 43 | batch ran, at least one comment `refused` | yes |

`status` uses 0, 1 and 2 only.

## 2. JSON schemas

Input (`schema: "aida.review.comments.input/v1"`). `#[serde(deny_unknown_fields)]`
applies at both levels, so an unknown field exits 2 before any forge call:

```json
{"schema":"aida.review.comments.input/v1","forge":"github","pr":123,
 "head_sha":"<40 or 64 hex>",
 "comments":[{"path":"src/a.rs","line":42,"side":"RIGHT",
              "body":"markdown","fingerprint":"f1a2:b3"}]}
```

Validation, all before any forge call (exit 2): `forge` is `github` or
`gitlab`; `head_sha` passes `forge::is_full_commit_sha`; `path` is relative
with no `..`, leading `/` or NUL; `line` ≥ 1; `side` is `LEFT` or `RIGHT`;
`fingerprint` matches `^[A-Za-z0-9][A-Za-z0-9._:]{0,127}$` (no `-`, so it
cannot close an HTML comment) and is unique in the batch; 1 to 200 comments.
A `forge` that differs from the origin's forge kind is a batch refusal
(`forge_mismatch`, exit 42), not an input error.

Publish output (`aida.review.comments.publish/v1`):

```json
{"schema":"aida.review.comments.publish/v1","forge":"github","pr":123,
 "head_sha":"...","dry_run":false,"batch_refusal":null,
 "counts":{"posted":1,"would_post":0,"skipped_duplicate":1,"refused":1},
 "comments":[
  {"fingerprint":"a","path":"…","line":42,"side":"RIGHT","state":"posted","id":"987","url":"https://…"},
  {"fingerprint":"b","path":"…","line":7,"side":"RIGHT","state":"skipped_duplicate","id":"955","url":"https://…"},
  {"fingerprint":"c","path":"…","line":9,"side":"LEFT","state":"refused","reason":"private_work_item_key"}]}
```

`state`: `posted`, `skipped_duplicate`, `refused`, or `would_post` (dry run
only). `reason`: `private_work_item_key`, `body_too_large`, `marker_in_body`,
`forge_rejected`. `batch_refusal` is `null` or `{reason, detail}` with reason
`head_moved`, `forge_mismatch` or `external_work_item_context`; when set, every
comment is `refused` with that reason and nothing is posted. `id` is a string
(GitLab and GitHub ids differ in width).

Status output (`aida.review.comments.status/v1`):

```json
{"schema":"aida.review.comments.status/v1","forge":"github","pr":123,"head_sha":"<current>",
 "comments":[{"fingerprint":"a","state":"posted","kind":"review_thread","id":"987","url":"https://…","copies":1},
             {"fingerprint":"z","state":"absent"}]}
```

`kind` is one of `review_thread`, `issue_comment`, `review_body`, `mr_note`.
Without `--fingerprint`, every marker found is listed. With it, each fingerprint
asked for is listed, and one that is not found is `absent`.

## 3. The hidden fingerprint marker

The exact text is its own last line of the posted body, after one blank line:

`<!-- aida-fingerprint:v1 <FP> -->`

Writing: `body + "\n\n" + marker`. A body that already holds the substring
`aida-fingerprint:` is refused with `marker_in_body`, so a body cannot claim a
different fingerprint.

Reading: CR is stripped, then each line is matched whole against
`^<!-- aida-fingerprint:v1 (FP-grammar) -->$`. A quoted reply (`> <!-- …`) or a
marker in the middle of a line does not count.

- GitHub (pinned `GitHubForge::for_review` client): `gh api --paginate` over
  `repos/{repo}/pulls/{n}/comments` (review threads), `.../issues/{n}/comments`
  (issue comments) and `.../pulls/{n}/reviews` (review bodies), each with
  `per_page=100` and `--jq '.[] | {id, html_url, body, user: .user.login}'`,
  so pages come out one JSON object per line with no page boundary to parse.
- GitLab: `glab api --paginate projects/:id/merge_requests/{iid}/notes?per_page=100`
  returns both diff (discussion) notes and general notes. Notes with
  `system: true` are ignored. The URL is built from the MR `web_url` plus
  `#note_<id>`.
- Edited bodies: both APIs return the current body. An edit that removes the
  marker, or a deleted comment, counts as absent and publish posts it again
  (documented, not prevented).
- Listing fails closed: a failed page, or more than 100 pages, exits 1 and
  never means "absent", since a partial list would let publish duplicate.
- Several copies of one fingerprint: the lowest id is reported, with `copies: N`.

## 4. Head pinning (AC3)

Publish reads the head once, before anything else, with
`pr_forge(root)?.change_metadata(pr, …)`. That is the same call
`review prepare --pr` makes; its `head_sha` comes from gh `headRefOid` or
GitLab `sha`. The read value and the input `head_sha` are compared after both
are lowercased. If they differ, the batch is refused (`head_moved`, exit 42)
before listing or posting. Each post is also pinned to that commit: GitHub
`commit_id = head_sha`, GitLab `position.head_sha = head_sha`. So a push
between the check and a post anchors the comment to the reviewed commit and
never to new code. On GitLab the MR's `diff_refs` (`base_sha`, `start_sha`) are
read in the same call and must carry the same `head_sha`.

## 5. Reuse: one posting path, one guard

- Forge client: publish uses `review_prepare::pr_forge` (made `pub(crate)`,
  1 line). That gives the same pinned GitHub client, the same glab runner and
  the same `gh_stdin` (body on stdin, never argv). Today's `Forge::comment`
  posts a top-level comment only and returns nothing, so two `Forge` trait
  methods are added next to it in `forge.rs`. Their defaults bail with
  "unsupported by this forge", which covers pure-git.
  - `post_inline_comment(&ChangeRef, head_sha, &InlineComment) -> Result<PostedComment{id,url}>`
  - `list_change_comments(&ChangeRef) -> Result<Vec<ForgeComment{id,url,kind,author,body}>>`
  - GitHub posts with `gh api -X POST repos/{repo}/pulls/{n}/comments --input -`.
  - GitLab posts with `glab api -X POST projects/:id/merge_requests/{iid}/discussions --input -`.
  - `post_review_comment` and `comment_markdown` stay unchanged. Publish reuses
    `COMMENT_CAP` (60,000 bytes) as the per-body limit, marker included. A body
    over the limit is refused (`body_too_large`), not cut, because a cut could
    drop the marker.
- Private-tracker guard: there is no second copy, and both layers call existing
  functions unchanged.
  1. Batch: `review_work_items::ensure_no_external_work_items_for_post` on the
     PR's linked items. Its error becomes `batch_refusal.external_work_item_context`.
     This needs one extraction: `resolve_linked_specs` and
     `enrich_linked_specs_with_work_items` take `&ReviewPrepareArgs` today. They
     would take a small `LinkedSpecSource {specs, pr, work-item flags}` that
     prepare builds from its args. That moves about 40 lines and changes no
     behaviour; prepare's existing tests prove that.
  2. Per comment: `extract_work_item_keys(body, &cfg.jira_projects)`, with
     `cfg = EffectiveWorkItemConfig::load(root, trusted_work_item_rules(root))`.
     It uses the trusted config, never the reviewed tree. A key that classifies
     to a provider other than `aida` or the PR's own forge refuses that comment
     (`private_work_item_key`).
- The guard does not check whether the repository is public; nor does today's
  `--post-comment`. Publish matches it (see Q2).

## 6. Credentials

Only core's existing gh and glab sign-ins, through the existing forge clients.
Nothing is stored; the input holds no token and none is read beyond what gh
and glab already use. `--dry-run` makes read calls only (head, listing, linked
items) and never reaches `post_inline_comment`; a test fake proves zero writes.

## 7. Slices

None of this touches `aida-cli-lib/src/gate/`. The tests use the in-file `Forge`
test fake pattern in `forge.rs` (it records calls), not the network.

**S1 publish** (AC1–AC4, AC6, AC7). This covers the args, input schema, the
two forge methods for GitHub and GitLab, the marker, head pin, guard, output,
exit codes and the contract test. It is about 150 production lines plus tests;
see Q4. Tests that must fail without the change:

- An unknown field at the top level or in a comment exits 2 with zero forge calls.
- Run 1 posts and run 2 sees the marker: every comment is `skipped_duplicate`,
  with zero writes (AC2).
- When the head differs from `head_sha`: exit 42, zero listing and zero writes
  (AC3).
- A body with configured Jira key `PAY-900`, sent to a fake GitHub forge: that
  comment is `refused/private_work_item_key` and the others still post. A
  linked external item refuses the whole batch (AC4).
- `--dry-run`: `would_post`, skipped and refused are reported, and the fake
  records zero writes (AC6).
- Contract test: the exact key set of each output object and the schema string
  are pinned. Removing a field fails it. 42 and 43 are in `EXIT_CODES` (AC7).
- Marker: a quoted line is not counted, CRLF is, a `-` fingerprint is refused.
- GitHub post: body on stdin, pinned repo, `commit_id` equals `head_sha`.

**S2 status** (AC5), about 80 lines on top of `list_change_comments`. Tests
that must fail: the fake records zero writes; a posted fingerprint reports its
URL and one asked for but not found is `absent`; two listing pages are joined;
a failed page exits 1 and never reports `absent`.

## 8. Open questions for the advisor

1. Batch guard: should publish refuse the whole batch whenever the PR links an
   external work item (prepare's rule, fail-closed, with the 40-line
   extraction)? Or should it scan only each body for keys (no extraction)? I
   recommend both.
2. Public versus private repository: the existing guard ignores visibility. AC4
   says "public forge". Keep the existing behaviour (refuse on any forge), or
   add a visibility read?
3. Should duplicate detection count only comments written by the signed-in
   account (one more read: `gh api user` or `glab api user`)? Without that, a
   PR author could plant a marker and hide a finding. I recommend yes.
4. S1 is closer to 220 lines once GitLab inline positions are in. Should GitLab
   posting split into S1b (GitHub first), or should S1 run over the ~150 cap?
5. Are 42 and 43 acceptable as new named exit codes, or should publish reuse 2
   for the head-moved refusal?
6. Should a per-comment `forge_rejected` (for example, a line outside the diff)
   keep going, as proposed, or stop the rest of the batch?
