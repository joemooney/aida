#!/usr/bin/env python3
"""Regenerate the exhaustive global --format json command audit.

The command catalog is clap-derived, so this inventory cannot silently omit a
new leaf. Verification is intentionally conservative: only invocations driven
by the end-to-end conformance test are labelled honoured; JSON-capable leaves
that require external state, destructive input, or credentials remain
COULD NOT VERIFY rather than being misreported as failures.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path


VERIFIED = {
    # trace:BUG-2967 | ai:codex
    "aida vendor list": "vendor list",
    "aida vendor check": "vendor check unknown-discovery-fixture (structured refusal; exit 10)",
    # trace:TASK-3813 | ai:codex
    "aida land metrics": "land metrics --since 1h (local main history)",
    # trace:STORY-2571 | ai:codex
    "aida advisor loops status": "advisor loops status (not configured)",
    # trace:STORY-2691 | ai:codex
    "aida advisor loops train-status": "advisor loops train-status (not configured)",
    # trace:STORY-2402 | ai:codex
    "aida condition check": "condition check manual:joe",
    # Local attachments always emit JSON; validate also has a --json projection.
    # trace:STORY-2479 | ai:codex
    # trace:STORY-2493 | ai:codex
    "aida intent review-return": "intent review-return --file review-input.json (JSON attachment)",
    "aida intent note": "intent note --category observation --title title --file note.md (JSON attachment)",
    "aida intent validate": "intent validate --file observation.json",
    "aida intent export": "intent export --file observation.json (JSON attachment)",
    # trace:TASK-3096 | ai:codex — hermetic bare-remote intake probes.
    "aida intent enroll": "intent enroll --remote <local-bare-repo> --reviewed",
    "aida intent publish": "intent publish --file observation.json --reviewed",
    "aida intent pull": "intent pull (validated local bare remote)",
    "aida intent list": "intent list",
    "aida intent process": "intent process <checksum> --action pending",
    # trace:TASK-2705 | ai:codex
    "aida config permissions probe": "config permissions probe --vendor unregistered-audit-fixture (structured refusal; nonzero exit)",
    # trace:TASK-2347 | ai:codex
    "aida mailbox wake-snapshot": "mailbox wake-snapshot --recipient advisor",
    "aida fasttrack status": "fasttrack status",
    "aida show": "show <SPEC> --no-git",
    "aida list": "list --limit 1",
    "aida status": "status <SPEC>",
    "aida ps": "ps",
    "aida queue": "queue (compatibility alias to queue list)",
    "aida queue list": "queue list",
    "aida queue progress": "queue progress",
    "aida findings list": "findings list",
    # trace:BUG-1631 | ai:claude
    "aida history": "history --full",
    "aida history events": "history events",
    # trace:STORY-1673 | ai:claude
    "aida verify constraints": "verify constraints",
    # trace:STORY-1700 | ai:claude
    "aida fleet drive": "fleet drive (preview; changes nothing without --tick)",
    # trace:STORY-B6B1278890774EF993D2EBC327862470-098 | ai:claude
    "aida whoami": "whoami",
    # trace:STORY-2243 | ai:claude
    "aida goal advisor show": "goal advisor show",
    "aida goal advisor history": "goal advisor history",
}

# Documented top-level fields of JSON leaves the hermetic audit cannot run.
# trace:STORY-1888 | ai:claude
FIELDS = {
    "aida mandate status": "`protected_paths`: the effective protected set, `[{path, source}]` (source `built-in`, `origin/main:.aida/config.toml` or `~/.aida/config.toml`), or `{error, floor}` when the gate config is unreadable",
}


def main() -> int:
    if len(sys.argv) != 3:
        print("usage: generate-format-json-audit.py AIDA_BINARY OUTPUT", file=sys.stderr)
        return 2
    binary, output = sys.argv[1], Path(sys.argv[2])
    # Hidden/deprecated/substrate leaves accept the global flag too; include
    # them so the audit cannot hide a fallback behind catalog visibility.
    raw = subprocess.check_output(
        [binary, "help", "commands", "--json", "--hidden"], text=True
    )
    catalog = json.loads(raw)
    rows = []
    for entry in catalog:
        path = " ".join(entry["path"])
        has_json = any(flag.get("name") == "json" for flag in entry.get("flags", []))
        if path in VERIFIED:
            outcome = "JSON honoured"
            probe = VERIFIED[path]
        elif has_json:
            outcome = "COULD NOT VERIFY"
            probe = "Dedicated --json exists; needs command-specific state or external service"
            if path in FIELDS:
                probe += f". Fields: {FIELDS[path]}"
        else:
            outcome = "JSON not honoured"
            probe = "Explicitly rejected before dispatch (no local --json contract)"
            if path == "aida review ui":
                probe = "Retired command exits 2 with a Workbench redirect on stderr"
        rows.append((path, outcome, probe))

    lines = [
        "# `--format json` conformance audit",
        "",
        "<!-- generated by scripts/generate-format-json-audit.py; trace:BUG-1502 -->",
        "",
        "`--format` is a global clap option, so every command path below accepts it",
        "syntactically. JSON leaves declare a dedicated `--json` projection, except",
        "local observation note/export, which always emit JSON attachments.",
        "Other leaves reject the JSON pin before dispatch and cannot fall back to",
        "human or TOON output.",
        "",
        "`--format json` and `--json` are one contract and must emit the same JSON",
        "document wherever both spellings exist. `JSON honoured` rows are executed by",
        "the BUG-1502 end-to-end test. `COULD NOT VERIFY` is deliberately distinct from",
        "failure: the leaf declares JSON, but its invocation needs destructive input,",
        "credentials, live processes, or another external condition not available to the",
        "hermetic audit. `JSON not honoured` means unsupported and explicitly rejected.",
        "",
        "| Command | Outcome | Probe / disposition |",
        "|---|---|---|",
    ]
    lines.extend(f"| `{path}` | {outcome} | {probe} |" for path, outcome, probe in rows)
    output.write_text("\n".join(lines) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
