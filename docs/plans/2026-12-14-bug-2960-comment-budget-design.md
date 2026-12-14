# BUG-2960 design note: one byte-budget allocator for the posted review comment

Date: 2026-12-14
Specs: BUG-2960
Status: Draft, awaiting advisor signoff. No code until it is signed.
Cited against: main `c28848596b7`; kept branch `bug-2960-s2b-audit-budget` at
`f6e6a3a3822` (PR #6016, closed after its one-shot r1 round).

## 0. The one idea

Main's own cut is the floor. The allocator first works out which finding
bytes main's algorithm would keep for the same pieces and cap. It reserves
those bytes and the footer before anything else claims room, and only then
hands the remaining bytes out by priority. The audit cannot take room that a
main-kept finding needs, and no later section can either. Everything the
kept branch added (audit first, exact note, span-keyed skips) still applies,
but only to the bytes above that floor.

## 1. Why the two closed rounds failed

- #6016 r0 (`dff1ed75`) put about 34 KiB of skip details before the waiver
  and acceptance sections in document order, so those sections were cut.
- #6016 r1 (`f6e6a3a3`) sorted claims by tier, with audit, waivers and
  acceptance ahead of findings. Under a cap tighter than 60,000 bytes, those
  tiers took bytes that main gives to findings, so the comment dropped a
  finding message that main keeps. `Unchallenged::skip` keyed its details on
  path, span and message only. `diagnostic()` counted the deduplicated
  details, so two distinct skipped rows could be reported as one.
- `diagnostic()` also lengthens the Adversarial **Note** line, which sits
  ahead of the findings. That shifts the findings' bytes relative to main's.

## 2. The single allocator

`fn allocate(pieces: &[Piece], cap: usize, note: impl Fn(usize) -> String) -> String`
is a pure function and takes the cap as a parameter, so tests can vary the
cap. `Piece` carries `text`, `findings`, `skips` and a `tier`. Pieces render
in document order. They claim bytes in this order:

| Claim | What | Rule |
|---|---|---|
| 0 | Footer (truncation note) | Main's note format, unchanged. Reserve `note(0).len()` exactly, without main's `+ 20`. More kept findings never make the note longer. |
| 1 | Main floor | Run main's algorithm (kept as `fn legacy_cut`) on the same pieces and cap. Reserve each piece it keeps whole, plus the byte length of the prefix it cuts. This tier includes the header, the coverage section and the Adversarial heading. |
| 2 | New-waiver audit | Whole. If it does not fit, `cut_balanced` it on line boundaries. |
| 3 | Other waiver diagnostics | Accepted base-branch waivers and malformed markers. |
| 4 | Linked acceptance criteria | Whole pieces in document order. |
| 5 | Remaining findings | This includes extending the floor's cut piece to its full text. |
| 6 | Skip section | First the heading with counts, then one detail per identity. |
| 7 | Everything else | Proposed fixes, inventory, batches, playbooks and excluded files, in document order. |

Within a claim, pieces go in document order. The first piece that does not
fit is cut on a line boundary with `cut_balanced`, and that claim stops. A
later claim can still take whole pieces that fit in the bytes left over. This
differs from r1, which stopped all claims at the first cut. The footer counts
the findings omitted and, when skip details are dropped, says so in the skip
section's own heading. The footer never grows.

Today's sites that measure or trim on their own, and where each one goes:

| Site (main) | Today | Moves to |
|---|---|---|
| `review_prepare.rs` `fn comment_markdown` (`:8406`) | Document-order prefix, `room = COMMENT_CAP - note(0) - 20` | Calls `allocate(report_pieces(b), COMMENT_CAP, note)`. |
| `review_prepare.rs` `fn report_pieces` (`:8030`) | Gives each piece a findings count only | Also tags each piece with its tier and skip count. New text goes only after the last finding piece (§3). |
| `review_ui.rs` PR-comment preview (`:3617`–`:3650`) | A copy of the same loop, with its own `+ 20` | Calls `allocate` with every piece at the floor and finding tiers. Its note format is unchanged. |
| Kept branch `Unchallenged::diagnostic` | Appends the skip counts to the Note line | Removed from the Note. The counts move to the claim-6 heading. |
| `review_batches_from` `chars().take(2000)` (`:6136`) | Bounds the size of the cause string | Stays as it is. It limits input size and does not trim the comment. |

## 3. Never worse than main (invariant and proof)

**Invariant.** For every bundle and every cap, each finding piece byte that
`legacy_cut(pieces, cap)` emits is also emitted by `allocate(pieces, cap)`.
Pieces are rendered by `report_pieces` on the same bundle. Whole pieces stay
whole, and a cut prefix is emitted at least to the same length.

**Proof.** Let `R = note(0).len()`. `legacy_cut` emits at most
`cap - R - 20` bytes of pieces. `allocate` gives claim 1 the first
`cap - R` bytes and reserves exactly what `legacy_cut` emitted, so claim 1
always fits, with at least 20 bytes to spare. Later claims only spend what
is left. QED. One condition makes this a statement about main and not only
about the legacy algorithm: **every piece up to and including the last finding
piece renders byte-identical to main for the same bundle.** All new text
goes into pieces after the last finding: the dispatch-stop clause, skip counts
and skip details. The Adversarial Note keeps main's `challenger_unavailable`
text.

**Tests.** (a) `legacy_cut` is kept verbatim as a test oracle. Each matrix row
asserts `oracle_findings ⊆ allocate_findings`. (b) A property test runs on 64
seeded bundles with caps from 1 KiB to 60 KiB in 997-byte steps and makes the
same assertion. (c) A golden test renders a bundle with no skips through
`render_bundle_markdown`, and the output is byte-identical to main's.

## 4. Skipped-row identity

A skip detail's key is `(path, start_line, end_line, message, severity,
existing_code, suggestion_code)`. "Fix" means the existing and suggested code
pair. The **count** is the number of raw skipped rows and is computed apart
from the details. Each distinct key gets its own detail line, which shows
path, span, severity and message. If the fixes differ, the line ends with a
short fix digest, the first 8 hex digits of SHA-256. An exact repeat of a key
renders one line with `(×N)`, so the counts in the details add up to the row
count. Two distinct skipped findings always give a count of 2 and two lines.

## 5. Cap test matrix

The fixture **F850** is the reviewer's case. Challenger authentication fails
on finding 1 of 40, so 39 findings are skipped. Each of the 40 messages is
distinct and 850 bytes long. The bundle also has 1 new waiver, 1 malformed
marker, short linked acceptance and a 300-file inventory. "Must fail" names
the earlier head that the row's test catches.

| # | Input | Cap | Expected kept findings | Skipped count | Skip details kept | Audit | Must fail |
|---|---|---|---|---|---|---|---|
| 1 | F850 | 60,000 | all 40 | 39 | 1 ≤ k < 39 (only the remainder) | present, with malformed marker and acceptance | `dff1ed75` (sections cut) |
| 2 | F850 | `C1` = the smallest cap at which main keeps exactly 20 whole findings | the same 20 as main, or more | 39 | 0 | present if it fits in what remains after the floor; the test computes the expected result exactly | `f6e6a3a3` (drops finding 20) |
| 3 | F850 | `C1 - 1` (just below main's kept set) | the same 19 as main, plus main's cut prefix of the 20th | 39 | 0 | as in row 2 | `f6e6a3a3` |
| 4 | F850 | `C1` + audit bytes | the same 20 as main | 39 | 0 | present, whole | main (drops the audit) |
| 5 | No findings; audit = `cap - note(0).len()`; inventory forces truncation | 60,000 | 0 | 0 | — | whole; body is exactly 60,000 bytes | main and `dff1ed75` (`+ 20` margin) |
| 6 | Row 5 with the audit 1 byte longer | 60,000 | 0 | 0 | — | cut on a line boundary, fences closed, body ≤ cap | none (edge) |
| 7 | 1 attempted + 200 skipped rows: 100 pairs that share path, span and message but differ in severity or fix, plus 1 exact repeat | 60,000 | as main | 201 | 200 lines, with one of them `(×2)`; their counts add up to 201 | present | `f6e6a3a3` (collapses, undercounts) |
| 8 | Small bundle, no skips | 60,000 | all | 0 | — | present | none (byte-identical to main, §3c) |
| 9 | One finding larger than the cap | 60,000 | the same cut prefix as main or longer | 0 | — | absent (the floor leaves only its 20 spare bytes, as on main) | none (edge) |

Rows 1–5 and 7 must pass on the slice and fail on the named head. The test
runs each row against an in-test copy of that head's cut, as `dff1ed75`
already did with the main-equivalent render.

## 6. The code slice that follows

**S3, fresh from main, at most about 300 changed lines, `(Refs BUG-2960)`.**
It contains `allocate` and `legacy_cut` (the oracle), tier tags in
`report_pieces`, the switch of `review_ui.rs` to `allocate`, and matrix rows
1–6, 8 and 9 plus the property test. It does not start from the kept branch,
because the tier-sort cut at `f6e6a3a3` is what caused the regression.

**S4, ported from the kept branch, at most about 300 lines.** It contains
`review_batches_from`'s repair-allowance and dispatch-stop handling,
`Unchallenged::skip`, rekeyed as in §4, the skip section moved to claim 6,
matrix row 7, and the four-batch fixture. It also extends
`bug2904_malformed_probe_preserves_queued_rows_without_dispatch` (deferred
f0bb5a80). Only S4 can carry the completing `(BUG-2960)` trailer, and only
after a reviewer passes AC1, AC2 and every matrix row. Until then the
trailer stays Refs.

## 7. Open questions for the advisor

1. Rulings 01:47 and 03:32 conflict at tight caps: "audit first" against
   "never drop a finding main keeps". This note puts main's floor ahead of
   the audit, so at caps below row 4 the audit can be dropped, as it is on
   main. Do you agree? The alternative is a fixed audit stub of about 90
   bytes that always fits. That cannot be guaranteed, because main's 20-byte
   margin is smaller than the stub.
2. Should the skip identity include `category`? The ruling lists path, span,
   message, severity and fix. Two rows that differ only in category would
   then share one line with `(×2)`.
3. Should claim 7 (inventory) rank below skip details, as r1 read "last"?
   This note says yes.
4. Should `review_ui.rs`'s preview get the same tiers, or only the floor and
   finding claims (this note's choice)?
5. Should the split into S3 (allocator) and S4 (runtime port) stand, or
   should it be one slice of about 450 lines over the cap?
