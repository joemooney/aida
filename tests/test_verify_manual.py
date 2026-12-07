#!/usr/bin/env python3
import importlib.util
import contextlib
import io
import sys
import tempfile
import unittest
import warnings
from pathlib import Path
from threading import Event
from unittest.mock import patch
from types import SimpleNamespace


REPO = Path(__file__).resolve().parents[1]
SCRIPT = REPO / "docs" / "cli" / "verify-manual.py"


def load_verify_manual():
    spec = importlib.util.spec_from_file_location("verify_manual", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    sys.modules["verify_manual"] = module
    spec.loader.exec_module(module)
    return module


class VerifyManualBinaryTest(unittest.TestCase):
    # trace:BUG-2563 | ai:codex
    def test_worktree_binary_wins_over_path_and_all_probes_use_it(self):
        vm = load_verify_manual()
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cli = root / "docs/cli"
            cli.mkdir(parents=True)
            binary = root / "target/debug/aida"
            binary.parent.mkdir(parents=True)
            binary.write_text("#!/bin/sh\necho '  integration  Command'\necho 'Usage: aida integration tags'\necho '  --dry-run'\n")
            binary.chmod(0o755)
            with patch.object(vm, "CLI_DIR", str(cli)), patch.dict(
                vm.os.environ, {"PATH": "/nonexistent"}, clear=True
            ):
                self.assertEqual(vm.aida_binary(), str(binary))
                self.assertIn("--dry-run", vm.help_flags("integration tags"))
                self.assertIn("integration", vm.help_all_commands())
                self.assertIn(("integration",), vm.help_command_paths())
                self.assertFalse(vm.subcommand_unrecognized("integration tags"))

    def test_override_accepts_path_with_spaces(self):
        vm = load_verify_manual()
        with tempfile.TemporaryDirectory() as td:
            binary = Path(td) / "branch aida"
            binary.write_text("#!/bin/sh\necho --branch-only\n")
            binary.chmod(0o755)
            with patch.dict(vm.os.environ, {"AIDA_BIN": str(binary)}):
                self.assertEqual(vm.aida_binary(), str(binary))
                self.assertIn("--branch-only", vm.help_flags("integration tags"))

    def test_missing_build_refuses_instead_of_using_path(self):
        vm = load_verify_manual()
        with tempfile.TemporaryDirectory() as td, patch.object(vm, "CLI_DIR", td), patch.dict(
            vm.os.environ, {}, clear=True
        ), patch.object(sys, "argv", [str(SCRIPT)]), contextlib.redirect_stderr(io.StringIO()) as err:
            with self.assertRaises(SystemExit) as result:
                vm.main()
            self.assertEqual(result.exception.code, 1)
            self.assertIn("set AIDA_BIN", err.getvalue())

    def test_static_needs_no_binary(self):
        vm = load_verify_manual()
        with patch.object(sys, "argv", [str(SCRIPT), "--static"]), patch.object(
            vm, "aida_binary", side_effect=AssertionError("must not select binary")
        ), patch.object(vm, "main_static", return_value=0):
            with self.assertRaises(SystemExit) as result:
                vm.main()
            self.assertEqual(result.exception.code, 0)


class VerifyManualParallelTest(unittest.TestCase):
    def test_shared_probe_and_retry(self):
        vm = load_verify_manual()
        answer = SimpleNamespace(returncode=0, stdout="Usage: aida show --json", stderr="unrecognized subcommand")
        with patch.object(vm, "aida_binary", return_value="aida"), patch.object(
            vm.subprocess, "run",
            side_effect=[vm.subprocess.TimeoutExpired("aida", 20), answer, OSError(), OSError()],
        ) as run, vm.ThreadPoolExecutor(2) as callers:
            flags = callers.submit(vm.help_flags, "show")
            exists = callers.submit(vm.command_path_exists, "show")
            self.assertEqual(flags.result(), {"--json"})
            self.assertTrue(exists.result())
            self.assertTrue(vm.subcommand_unrecognized("show"))
            with self.assertRaisesRegex(SystemExit, "aida missing --help"):
                vm.help_text("missing")
            self.assertEqual([c.kwargs["timeout"] for c in run.call_args_list], [20, 60] * 2)

    def test_signal_retry_and_ordinary_nonzero_exit(self):
        vm = load_verify_manual()
        killed = SimpleNamespace(returncode=-9, stdout="", stderr="")
        valid = SimpleNamespace(returncode=0, stdout="--comments", stderr="")
        unknown = SimpleNamespace(returncode=2, stdout="", stderr="unrecognized subcommand")
        with patch.object(vm, "aida_binary", return_value="aida"), patch.object(
            vm.subprocess, "run", side_effect=[killed, valid, killed, killed, unknown],
        ) as run:
            self.assertEqual(vm.help_flags("show"), {"--comments"})
            self.assertEqual(run.call_count, 2)
            with self.assertRaisesRegex(SystemExit, "FAIL help probe.*aida add --help.*signal 9"):
                vm.help_text("add")
            self.assertTrue(vm.subcommand_unrecognized("show missing"))
            self.assertEqual([c.kwargs["timeout"] for c in run.call_args_list], [20, 60, 20, 60, 20])

    def test_extension_with_non_utf8_stderr_does_not_break_chapter(self):
        vm = load_verify_manual()
        with tempfile.TemporaryDirectory() as td, patch.dict(vm.os.environ, {"PATH": td, "AIDA_BIN": "aida"}):
            binary, extension, chapter = (Path(td) / name for name in ("aida", "aida-legacy", "manual.md"))
            binary.write_text("#!/bin/sh\ncase \"$*\" in\n'legacy --help') exec aida-legacy ;;\n"
                              "'show --help') echo 'Usage: aida show --comments' ;;\nesac\n")
            extension.write_text("#!/bin/sh\nprintf '\\377' >&2\necho 'Legacy help'\n")
            binary.chmod(0o755)
            extension.chmod(0o755)
            chapter.write_text("### `aida show`\nSee `legacy` and `--comments`.\n")
            with patch.object(sys, "argv", [str(SCRIPT), str(chapter)]), contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(SystemExit, "^0$"):
                    vm.main()
            self.assertEqual(vm.help_text("legacy"), "Legacy help\n")

    def test_parallel_output_matches_sequential(self):
        with tempfile.TemporaryDirectory() as td, patch("os.cpu_count", return_value=2):
            files = [Path(td) / f"{n}.md" for n in range(3)]
            for file in files:
                file.write_text(f'### `aida show`\nMention `miss-{file.stem}` and `--bogus`.\n')
            outputs = []
            for vm in (load_verify_manual(), load_verify_manual()):
                active, second_finished = set(), Event()
                def fake_help(args, **_kwargs):
                    if args[1:2] == ["show"] and args[-2].startswith("miss-"):
                        word = args[-2]
                        active.add(word)
                        self.assertLessEqual(len(active), 2)
                        if outputs and word == "miss-0":
                            self.assertTrue(second_finished.wait(3))
                        active.remove(word)
                        if word == "miss-1":
                            second_finished.set()
                    return SimpleNamespace(returncode=0, stdout="", stderr="")

                mapper = vm.ordered_map if outputs else lambda fn, items: list(map(fn, items))
                with patch.object(sys, "argv", [str(SCRIPT), *map(str, files)]), patch.multiple(
                    vm, aida_binary=lambda: "aida", ordered_map=mapper
                ), patch.object(vm.subprocess, "run", fake_help), contextlib.redirect_stdout(io.StringIO()) as out:
                    with self.assertRaisesRegex(SystemExit, "^1$"):
                        vm.main()
                outputs.append(out.getvalue())
            self.assertEqual(*outputs)


class VerifyManualCompletenessTest(unittest.TestCase):
    # trace:BUG-2121 | ai:codex
    HELP_ALL = """Requirements
  add            Add a new requirement
  import         Import from external sources
  help           Print help
  help-all       Full inventory grouped by topic

External commands
  gui                 external /home/joe/.cargo/bin/aida-gui
  host-bench          external /home/joe/.local/bin/aida-host-bench
"""

    def setUp(self):
        self.vm = load_verify_manual()
        binary_patch = patch.object(self.vm, "aida_binary", return_value="/fixture/aida")
        binary_patch.start()
        self.addCleanup(binary_patch.stop)

    def test_help_all_excludes_extensions_preserves_builtins(self):
        with patch.object(
            self.vm.subprocess, "run", return_value=SimpleNamespace(stdout=self.HELP_ALL)
        ) as run:
            self.assertEqual(self.vm.help_all_commands(), ["add", "import"])
        run.assert_called_once_with(["/fixture/aida", "help-all"], capture_output=True, text=True)

    def test_completeness_ignores_extensions_but_rejects_missing_builtin(self):
        for undocumented, expected_exit in [(False, 0), (True, 1)]:
            with self.subTest(undocumented=undocumented), tempfile.TemporaryDirectory() as td:
                chapter = Path(td) / "01-fixture.md"
                chapter.write_text("### `aida add`\n### `aida import`\n")
                output = io.StringIO()
                help_all = self.HELP_ALL
                if undocumented:
                    help_all += "\nRequirements\n  missing        Undocumented built-in\n"
                with contextlib.ExitStack() as stack:
                    stack.enter_context(patch.object(sys, "argv", [str(SCRIPT)]))
                    stack.enter_context(patch.object(self.vm, "CLI_DIR", td))
                    stack.enter_context(patch.object(
                        self.vm.subprocess, "run", return_value=SimpleNamespace(stdout=help_all)
                    ))
                    stack.enter_context(patch.object(self.vm, "all_surface_changing_specs", return_value=({}, True)))
                    stack.enter_context(patch.object(self.vm, "subcommand_misses", return_value=[]))
                    stack.enter_context(patch.object(self.vm, "help_command_paths", return_value=set()))
                    stack.enter_context(patch.object(self.vm, "flag_accuracy_misses", return_value=[]))
                    stack.enter_context(contextlib.redirect_stdout(output))
                    # trace:TASK-3840 | ai:codex
                    caught = stack.enter_context(warnings.catch_warnings(record=True))
                    warnings.simplefilter("always", ResourceWarning)
                    with self.assertRaises(SystemExit) as exit_result:
                        self.vm.main()
                self.assertEqual([str(w.message) for w in caught
                                  if issubclass(w.category, ResourceWarning)], [])
                self.assertEqual(exit_result.exception.code, expected_exit)
                self.assertIn("Checking aida binary: /fixture/aida", output.getvalue())
                self.assertNotIn("aida gui", output.getvalue())
                self.assertNotIn("aida host-bench", output.getvalue())
                if undocumented:
                    self.assertIn("FAIL completeness — 1 command(s)", output.getvalue())
                    self.assertIn("aida missing", output.getvalue())
                else:
                    self.assertIn("OK completeness — all 2 help-all commands documented", output.getvalue())


class VerifyManualFlagsTest(unittest.TestCase):
    # trace:TASK-3779 | ai:codex
    def test_permissions_show_citations_bind_to_config(self):
        vm = load_verify_manual()
        chapter = REPO / "docs/cli/07-project-setup.md"
        paths = {("add",), ("config",), ("config", "permissions", "show")}
        with patch.object(vm, "help_command_paths", return_value=paths), patch.object(
            vm, "command_path_exists",
            side_effect=lambda command: tuple(command.split()) in paths,
        ):
            documented = vm.parse_chapters([str(chapter)])
        citations = [
            citation for citation in documented["config"]
            if citation["path"] == "config permissions show"
        ]
        self.assertTrue({"--verbose", "--json"}.issubset(
            {citation["flag"] for citation in citations}
        ))

    def setUp(self):
        self.vm = load_verify_manual()
        binary_patch = patch.object(self.vm, "aida_binary", return_value="aida")
        binary_patch.start()
        self.addCleanup(binary_patch.stop)
        self.old_help_flags = self.vm.help_flags
        self.old_help_command_paths = self.vm.help_command_paths
        self.vm.help_flags.cache_clear()

    def tearDown(self):
        self.vm.help_flags = self.old_help_flags
        self.vm.help_command_paths = self.old_help_command_paths

    def test_command_paths_accept_unindented_help_commands_rows(self):
        def help_commands(_args, capture_output, text=None, encoding=None, **_kwargs):
            self.assertTrue(capture_output)
            self.assertTrue(text or encoding)

            class Result:
                returncode = 0
                stdout = ""

            if _args == ["aida", "help", "commands"]:
                Result.stdout = """aida add                              Add a new requirement
aida advisor register                 Record the current session
  aida queue done                      Mark queue item done
"""
            elif _args == ["aida", "help-all"]:
                Result.stdout = """  add  Add a new requirement
  advisor  The advisor seat
  queue  Personal work queue commands
"""
            elif _args[-1:] == ["--help"]:
                command = " ".join(_args[1:-1])
                Result.stdout = f"Usage: aida {command} [OPTIONS]\n"

            return Result()

        old_run = self.vm.subprocess.run
        self.vm.subprocess.run = help_commands
        try:
            self.assertEqual(
                self.vm.help_command_paths(),
                {
                    ("add",),
                    ("advisor",),
                    ("advisor", "register"),
                    ("queue",),
                    ("queue", "done"),
                },
            )
        finally:
            self.vm.subprocess.run = old_run

    def test_false_positive_flags_resolve_through_command_subtree(self):
        paths = {("add",), ("advisor",), ("advisor", "register")}
        flag_map = {
            "add": {"--type", "--title", "--format"},
            "advisor": {"--format"},
            "advisor register": {"--uuid", "--format"},
        }

        def fake_help_flags(cmd_path):
            return flag_map.get(cmd_path, set())

        self.vm.help_flags = fake_help_flags
        self.vm.help_command_paths = lambda: paths

        with tempfile.TemporaryDirectory() as td:
            chapter = Path(td) / "manual.md"
            chapter.write_text(
                "\n".join(
                    [
                        "### `aida add`",
                        "`--type` creates the typed spec.",
                        "`--title` overrides the positional title.",
                        "Global `--format` works under the add command.",
                        "### `aida advisor`",
                        "`aida advisor register --uuid abc --format json` records a session.",
                    ]
                )
            )
            documented = self.vm.parse_chapters([str(chapter)])

        self.assertEqual(self.vm.flag_accuracy_misses(documented, paths), [])



class VerifyManualStaticFlagsTest(unittest.TestCase):
    """No-build hidden-flag guard run by the pre-push tier. trace:BUG-1937 | ai:claude"""

    CLAP_SOURCE = """
pub enum Commands {
    /// Cut a release.
    Release {
        /// Preview only.
        #[clap(long)]
        preview: bool,
        /// No-op kept for compatibility.
        // a plain comment between attribute and field
        #[clap(long, hide = true)]
        skip_xplat_check: bool,
        #[clap(
            long = "after-pr",
            value_name = "N",
            help = "a long help that says hide = true in prose"
        )]
        after_pr: Option<u64>,
        #[arg(long, alias = "old-name", visible_alias = "shown-name")]
        new_name: bool,
        #[clap(long)]
        #[clap(hide = true)]
        split_hidden: bool,
        #[clap(long)]
        r#type: Option<String>,
        #[clap(hide = true)]
        positional: Option<String>,
    },
    #[clap(hide = true)]
    Secret,
}
pub struct Other {
    #[clap(long, hide = true)]
    preview: bool,
}
"""

    def setUp(self):
        self.vm = load_verify_manual()
        binary_patch = patch.object(self.vm, "aida_binary", return_value="aida")
        binary_patch.start()
        self.addCleanup(binary_patch.stop)

    def test_static_clap_parse_visible_vs_hidden(self):
        visible, hidden = self.vm.clap_long_flags(self.CLAP_SOURCE)
        self.assertEqual(
            visible,
            {"--preview", "--after-pr", "--new-name", "--shown-name", "--type"},
        )
        self.assertEqual(
            hidden,
            {"--skip-xplat-check", "--old-name", "--split-hidden", "--preview"},
        )

    def _cites(self, lines):
        with tempfile.TemporaryDirectory() as td:
            chapter = Path(td) / "manual.md"
            chapter.write_text("\n".join(lines) + "\n")
            return self.vm.static_flag_citations([str(chapter)])

    def test_static_hidden_flag_citation_fails(self):
        visible, hidden = self.vm.clap_long_flags(self.CLAP_SOURCE)
        cites = self._cites(
            [
                "### `aida release`",
                "Pass `--skip-xplat-check` to skip the gate.",
                "Run aida release --old-name in prose.",
            ]
        )
        misses = self.vm.static_hidden_flag_misses(cites, visible, hidden)
        self.assertEqual(
            [(m["flag"], m["parent"], m["line"]) for m in misses],
            [("--skip-xplat-check", "release", 2), ("--old-name", "release", 3)],
        )

    def test_static_flag_visible_elsewhere_passes(self):
        # `--preview` is hidden on one struct but visible on another command.
        visible, hidden = self.vm.clap_long_flags(self.CLAP_SOURCE)
        cites = self._cites(["### `aida release`", "`aida release --preview` previews."])
        self.assertEqual(self.vm.static_hidden_flag_misses(cites, visible, hidden), [])

    def test_static_scope_and_external_tool_spans_ignored(self):
        visible, hidden = self.vm.clap_long_flags(self.CLAP_SOURCE)
        cites = self._cites(
            [
                "Intro prose citing `--skip-xplat-check` outside any command.",
                "### `aida release`",
                "`git push --split-hidden` is git's flag, not ours.",
                "## Notes",
                "`--skip-xplat-check` after the section ended.",
            ]
        )
        self.assertEqual(self.vm.static_hidden_flag_misses(cites, visible, hidden), [])

    def test_static_mode_passes_on_current_manual(self):
        files = sorted(str(p) for p in (REPO / "docs" / "cli").glob("[0-9][0-9]-*.md"))
        self.assertTrue(files)
        self.assertEqual(self.vm.main_static(files), 0)


class VerifyManualSubcommandTest(unittest.TestCase):
    """Cited subcommands must exist in the CLI. trace:BUG-1949 | ai:claude"""

    # A fake CLI: `session` and `role` (with a nested `scope`) have verbs;
    # `show` takes a positional, so it never rejects a word as a subcommand.
    KNOWN = {
        "session",
        "session conversations",
        "session resume",
        "session prune",
        "session gc",
        "role",
        "role scope",
        "role scope set",
        "role scope clear",
        "role show",
        "show",
        "pr",
    }
    WITH_VERBS = {"session", "role", "role scope"}

    def setUp(self):
        self.vm = load_verify_manual()
        binary_patch = patch.object(self.vm, "aida_binary", return_value="aida")
        binary_patch.start()
        self.addCleanup(binary_patch.stop)

    def known(self, path):
        return path in self.KNOWN

    def unrecognized(self, path):
        parent = path.rsplit(" ", 1)[0] if " " in path else ""
        return parent in self.WITH_VERBS and path not in self.KNOWN

    def _misses(self, lines):
        with tempfile.TemporaryDirectory() as td:
            chapter = Path(td) / "manual.md"
            chapter.write_text("\n".join(lines) + "\n")
            cites = self.vm.subcommand_citations([str(chapter)])
        return [
            (m["path"], m["line"])
            for m in self.vm.subcommand_misses(cites, self.unrecognized, self.known)
        ]

    def test_subcommand_citations_flag_cut_session_verb(self):
        # The original drift: a cut verb in a slash list, a `vs` bullet, an
        # explicit backtick invocation and a fenced example all fail.
        misses = self._misses(
            [
                "### `aida session`",
                "Conversations (`conversations` / `resume` / `prune` / `forget`).",
                "- `prune` vs `forget` — bulk vs one-by-id.",
                "Run `aida session forget <id>` to drop one.",
                "```bash",
                "$ aida session forget abc",
                "```",
            ]
        )
        self.assertEqual(
            misses,
            [
                ("session forget", 2),
                ("session forget", 3),
                ("session forget", 4),
                ("session forget", 6),
            ],
        )

    def test_subcommand_citations_extract_verb_lists(self):
        # Real verbs, a nested `scope` list, positionals and PATH extensions pass.
        misses = self._misses(
            [
                "### `aida session`",
                "Conversations (`conversations` / `resume` / `prune`); cleanup is `gc`.",
                "`aida show forget` reads a spec; `aida deploy --dry-run` is an extension.",
                "### `aida role`",
                "- `scope` (`set` / `show` / `clear`) — standing filter.",
                "Roles (`advisor` / `implementer` / `reviewer`) are names, not verbs.",
            ]
        )
        self.assertEqual(misses, [])

    def test_subcommand_misses_reports_unrecognized_only(self):
        # A minority-known list is not a verb list; a top-level command cited
        # beside a subcommand is a cross-reference; a nested miss is reported.
        misses = self._misses(
            [
                "### `aida session`",
                "Reads (`list` / `search` / `resume`) are graph reads.",
                "The `pr` / `resume` / `prune` verbs.",
                "### `aida role`",
                "- `scope` (`set` / `clear` / `wipe`) — standing filter.",
                "## Notes",
                "`set` / `wipe` outside a command section is not a citation.",
            ]
        )
        self.assertEqual(misses, [("role scope wipe", 5)])

    def test_subcommand_unrecognized_reads_clap_error(self):
        class Result:
            def __init__(self, stderr):
                self.stderr = stderr
                self.stdout = ""
                self.returncode = 2 if stderr else 0

        def fake_run(args, **_kwargs):
            if args == ["aida", "session", "forget", "--help"]:
                return Result("error: unrecognized subcommand 'forget'\n")
            return Result("")

        old_run = self.vm.subprocess.run
        self.vm.subprocess.run = fake_run
        self.vm.subcommand_unrecognized.cache_clear()
        try:
            self.assertTrue(self.vm.subcommand_unrecognized("session forget"))
            self.assertFalse(self.vm.subcommand_unrecognized("session prune"))
        finally:
            self.vm.subprocess.run = old_run
            self.vm.subcommand_unrecognized.cache_clear()


if __name__ == "__main__":
    unittest.main()
