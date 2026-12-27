# mimir

![mimir run view](docs/screenshot.png)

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
cargo install --git https://github.com/felixlindstrom/mimir mimir
```

Runtime requirements: `git`, `gh` for opening PRs, `curl` for plan limits, and the agents you
use (`claude`, `agy`). The Nix package brings `git`, `gh` and `curl`.

### Agent setup

- **Claude Code** needs no setup: mimir passes its hooks each time it launches `claude`.
- **`agy`** needs a global hook, which does nothing outside mimir: run `mimir install-hooks agy`
  once. Without it, mimir guesses the status from terminal output.

## Usage

```sh
mimir                      # open the TUI (starts the daemon if needed)
mimir new "add rate limiting to the public API"   # queue a factory run
mimir new LIN-123          # ...or from a Linear issue
mimir runs                 # list runs
mimir send r-1a2b "use the existing Redis client"  # message a run's orchestrator
mimir usage                # Claude plan limits (--json for scripts)
mimir stats                # token usage of all Claude sessions, last 7 and 14 days
mimir kill                 # stop the daemon; agents resume on next start
```

`mimir new` options:

| Flag | Effect |
| --- | --- |
| `-p, --project <name\|path>` | Target project (default: the repo you are in) |
| `--merge` | Merge locally at the gate instead of opening a PR |
| `--in-place` | Work on the checked-out branch instead of a new worktree |
| `--skip-review` | Skip the reviewer |
| `--reviewer builtin\|syna` | Choose the reviewer (see [Reviewers](#reviewers)) |
| `--approve-findings` | Pick which review findings go back to the workers |

### Keys

The TUI has two modes. In **insert** mode every key goes to the pane. `Ctrl-Space` (the leader)
returns to **normal** mode, where the keys below apply. `?` lists the keys for the current view.

**Everywhere**

| Key | Action |
| --- | --- |
| `j` / `k` | Next / previous item in the sidebar |
| `J` / `K`, `g 1`-`g 9` | Next / previous project, jump to project n |
| `n` | Next item that needs you |
| `N` | New session, hub or factory run |
| `Ctrl-K` or `:` | Command palette |
| `/` | Find a session |
| `g b` / `g u` / `g s` | Board / usage / settings |
| `Space` or `z a` | Collapse or expand the project |
| `A` | Show or hide archived items |
| `C` | Compact all idle Claude sessions |
| `b`, `<` / `>` | Toggle the sidebar, make it narrower / wider |
| `Esc` | Back |
| `q` | Detach (agents keep running) |
| `Q` | Quit, optionally stopping the daemon |

**Sessions**

| Key | Action |
| --- | --- |
| `Enter` or `i` | Type into the pane (insert mode) |
| `t` | New pane (shell or agent) |
| `1`-`9`, `h` / `l` | Switch to pane n, previous / next pane |
| `x` / `r` | Close the pane / restart an exited one |
| `d` | Git diff in a new pane |
| `R` | Start a reviewer |
| `c` | Compact this session's Claude context |
| `Ctrl-U` / `Ctrl-D` | Scroll up / down |
| `H` | Turn the session into a hub |
| `X` | Archive or unarchive |

**Board**

| Key | Action |
| --- | --- |
| `1`-`4`, `h` / `l` | View: kanban, pipeline, timeline, lanes |
| `Enter` | Go into the board, then open the selected run |
| `hjkl` or arrows | Move, once inside the board |
| `f` | Filter: all, per project, needs you |
| `-` / `+` | Zoom the timeline, or change the worker slots (lanes) |

**Run**

| Key | Action |
| --- | --- |
| `a` | Respond to what the run is waiting on |
| `w` | Go to the pane of the agent that is asking |
| `h` / `l` | Previous / next worker; from the sidebar `l` moves into the page without changing the selection; with no worker selected `Enter` goes to the orchestrator, `h` at the left edge leaves it |
| `j` / `k` | Next / previous finding, once in the page |
| `1`-`9` | Focus worker n (again: attach to it) |
| `Enter` / `O` / `r` | Attach to the focused worker / orchestrator / reviewer |
| `m` | Message the orchestrator |
| `P` / `d` / `L` | Plan / diff / activity log |
| `o` | Shell in the worktree |
| `Tab` / `Shift-Tab` | Next / previous finding |
| `x` | Override the selected finding |
| `R` | Ask for a full review |
| `S` | Run options (review, merge plan) |
| `p` | Pause or resume |
| `X` | Abort an active run, archive a finished one |

Until you move into the page, `j` / `k` move the sidebar. `l`, `Tab` or a worker number
give the page the keys; `Esc`, the leader key or `h` at the left edge give them back to the
sidebar.

Only orchestrators are written to: a worker's or hub child's terminal is watch only (scrolling
works, typing and pasting do not).

A terminal opened from the page keeps the keys the same way: the sidebar is dimmed and `j` /
`k` leave it alone. `h` / `l` switch tabs; `Esc`, or `h` on the first tab, goes back.

**Intake** (the orchestrator has questions)

| Key | Action |
| --- | --- |
| `a`-`f` | Pick an option |
| `Enter` or `i` | Type an answer |
| `Tab` / `Shift-Tab` | Next / previous question |
| `Alt-Enter` or `Ctrl-S` | Submit the answers |
| `Alt-Shift-Enter` or `Ctrl-A` | Let it assume (noted in the PR) |
| `Shift-Backspace` or `Alt-Backspace` | Reject the request |

**Gate** (ready to land)

| Key | Action |
| --- | --- |
| `Alt-Enter` or `Ctrl-S` | Approve: open the PR, or merge locally |
| `d` | Open as a draft PR |
| `e` | Edit the title and body |
| `c` | Add a note to the body |
| `v` | Full diff |
| `s` | Send back to the workers with a note |
| `S` | Run options (review, merge plan) |
| `Shift-Backspace` or `Alt-Backspace` | Discard the run |

Intake and gate also take the run keys they don't redefine. Hub keys are under
[Hub sessions](#hub-sessions). On the settings page, `Enter` edits a setting and `x` resets it;
on the usage page, `r` refreshes.

### Reviewers

- **`builtin`** (default): a reviewer agent in its own pane.
- **`syna`**: a separate review daemon that mimir talks to over a socket. It is not publicly
  available yet, and mimir works fully without it.

### Permissions

Build factory agents run unattended. Before you start a run, know that:

- They start in Claude's `auto` permission mode, where Claude approves routine actions itself.
  Change it with `worker_permission_mode` and `planner_permission_mode`.
- mimir auto-approves their `mimir report` commands, and file edits by workers and the
  orchestrator inside the run's worktree (never in `.git`).
- Hub children get the worker permission mode and the same approval for edits in their folder. A
  hub's orchestrator keeps your normal permissions.

### Plan limits and your Claude login

To show plan limits, the daemon reads the login token Claude Code stores in
`~/.claude/.credentials.json` (or `$CLAUDE_CONFIG_DIR`) and sends it to Anthropic's usage
endpoint, at startup and every 5 minutes. It never changes the token or sends it anywhere else.
The endpoint is undocumented, so this can stop working at any time.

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
| `l` | Move from the sidebar into the page without changing the selected card |
| `Tab` / `Shift-Tab`, `1`-`9` | Focus a card (the same number again opens it) |
| `hjkl` or arrows | Move between the cards as laid out, once in the page; `h` at the left edge goes back to the sidebar |
| `Enter` | Open the focused agent: its terminal, or a subagent's transcript (read-only) |
| `O` | Open the orchestrator |
| `Esc` (or the leader key) | Back from an agent to the overview, or from the overview's cards to the sidebar |
| `h` / `l` | In an agent's terminal: switch tabs; `h` on the first tab goes back to the overview (`j` / `k` do nothing there) |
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

`~/.config/mimir/config.toml`. Everything is optional. The settings page (`g s`) edits most of it
and keeps your comments.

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
act_on = ["critical", "major", "minor", "nit"]   # other finding levels are shown but ignored
worker_permission_mode = "auto"    # claude --permission-mode
planner_permission_mode = "auto"   # orchestrator and reviewer
lean_agents = true        # start agents without MCP servers, connectors and plugins...
agent_mcp = []            # ...except these
orchestrator_model = "opus"   # also reviewer_model, worker_model (default: the agent's own)
reviewer_effort = "high"      # also orchestrator_effort, worker_effort
test_cmd = "cargo test"   # run at the gate
lint_cmd = "cargo clippy"
pr_base = "main"

[factory.projects.shop]   # per-project overrides
test_cmd = "npm test"

[keys]                    # override key bindings: action = "key"
new = "N, ctrl-n"         # several keys
goto_board = "g b"        # a sequence
```

The action names are in `Action::name` in `crates/mimir-tui/src/keymap.rs`.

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
