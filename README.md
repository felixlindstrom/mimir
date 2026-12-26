# mimir

![mimir board view](docs/screenshot.png)

A keyboard-first terminal multiplexer for coding agents (Claude Code, `agy`), with a
build factory that turns a request into a reviewed pull request.

- **Sessions.** Run agents and shells in panes, grouped by project, each optionally in its
  own git worktree. A background daemon owns the PTYs, so agents keep running when you
  detach and resume after a restart.
- **Status at a glance.** Agent hooks tell mimir whether each pane is working, idle or
  waiting for you. Things that need you float to the top of the sidebar.
- **Build factory.** Describe a change. An orchestrator plans it, parallel workers build it,
  a reviewer checks it for a bounded number of rounds, and you approve it at a gate that
  runs your tests and lint before opening the PR or merging locally.

Linux only.

## Install

With Nix:

```sh
nix run github:felixlindstrom/mimir
# or
nix profile install github:felixlindstrom/mimir
```

With Cargo:

```sh
cargo install --path .
```

Runtime requirements: `git`, plus `gh` for opening PRs, plus the agents you use
(`claude`, `agy`).

## Usage

```sh
mimir                      # open the TUI (starts the daemon if needed)
mimir new "add rate limiting to the public API"   # queue a factory run
mimir new LIN-123          # ...or from a Linear issue
mimir runs                 # list runs
mimir send r-1a2b "use the existing Redis client"  # message a run's orchestrator
mimir usage                # Claude plan limits
mimir kill                 # stop the daemon; agents resume on next start
```

In the TUI the leader key is `Ctrl-Space`. `Ctrl-K` opens the command palette and `?`
lists the keys for the current view.

`mimir new` options:

| Flag | Effect |
| --- | --- |
| `-p, --project <name\|path>` | Target project (default: the repo you are in) |
| `--merge` | Merge locally at the gate instead of opening a PR |
| `--in-place` | Work on the checked-out branch instead of a new worktree |
| `--skip-review` | Skip the reviewer |
| `--reviewer builtin\|syna` | Choose the reviewer |
| `--approve-findings` | Pick which review findings go back to the workers |

### Hand off a Claude Code session

`mimir install-hooks claude` installs a `mimir-handoff` skill. Say "send this session to
mimir" in any Claude Code session and it moves into mimir, resumed in the same directory.

### Hub sessions

A hub is a session that never ends by itself: one long-lived orchestrator you talk to, which
starts child agents and follows them up. Create one with `N` and kind **Hub**, or turn the
session you are in into one with `H` (the agent restarts and resumes the same conversation).
Only archiving it (`X`) ends it.

Opening a hub shows its overview: the orchestrator's summary and threads, a card per agent
(children and the agent's built-in subagents), queued results, tokens and the activity log.

| Key | On the overview |
| --- | --- |
| `Tab` / `Shift-Tab`, `1`-`9` | Focus a card (the same number again opens it) |
| `Enter` | Open the focused agent: its terminal, or a subagent's transcript (read-only) |
| `O` | Open the orchestrator |
| `Esc` (or the leader key) | Back from an agent to the overview |
| `x` | Close the focused child (its worktree stays) |
| `d` | Diff of the focused child's folder |
| `L` | The whole activity log |
| `X` | Archive the hub |

The agents use `mimir hub` themselves; it only works inside a hub's own panes:

```sh
mimir hub spawn --name api [--worktree] [--model sonnet] [--effort high] "<task>"  # or - for stdin
mimir hub send api "<follow-up>"
mimir hub list
mimir hub close api
mimir hub status --summary "<where things stand>"   # or --json - with summary and threads
mimir hub done "<result>"                           # a child reports; typed into the orchestrator
mimir hub log "<note>"
```

Hubs need the `claude` agent.

## Configuration

`~/.config/mimir/config.toml`. Everything is optional.

```toml
leader = "ctrl-space"
default_agent = "claude"
projects_dirs = ["~/Projects"]   # every git repo in here is a project
notifications = true

[agents.claude]
command = "claude"
args = []
settings = []   # extra --settings files to merge, e.g. one your claude wrapper passes

[factory]
worker_slots = 3          # workers running at once, across all runs
max_review_rounds = 3
reviewer = "builtin"      # or "syna"
approve_findings = false
test_cmd = "cargo test"   # run at the gate
lint_cmd = "cargo clippy"
pr_base = "main"

[factory.projects.shop]   # per-project overrides
test_cmd = "npm test"

[keys]                    # override key bindings: action = "key"
```

## Development

```sh
cargo build
cargo test --workspace
cargo run -- daemon --foreground   # daemon with logs on stderr
```

Set `MIMIR_DATA_DIR` and `MIMIR_SOCKET` to run an isolated instance. `tests/fake-agent.sh`
stands in for `claude` and drives a full factory run, or a hub with one child, without using
tokens.

See `CLAUDE.md` for an architecture overview.

## License

[MIT](LICENSE)
