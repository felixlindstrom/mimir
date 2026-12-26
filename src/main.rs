//! The `mimir` binary: argument parsing and dispatch to the workspace crates.

mod cli;

use clap::{Parser, Subcommand};
use mimir_core::factory::{RunReviewer, Target};
use mimir_core::{config, protocol};
use mimir_daemon::{self as daemon, agents, hook};
use mimir_tui as client;

fn parse_reviewer(s: &str) -> Result<RunReviewer, String> {
    match s.to_ascii_lowercase().as_str() {
        "builtin" | "built-in" => Ok(RunReviewer::Builtin),
        "syna" => Ok(RunReviewer::Syna),
        _ => Err("expected `builtin` or `syna`".into()),
    }
}

#[derive(Parser)]
#[command(name = "mimir", about = "Keyboard-first multiplexer for coding agents")]
struct Cli {
    /// Open the TUI focused on this session (or run) id.
    #[arg(long, value_name = "ID")]
    focus: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the daemon (normally started automatically).
    Daemon {
        /// Stay in the foreground and log to stderr.
        #[arg(long)]
        foreground: bool,
    },
    /// Forward an agent hook payload (stdin) to the daemon. Used by agent hook configs.
    Hook {
        #[arg(long, default_value = "claude")]
        agent: String,
    },
    /// Install global hooks for an agent that needs them (e.g. agy).
    InstallHooks { agent: String },
    /// Stop the daemon (all agents are terminated; they resume on next start).
    Kill,
    /// Queue a build factory run: free text, a Linear key (LIN-123) or a Linear URL.
    New {
        /// The request (several words are joined).
        #[arg(required = true)]
        request: Vec<String>,
        /// Project name or path (default: the git repository containing the current directory).
        #[arg(short, long)]
        project: Option<String>,
        /// Merge into the base branch locally at the gate instead of opening a PR (ignored with --in-place).
        #[arg(long)]
        merge: bool,
        /// Work on the project folder's checked-out branch, uncommitted changes included, instead of a new worktree. Lands as a local commit on that branch.
        #[arg(long)]
        in_place: bool,
        /// Skip the reviewer: when the workers are done, go straight to the gate.
        #[arg(long)]
        skip_review: bool,
        /// Who reviews: `builtin` or `syna` (default: `[factory] reviewer` in the config).
        #[arg(long, value_name = "builtin|syna", value_parser = parse_reviewer)]
        reviewer: Option<RunReviewer>,
        /// Ask before review findings go back to the workers: pick which to act on and which to skip (default: `[factory] approve_findings` in the config).
        #[arg(long)]
        approve_findings: bool,
    },
    /// Send a message to a run's orchestrator (text, or `-`/nothing to read stdin). Works from any shell or agent.
    Send {
        /// Run id: as shown by `mimir runs` (r-abcd), a full id or an id prefix.
        run: String,
        /// The message (several words are joined); `-` or nothing reads stdin. `--from NAME` may come before or after it.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        text: Vec<String>,
        /// Who the message is from, as shown in the run's activity log (default: external).
        #[arg(long)]
        from: Option<String>,
    },
    /// Hand the Claude Code session this runs in over to mimir: mimir stops it and resumes it in a new session.
    Adopt {
        /// Claude Code session id (default: $CLAUDE_CODE_SESSION_ID).
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Directory the session was started in (default: from Claude's session file, else the current directory).
        #[arg(long, value_name = "DIR")]
        cwd: Option<std::path::PathBuf>,
        /// Title of the new session (default: Claude's session name, else the directory name).
        #[arg(long)]
        title: Option<String>,
        /// Do not stop the original claude process (you must have stopped it yourself).
        #[arg(long)]
        no_kill: bool,
    },
    /// List build factory runs.
    Runs,
    /// Show plan usage limits (Claude: current 5-hour session and weekly limits).
    Usage {
        /// Print the usage as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show token usage of all Claude sessions on this machine (last 7 and 14 days).
    Stats {
        /// Print the stats as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Report to the daemon from a factory agent pane (needs MIMIR_PANE_ID).
    Report {
        #[command(subcommand)]
        kind: cli::ReportCmd,
    },
    /// Run a hub from one of its agents: start and message children, report results and status (needs MIMIR_PANE_ID).
    Hub {
        #[command(subcommand)]
        cmd: cli::HubCliCmd,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        None => {
            daemon::ensure_running()?;
            client::run(cli.focus)
        }
        Some(Cmd::Daemon { foreground }) => daemon::run(foreground),
        Some(Cmd::Hook { agent }) => hook::run(&agent),
        Some(Cmd::InstallHooks { agent }) => {
            let exe = config::Paths::mimir_exe();
            println!("{}", agents::install_hooks(&agent, &exe)?);
            Ok(())
        }
        Some(Cmd::Kill) => protocol::send_oneshot(&protocol::ClientMsg::Shutdown),
        Some(Cmd::New {
            request,
            project,
            merge,
            skip_review,
            in_place,
            reviewer,
            approve_findings,
        }) => {
            daemon::ensure_running()?;
            let target = if merge {
                Target::LocalMerge
            } else {
                Target::Pr
            };
            cli::new_run(
                request.join(" "),
                project,
                target,
                skip_review,
                in_place,
                reviewer,
                approve_findings,
            )
        }
        Some(Cmd::Send { run, text, from }) => {
            daemon::ensure_running()?;
            cli::send(run, text, from)
        }
        Some(Cmd::Adopt {
            session,
            cwd,
            title,
            no_kill,
        }) => {
            daemon::ensure_running()?;
            cli::adopt(session, cwd, title, no_kill)
        }
        Some(Cmd::Runs) => {
            daemon::ensure_running()?;
            cli::runs()
        }
        Some(Cmd::Usage { json }) => {
            daemon::ensure_running()?;
            cli::usage(json)
        }
        Some(Cmd::Stats { json }) => {
            daemon::ensure_running()?;
            cli::stats(json)
        }
        Some(Cmd::Report { kind }) => cli::report(kind),
        Some(Cmd::Hub { cmd }) => cli::hub(cmd),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_flags(args: &[&str]) -> (Vec<String>, bool, bool) {
        let cli = Cli::try_parse_from(args).unwrap();
        match cli.cmd {
            Some(Cmd::New {
                request,
                merge,
                in_place,
                ..
            }) => (request, merge, in_place),
            _ => panic!("expected `new`"),
        }
    }

    fn send_args(args: &[&str]) -> (String, Vec<String>, Option<String>) {
        match Cli::try_parse_from(args).unwrap().cmd {
            Some(Cmd::Send { run, text, from }) => (run, text, from),
            _ => panic!("expected `send`"),
        }
    }

    fn hub_cmd(args: &[&str]) -> Result<cli::HubCliCmd, clap::Error> {
        let args = ["mimir", "hub"].iter().chain(args);
        match Cli::try_parse_from(args)?.cmd {
            Some(Cmd::Hub { cmd }) => Ok(cmd),
            _ => panic!("expected `hub`"),
        }
    }

    #[test]
    fn hub_parses_every_command() {
        use cli::HubCliCmd as H;
        match hub_cmd(&[
            "spawn",
            "--name",
            "api",
            "--worktree",
            "--model",
            "opus",
            "--effort",
            "high",
            "-",
        ])
        .unwrap()
        {
            H::Spawn {
                name,
                worktree: true,
                model,
                effort,
                task,
            } => {
                assert_eq!((name.as_str(), task), ("api", vec!["-".to_string()]));
                assert_eq!(model.as_deref(), Some("opus"));
                assert_eq!(effort.as_deref(), Some("high"));
            }
            _ => panic!("expected spawn"),
        }
        // Flags may follow the task.
        match hub_cmd(&["spawn", "fix", "it", "--name", "x"]).unwrap() {
            H::Spawn {
                name,
                worktree: false,
                task,
                ..
            } => assert_eq!((name.as_str(), task.join(" ").as_str()), ("x", "fix it")),
            _ => panic!("expected spawn"),
        }
        assert!(hub_cmd(&["spawn", "no", "name"]).is_err());
        match hub_cmd(&["send", "api", "use", "--fast", "mode"]).unwrap() {
            H::Send { child, text } => {
                assert_eq!((child.as_str(), text.len()), ("api", 3));
            }
            _ => panic!("expected send"),
        }
        assert!(
            matches!(hub_cmd(&["close", "api"]).unwrap(), H::Close { child } if child == "api")
        );
        assert!(matches!(hub_cmd(&["list"]).unwrap(), H::List));
        assert!(matches!(
            hub_cmd(&["status", "--json", "-"]).unwrap(),
            H::Status { json: Some(j), summary: None } if j == "-"
        ));
        assert!(matches!(
            hub_cmd(&["status", "--summary", "fine"]).unwrap(),
            H::Status {
                json: None,
                summary: Some(_)
            }
        ));
        assert!(matches!(hub_cmd(&["done", "-"]).unwrap(), H::Done { result } if result == ["-"]));
        assert!(matches!(hub_cmd(&["log", "a", "b"]).unwrap(), H::Log { text } if text.len() == 2));
        assert!(hub_cmd(&[]).is_err());
    }

    #[test]
    fn adopt_parses_flags() {
        match Cli::try_parse_from(["mimir", "adopt"]).unwrap().cmd {
            Some(Cmd::Adopt {
                session: None,
                cwd: None,
                title: None,
                no_kill: false,
            }) => {}
            _ => panic!("expected bare `adopt`"),
        }
        match Cli::try_parse_from([
            "mimir",
            "adopt",
            "--session",
            "abc",
            "--cwd",
            "/w",
            "--title",
            "t",
            "--no-kill",
        ])
        .unwrap()
        .cmd
        {
            Some(Cmd::Adopt {
                session,
                cwd,
                title,
                no_kill,
            }) => {
                assert_eq!(session.as_deref(), Some("abc"));
                assert_eq!(cwd, Some("/w".into()));
                assert_eq!(title.as_deref(), Some("t"));
                assert!(no_kill);
            }
            _ => panic!("expected `adopt`"),
        }
    }

    #[test]
    fn send_parses_words_stdin_marker_and_from() {
        let (run, text, from) = send_args(&["mimir", "send", "r-9313", "baseline", "is", "5"]);
        assert_eq!(
            (run.as_str(), text.join(" ").as_str()),
            ("r-9313", "baseline is 5")
        );
        assert_eq!(from, None);
        let (_, text, from) = send_args(&["mimir", "send", "r-9313", "--from", "grafana", "-"]);
        assert_eq!(text, ["-"]);
        assert_eq!(from.as_deref(), Some("grafana"));
        let (_, text, _) = send_args(&["mimir", "send", "r-9313"]);
        assert!(text.is_empty());
        let (_, text, _) = send_args(&["mimir", "send", "r-9313", "use", "--fast", "mode"]);
        assert_eq!(text, ["use", "--fast", "mode"]);
        assert!(Cli::try_parse_from(["mimir", "send"]).is_err());
    }

    #[test]
    fn new_parses_approve_findings() {
        let flag = |args: &[&str]| match Cli::try_parse_from(args).unwrap().cmd {
            Some(Cmd::New {
                approve_findings, ..
            }) => approve_findings,
            _ => panic!("expected `new`"),
        };
        assert!(flag(&["mimir", "new", "--approve-findings", "fix", "it"]));
        assert!(!flag(&["mimir", "new", "fix", "it"]));
    }

    #[test]
    fn new_parses_in_place() {
        let (request, merge, in_place) = new_flags(&["mimir", "new", "--in-place", "fix", "it"]);
        assert_eq!(request, ["fix", "it"]);
        assert!(in_place && !merge);
    }

    #[test]
    fn new_in_place_defaults_to_false() {
        let (_, _, in_place) = new_flags(&["mimir", "new", "fix", "it"]);
        assert!(!in_place);
    }

    #[test]
    fn new_accepts_in_place_with_merge() {
        let (_, merge, in_place) = new_flags(&["mimir", "new", "--in-place", "--merge", "fix"]);
        assert!(merge && in_place);
    }
}
