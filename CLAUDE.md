# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Mimir is a keyboard-first terminal multiplexer and "build factory" for coding agents (Claude Code, `agy`). It is a single `mimir` binary (`src/`) on top of a Cargo workspace (edition 2024), Linux only.

## Commands

The dev shell comes from `flake.nix` (`.envrc` uses `use flake`). It provides cargo, clippy, rustfmt, git and gh.

- Build: `cargo build`
- Run the TUI (starts the daemon if it isn't running): `cargo run`
- Run the daemon in the foreground with logs on stderr: `cargo run -- daemon --foreground`
- Stop the daemon: `cargo run -- kill`
- All tests: `cargo test --workspace`
- One crate: `cargo test -p mimir-core` (also `mimir-daemon`, `mimir-tui`, or `mimir` for `src/cli.rs`)
- One test: `cargo test -p mimir-tui sidebar_with_runs`
- Print rendered TUI screens from the UI tests: `MIMIR_DUMP_RENDER=1 cargo test -p mimir-tui -- --nocapture`
- Lint and format: `cargo clippy --workspace --all-targets` and `cargo fmt`

Tests are unit tests in `#[cfg(test)]` modules next to the code. Some daemon tests spawn PTYs and git repos, which is why the Nix build sets `doCheck = false`.

## Architecture

### Crates
- `mimir-core`: shared types with no UI and no async runtime: `model` (AppState, sessions, panes), `protocol`, `config` (`~/.config/mimir/config.toml`, `Paths`), and `factory` (the build-factory data model, the pure `engine` and agent `prompts`).
- `mimir-daemon`: the long-running process. It owns PTYs, git worktrees, agent adapters, persisted state and the factory executor (tokio).
- `mimir-tui`: the ratatui client.
- `src/main.rs` + `src/cli.rs`: clap dispatch, plus the `new`, `runs`, `report` and `hub` commands, which talk to the daemon socket directly.

### Daemon and client
- The client and daemon exchange newline-delimited JSON (`ClientMsg`/`ServerMsg` in `mimir-core/src/protocol.rs`) over a Unix socket (`$MIMIR_SOCKET`, else `$XDG_RUNTIME_DIR/mimir.sock`).
- The daemon streams raw PTY bytes. Each client does its own terminal emulation (vt100), so the daemon stays UI-agnostic.
- `daemon::ensure_running` double-forks a detached `mimir daemon`. Without `--foreground`, the daemon logs to `<data_dir>/daemon.log`.
- State is saved to `<data_dir>/state.json` (debounced) and is broadcast to clients as `ServerMsg::State`. `MIMIR_DATA_DIR` overrides the data dir, which isolates tests and experiments.
- Daemon modules: `server` (shared `Inner` state behind a mutex, accept loop, handlers), `pty` (spawn, reader, writer and waiter threads), `store`, `worktree`, `naming` (short keyword branch/worktree names), `agents` (+ `agents/claude.rs`, `agents/agy.rs`), `state_machine` (pure pane-status detection), and `factory`.

### Agent adapters and hooks
- `agents/*` know how to launch and resume each agent, and how to turn its hook payloads into an agent-neutral `AgentEvent` (SessionStarted, Working, Idle, NeedsInput).
- Agents call `mimir hook --agent <name>`, which forwards the stdin payload to the daemon as `ClientMsg::Hook`.
- Claude Code reads only one `--settings`, so a `claude` wrapper's own `--settings` is lost when mimir adds its hooks file. `[agents.claude] settings = [paths]` (and any `--settings <x>` in its `args`, which is stripped from argv) name files or inline JSON that `claude.rs` `merge_settings` merges into the generated file (user files first, mimir hooks and lean `enabledPlugins` overrides last; arrays concatenate deduplicated). Lean launches also disable plugins enabled only in those files. Unreadable files are skipped. Without extra settings the launch is unchanged.
- `state_machine` maps those events to a pane's `Status`.
- Panes without hooks go from Working to Idle after 3 seconds without output.
- `mimir adopt` hands a plain Claude Code session (run from its Bash tool: `CLAUDE_CODE_SESSION_ID`, `CLAUDE_PID`; refused with `MIMIR_PANE_ID` set) over to mimir: `ClientMsg::AdoptSession` → `daemon/adopt.rs` acks at once, then in a task waits 2s, SIGTERMs (then SIGKILLs) the original claude and only if it exited creates a normal session with an agent pane resuming that `agent_session_id` in the original cwd. The pid is only signalled if `<claude config dir>/sessions/<pid>.json` has the same `sessionId` (`pid_owns_session`); the CLI also takes cwd and title from that file. A session id already in a non-archived pane is refused. `mimir install-hooks claude` writes the `mimir-handoff` skill (`HANDOFF_SKILL`, `~/.claude/skills/mimir-handoff/SKILL.md`) that runs `mimir adopt` when the user says "send this session to mimir".

### Build factory
A pipeline turns a request into a PR:
Queued → Intake (orchestrator) → Plan → Build (workers) ⇄ Review (reviewer, at most `max_review_rounds`) → Gate (manual) → Done/Failed/Discarded.

- Landing (PR created or local merge) sets Done but does not end the run: workers and the reviewer stop, the orchestrator lives on and is told the run landed. A Done run still takes the orchestrator's follow-up plan (`mimir report plan`, confirmed by the user → Build → Review → Gate again, `merged_into` cleared), `pr-draft`/`log` reports and `mimir send` messages. Landing again on an existing PR (`Run::pr_url`) only commits and pushes (`pr_commands(existing_pr)`). Only the user archives a run (`ClientMsg::ArchiveRun` → `Event::Archive`): it stops the orchestrator, archives the session and sets `Run::archived` (discard and intake reject set it too). `Run::is_closed()` (archived, Failed or Discarded) runs are inert: no reports, sends or pane resumes, and the TUI hides them unless showing archived runs.
- `mimir_core::factory::engine::step(&mut Run, Event, &EngineCfg, now) -> Vec<Effect>` holds all transition logic. It does no I/O and allocates pane ids itself. Put new pipeline behavior and its tests here.
- The review budget is a hard cap: when `max_review_rounds` rounds (since `round_base`) are used, or the workers' fixes left the diff unchanged / the reviewer only re-raised findings already sent (carried as unresolved via `Finding::repeat_of`, never re-sent), the run goes to the gate with `Run::review_halt` (budget reached / stalled). A review round only starts after `Effect::HashDiff` → `Event::DiffHashed` shows the worktree diff (tracked + untracked) changed since the last round (`Run::reviewed_diff`); user requests (full review, extra round) are `DiffCheck::forced` and skip that check, and a gate send-back grants a new budget.
- Findings approval (`Run::approve_findings`, New form / run options / `[factory] approve_findings` / `mimir new --approve-findings`; off by default): instead of rework, a round with new findings waits in Review with `Blocker::Findings`; `ClientMsg::ApproveFindings { skip }` overrides the skipped ones (`mark_overridden`, also their repeats) and sends the rest (or goes to the gate when nothing blocks); turning the option off, a full review or abort also move it on.
- `[factory] act_on` (default `[critical, major, minor, nit]`, syna's levels; `Finding::level()` falls back to major/nit from the severity) lists the review levels mimir acts on: findings at other levels are recorded `Finding::muted` (engine `reviewer_findings`), shown dimmed in the run, but never sent to a worker, never blocking and never in `findings_to_approve`.
- `mimir-daemon/src/factory.rs` runs that engine. It dispatches events under the lock and executes `Effect`s in order on one executor task (spawning panes, typing prompts, running gate checks, creating the PR or merging locally). It holds agent-driving effects while a run is paused, and `schedule` starts queued runs on a 500ms ticker when worker slots are free.
- Factory agents run with `MIMIR_ROLE`, `MIMIR_PANE_ID`, `MIMIR_RUN_ID` and related env vars. They report back with `mimir report <context|ask|plan|progress|done|findings|approve|pr-draft …>`.
- `MIMIR_FACTORY_DRY_RUN=1` logs the git/gh commands for CreatePr/MergeLocal instead of running them.
- Reviewer per run (`Run::reviewer`, `[factory] reviewer`, New form): the built-in reviewer pane or syna. With syna the Review stage spawns no pane: the engine emits `Effect::SynaReview` and `mimir-daemon/src/syna.rs` submits (first round) or `rereview`s the run's syna review over syna's NDJSON socket (`SYNA_SOCKET`, else `$XDG_RUNTIME_DIR/syna.sock`, else `/tmp/syna-<uid>.sock`; starts `[factory] syna_daemon_command` if absent), streams progress and feeds `Event::SynaDone` (same path as `mimir report findings`) or `SynaFailed` (escalation: retry, or the built-in reviewer for that round). The review id is persisted in `Run::syna`; a daemon restart reattaches instead of resubmitting, and finished runs archive the review. Wire types and the finding mapping are in `mimir_core::factory::syna` (no syna crate dependency). The interactive `syna` pane (`syna_command`) is unrelated.
- `mimir send <run> <text|-> [--from NAME]` messages a run's orchestrator from outside (`ClientMsg::SendToRun`; `<run>` is a full id, `r-abcd` or a prefix, see `AppState::find_run`). Delivery is decided by the daemon (`factory::send_to_run`, `orchestrator_busy`): with an idle orchestrator the engine types the message, together with any backlog, into it; otherwise it is kept in `Run::inbox` (persisted, shown in the TUI and activity log under the sender's name). The inbox is flushed on the orchestrator's `PaneIdle`, on its first hook after a restart without prompt (SessionStart in `on_hook`), after `Resume` (daemon-side `Event::FlushInbox`, skipped while the orchestrator is busy), at `Start` for a queued run (appended to its initial prompt), and when a hooked orchestrator marked Working has printed nothing for 15s (Esc sends no Stop hook). Busy means Working/Waiting, just (re)started or prompted and not yet reported, or a prompt already dispatched for the pane (`FactoryRt::prompts_inflight`, set at dispatch, cleared in `send_prompt`). Never delivered while paused; rejected for Failed/Discarded/archived runs (`engine::check_send`); a Done run takes messages until archived.
- `tests/fake-agent.sh` is a stand-in for `claude` that drives a full run without using tokens. Set it as `[agents.claude] command` in an isolated config, together with `MIMIR_DATA_DIR`/`MIMIR_SOCKET`. Its header comment describes the scenario.

### Hub sessions
A hub is a normal `Session` with `Session::hub` set (`mimir_core::hub::Hub`: orchestrator pane, summary, threads, children, built-in subagents, inbox, log, token history). It is not a factory `Run`: no stages, no landing, and nothing except the user's Archive ends it. A child that ends, fails or is closed never stops the orchestrator or the other children.

- `mimir-core/src/hub.rs` holds the data, `check` (which role may run which `HubCmd`) and the prompts; `mimir-daemon/src/hub.rs` runs it. Panes get `MIMIR_ROLE=hub|child` and `MIMIR_HUB_ID`; agents talk back with `mimir hub <spawn|send|close|list|status|done|log>` (`ClientMsg::Hub`, identified by `MIMIR_PANE_ID`; the hook auto-allows only `mimir hub` for these roles). At most 8 children are open; a child's own worktree is never removed.
- Delivery: child results and `mimir hub send` texts go to `Hub::inbox` and are typed only by a 500ms ticker, when the pane is idle (`factory::pane_busy`) and has no unsent text typed by the user (`PaneRt::draft`). Otherwise they are held (the overview shows how many). A child that stops or exits without `done` is reported to the orchestrator too.
- Conversion (`ClientMsg::MakeHub`): the agent is stopped and resumed with the same `agent_session_id`, pane and folder, plus the hub instructions. Refused while it works or waits, or has running subagents. Hubs need the `claude` adapter.
- `mimir-daemon/src/subagents.rs` finds Claude's own subagents by scanning `<session>/subagents/agent-*.jsonl` next to the transcripts of the hub's panes; `ClientMsg::ReadSubagent` pages through one for the TUI's read-only view.
- TUI: selecting a hub shows `Screen::Hub` (`app/hub.rs`, `ui/hub.rs`) with nothing attached (`ClientMsg::Detach`); an opened agent is `run_pane`, as on the run screen. Focus is kept by child/subagent id.
- `tests/fake-agent.sh` has a hub scenario (see its header).

### TUI
- `lib.rs` runs the event loop. An input thread and a connection thread feed one channel.
- `app` (+ `app/factory.rs`) holds all client state and key handling and does no I/O. Messages for the daemon go into `outbox`, so the logic can be unit-tested without a daemon.
- The hub overview and run page have a focused level like the board's (`App::page_focus`, `page_focused()`): unfocused, j/k move the sidebar; l (without changing the selection), Tab or a number move into the page, where hjkl/arrows move inside it until Esc, the leader or h at the left edge (h never enters). Run workers' and hub children's panes are watch only (`App::watch_only()`: no insert mode or paste, and `m` goes to the orchestrator). A pane opened from such a page (`run_pane`) keeps the keys too: j/k do nothing, h on the first tab goes back. Hub card movement uses the drawn column count (`ui::hub::grid_columns`). While the keys are elsewhere (`App::sidebar_away()`: a focused page or a pane opened from one, the board content level or insert mode) `draw_sidebar` dims the whole sidebar in one post-pass (`theme::SIDEBAR_AWAY_DIM`) and the selected row steps back.
- `ui/` renders the screens (board, run, intake, gate). `keymap` holds modal key bindings, which users can override with `[keys]` in the config.
