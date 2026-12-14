# AIDA

**Your source code belongs in git. So does your intent. AIDA keeps them bound together.**

Putting a spec file in a repo is simple. Keeping code and intent genuinely aligned across many concurrent AI agents—without collisions, drift, or agents rubber-stamping their own work—is complex. AIDA is the result of over a year solving this at scale—now running nearly 24×7, improving its own codebase as it refines that process.

It is alpha software, Linux-only, and released under the MIT licence.

**Battle-tested on itself** (over 12 months building AIDA with AIDA):

- **10,700+** specs tracked in git (**7,000+** completed or done, **2,000+** rejected)
- **5,400+** commits on `main` across 3 AI agent families (Claude, Codex, Antigravity) — **79%+** traced to a spec
- **20,300+** automated Rust tests guarding the codebase, with **~28 commits/day** over the last 90 days

## What it provides

- **A git-canonical requirements graph.** Specs (stories, tasks, bugs, spikes,
  epics, decisions) are YAML objects on an orphan `aida-store` branch with
  stable IDs and typed relationships. A local SQLite cache makes reads fast and
  is rebuildable from available canonical store history. Cloning the repository brings the graph with it.
- **Code-to-intent links.** A `// trace:<SPEC-ID>` comment ties code to the spec
  it implements, and commits carry the spec ID in a trailer. `aida why
  <file>:<line>` reads that link back and shows the intent behind a line.
- **Isolated work sessions.** Each piece of work runs in its own git worktree
  (`aida worktree`, `aida agent new`), so parallel agents do not share a checkout.
- **Enforced review and merge gates.** Work lands through pull requests with
  an independent reviewer, required CI checks, and merge-hold markers for
  supervised work (`aida pr`, `aida merge-hold`).
- **Human-controlled mandates.** `aida mandate start` is a time-boxed grant,
  started and stopped only by a human at an interactive terminal, that lets the
  advisor seat ship held PRs with an attested independent approval.
- **Typed dispatch.** `aida do <SPEC>` routes a spec to the right harness based
  on its execution mode (drain, drive, guided, operator, or decide) and tells
  you what will be asked of you before anything starts. Queues, leases, briefs,
  and an inter-agent mailbox coordinate the rest.
- **CLI and MCP surfaces.** The `aida` CLI is the primary tool surface for
  CLI-capable agents and operators. `aida mcp-serve` exposes the same requirements as MCP tools
  over stdio for MCP-native clients.

## Who it is for

Developers and small teams who run one or more AI coding agents on a real
codebase and want the decisions, requirements, and in-flight work to live in
the repository rather than in chat transcripts or a separate tracker.

## Install

AIDA supports Linux only. Prebuilt binaries are available for x86_64. On arm64, build from source.

### Prebuilt binary

The install script detects your platform, downloads the matching release, and
installs `aida` into `~/.local/bin/`:

```bash
curl -fsSL https://raw.githubusercontent.com/joemooney/aida/main/scripts/install.sh -o install.sh && bash install.sh
```

If the download fails, the command stops with curl's error and installs
nothing. Pass `--version <tag>` to pin a release or `--prefix <dir>` to change
the install directory (`bash install.sh --prefix /usr/local/bin`). Without
direct GitHub access, download the release tarball from
[Releases](https://github.com/joemooney/aida/releases) on another machine, copy
it and `install.sh` over, and run `bash install.sh --archive
aida-linux-x86_64.tar.gz`. Make sure the install directory is on your `PATH`.
Later upgrades are `aida upgrade`.

### Build from source

Requires a stable Rust toolchain.

```bash
git clone https://github.com/joemooney/aida.git
cd aida
cargo install --path aida-cli
cargo install --path aida-porcelain
ln -sfn aida-porcelain "${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin/aida-flow"
```

No external `protoc` is needed: protobuf definitions are compiled with the
pure-Rust `protox` crate.

## Quick start

Start with your usual conversational coding agent. Discuss a change, agree on
acceptance criteria, and ask the agent to keep the intent and implementation
linked in AIDA. You develop and review the system; the agent handles the tracking
commands as part of the work.

The [getting-started guide](docs/getting-started.md) explains this journey and
labels the one-time operator setup separately. Open the live [product website](https://joemooney.github.io/aida/) or the
[local guide library](docs/showcase/library.html) for the rendered guides, including
[capabilities](docs/product-capabilities.md) and [integrations](docs/product-integrations.md).
GitHub renders the Markdown guides; it displays the HTML as source. Autonomous delivery is optional.

### Cloning an existing AIDA project

The store travels on the `aida-store` branch, so a normal clone is enough to
read it. Reads can attach the store and report stale or deferred cache context;
use `aida cache status` or `aida cache rebuild` when cache maintenance is needed:

```bash
git clone <repo-url> && cd <repo>
aida list
```

Before creating specs in a new clone, run `aida init` (or `aida node acquire`)
in that clone. Follow the [operator setup guide](docs/operator-setup.md) for
the project's attachment and clone-local identity. Allocation defaults to
UUID-bound WORK IDs; global allocation requires explicit HOME enrollment. These
policy names do not describe a person's physical workplace or sharing policy.

## Finding your way around

`aida --help` lists every command; `aida <command> --help` documents each one.
Useful starting points:

| Command | What it shows |
|---|---|
| `aida status` | Where you are: session, branch, PR/CI, queue, cache |
| `aida awaiting` | Everything currently waiting on you |
| `aida ps` | Active sessions and agents across the project |
| `aida autonomy` | The autonomy ladder and the knobs for each rung |
| `aida doctor` | Report-only diagnosis of multi-agent state drift |

## Documentation

Start with the [adopter documentation](docs/README.md#im-using-aida) for installation,
your first project, agent setup and everyday commands.

To contribute to AIDA itself, see [CONTRIBUTING.md](CONTRIBUTING.md) and
[OVERVIEW.md](OVERVIEW.md).

## License

MIT. See [LICENSE](LICENSE).
