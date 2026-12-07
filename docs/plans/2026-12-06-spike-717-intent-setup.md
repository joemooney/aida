# Easy setup for work messages: a dedicated inbox repository

Owner: SPIKE-717. Status: signed off by the advisor on 2026-12-06 with eight conditions, which are worked in below. Design only.

## Decision it builds on

Joe, 2026-12-06: work messages stay on GitLab and never reach GitHub. A dedicated repository that does not exist on GitHub is fine. He would like a naming standard that other data, such as code reviews or attachments, could use later.

## The idea

The inbox is its own small AIDA project with one remote, the GitLab repository. Messages, receipts and accepted requests all live there. The public AIDA repository and its store are never involved.

Tried in a closed sandbox with the installed binary and no new code: home initialized AIDA in a clone of an empty repository, both sides enrolled, work published, home accepted and pushed. The accepted request was in the inbox repository's own store, and work saw the receipt. Work needed only a clone, not `aida init`.

A second test with made-up text went through the real GitLab project, with two throwaway clones on the home machine. It worked too.

## Setup

| Who | Command | What it does |
|---|---|---|
| Once (done on 2026-12-06) | Create a private GitLab project. Protect `main` and `aida-store` so that only maintainers can push. | Colleagues get the Developer role in this project only. |
| Home, once | `aida intent setup home <url>` | Clones into `~/.aida/repos/`, initializes the store, creates its ID, enrolls, and writes that ID to a small file on `main`. This first commit also keeps GitLab from making a message branch the default. |
| Each sender, once | `aida intent setup sender <url>` | Clones, shows home's ID, creates its own ID, enrolls. |
| Sender | `aida intent send "title" --file text.md` | Works from any folder: shows the text, asks for a yes, publishes. |
| Home | `aida intent inbox` | Pulls, then lists messages with age and sender. A new sender appears as "new"; Joe gives it a name or ignores it. |

Nobody types IDs, exchanges codes or changes a umask. Access to the GitLab project is the only credential.

- `setup home` never touches the AIDA project: no remote, crontab, bridge or config there, and no hourly jobs. It refuses inside an existing AIDA project, and it refuses a URL that is a remote of one on this machine.
- If the file later names another home ID, the sender stops and says so. It never switches by itself.
- Names that Joe gives to senders stay in a local file at home, never in a commit.

## Name and place

A side repository is called `<project>-<purpose>`, here `aida-inbox`. Each machine keeps it as an ordinary clone in `~/.aida/repos/<project>-<purpose>/`. The URL is stored only in that clone. Later uses could be `aida-reviews` or `aida-attachments`; only the inbox is built now.

Not a submodule in `.aida/`, for four reasons:
- `.gitmodules` is committed, so the public repository would show the private URL.
- A submodule pins one commit. Each new message would need a commit in the public repository to move the pin.
- AIDA refuses to end or take over sessions in clones where it finds submodules (`Probe::HasSubmodules`).
- This project has over 400 worktrees on the home machine. Each would have its own `.aida/` and could get its own copy. Colleagues have no AIDA checkout at all.

## The four rules

1. **Receipts.** Home decides only from what it recorded itself. A receipt from the remote never hides a message or blocks processing.
2. **Requests only.** A message waits until a person accepts it. Accepting writes a draft in the inbox and nothing else. To act on it, a person writes a new spec in the AIDA project, in words that may be public. There is no copy command.
3. **Unverified.** With sender checks off, each list and each accepted request says "unverified".
4. **Never public.** Home does not guess where a message came from: every message that arrives through this channel counts as work text. `process` with create or comment runs only in a clone marked as an inbox, and refuses everywhere else.
   - The mark is local to the clone and never read from a file that came through the remote.
   - Right before it writes, and again before it pushes, home checks the push URLs of every remote and mirror as Git resolves them, rewrite rules included. Any URL other than the enrolled one, or one it cannot read, means refuse.
   - The push goes to the checked URL, not to a remote name that could have changed in between.

Message text is shown with control characters escaped and has a size limit. This feature never passes it to an agent or a shell.

## Sender checks (setting, off by default)

`sender_checks = "off"` or `"signed"` in home's inbox settings. With `signed`, setup on the sender's side also creates a signing key, and home remembers the key when Joe names the sender. Later messages with another key or none are refused. A new key for a known sender needs a person at home to confirm it. Unsigned messages still waiting when checks are switched on are refused, also later. Checks can be switched on later without a new setup for home; senders run setup once more.

## Limits today

- One home clone reads one sender. Several senders need slice 4.
- Until slices 1 to 3 have landed, setup is the manual sequence tried above.
- The double write and the slow history are separate bugs and come first, as ruled.

## Slices, in order

At most 200 changed lines each, tests included. Test data has no work machine names or addresses.

| # | Change | Tests |
|---|---|---|
| 1 | Rule 4: the inbox mark, the URL checks and the refusals. May be built now; lands after the double-write fix if both touch the same functions. Needs a clean review. | An ordinary clone refuses, also with a mark that came through the remote; an inbox accepts. An added push URL, mirror or rewrite rule refuses, also when it appears between writing and pushing. |
| 2 | Rule 1: remote receipts no longer decide at home. | A forged receipt is on the hub: home still lists the message and can accept it, once. |
| 3 | `setup home` and `setup sender`, safe to repeat, also with umask 0002. | Two commands, then a round trip. A second run changes nothing. Refused inside an AIDA project and for its remote's URL. A changed home ID stops the sender. |
| 4 | Home reads several senders; naming a new one. | Two senders, one ignored; one damaged branch does not block the other; names are in no commit. |
| 5 | `send` and `inbox`, with age and "unverified". | From an unrelated folder; a "no" publishes nothing; control characters are escaped; text over the limit is refused. |
| 6 | `sender_checks = "signed"`. | Right key, wrong key, no key. A changed key waits for a person. Waiting unsigned messages are refused. |

## Decisions needed

- Joe: say yes before the first real message from work. Until then, only made-up text is sent.
