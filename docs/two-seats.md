# Two seats in a new project

<!-- trace:TASK-4398 | ai:codex -->

**1. Set up the project.** In your Git checkout, run `aida init`. For the
review and merge steps, use a project with a GitHub or GitLab remote you can
push to. If setup leaves files uncommitted, commit and push them to the default
branch before starting the seats. See [Your first project](first-project.md).

**2. Start the advisor.** In one terminal at the project root, run
`aida agent new claude --role advisor` with Claude Code installed and signed in.
Confirm the one-time grant if prompted. Leave this terminal open for the advisor.

**3. Approve and queue the work.** Ask the advisor to run these commands, or run
them yourself from a terminal with an advisor grant. Replace `<SPEC>` with the
spec's ID.

```sh
aida edit <SPEC> --status approved
aida queue add <SPEC> --for implementer
```

**4. Start the implementer.** In a separate terminal at the project root, run
the commands below. The first command lets that terminal start both seats.

```sh
eval "$(aida role enter advisor --delegate-seat implementer --delegate-seat reviewer)"
aida queue work <SPEC> --role implementer --vendor <vendor>
```

Use an installed, signed-in vendor CLI such as `claude` or `codex`. The
implementer runs in its own worktree, a separate checkout of the project.

When its work is done, the implementer [opens the pull request](cli/04-git-lifecycle.md#aida-ship).

**5. Review and merge.** After the implementer ends, start a separate reviewer
from the same terminal with `aida queue work PR-<N> --role reviewer` (use
`MR-<N>` on GitLab). The reviewer decides whether to approve the current changes
or ask for another pass. You decide when to merge. After approval, run
`aida pr ship <N>` to merge when the project's checks and policy allow it.
If ship says it needs a full CI run, add the `ci:full` label, wait for that run to pass, then run `aida pr ship <N>` again.
See the [review process](review-process.md) and
[authority and seats](advanced/authority-and-seats.md).

**6. Answer a waiting seat.** If an interactive seat asks in its terminal,
reply there. If the advisor records a question for you, it appears in the
decision inbox. From your own terminal, run `aida questions list` to see it
and `aida questions answer` to choose an answer.
