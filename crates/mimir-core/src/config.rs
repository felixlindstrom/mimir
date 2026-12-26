//! Paths and user configuration (`~/.config/mimir/config.toml`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Names of the built-in agent adapters (the daemon implements them).
pub const AGENT_NAMES: &[&str] = &["claude", "agy"];

pub struct Paths;

fn strip_deleted(exe: PathBuf) -> PathBuf {
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(orig) if !exe.exists() && Path::new(orig).exists() => PathBuf::from(orig),
        // Removed rather than replaced (e.g. moved from `cargo install` to a Nix
        // profile): let the shell find `mimir` on PATH.
        Some(_) if !exe.exists() => PathBuf::from("mimir"),
        _ => exe,
    }
}

#[cfg(test)]
mod exe_tests {
    use super::*;

    #[test]
    fn strips_deleted_suffix() {
        let dir = std::env::temp_dir();
        let replaced = PathBuf::from(format!("{} (deleted)", dir.display()));
        assert_eq!(strip_deleted(replaced), dir);
        assert_eq!(strip_deleted("/x/mimir".into()), PathBuf::from("/x/mimir"));
    }

    #[test]
    fn removed_binary_falls_back_to_path_lookup() {
        assert_eq!(
            strip_deleted("/nonexistent/mimir (deleted)".into()),
            PathBuf::from("mimir")
        );
    }
}

impl Paths {
    fn dirs() -> directories::ProjectDirs {
        directories::ProjectDirs::from("", "", "mimir").expect("no home directory")
    }
    pub fn config_file() -> PathBuf {
        Self::dirs().config_dir().join("config.toml")
    }
    pub fn data_dir() -> PathBuf {
        if let Ok(p) = std::env::var("MIMIR_DATA_DIR") {
            return PathBuf::from(p);
        }
        Self::dirs().data_dir().to_path_buf()
    }
    pub fn state_file() -> PathBuf {
        Self::data_dir().join("state.json")
    }
    pub fn worktrees_dir() -> PathBuf {
        Self::data_dir().join("worktrees")
    }
    pub fn log_file() -> PathBuf {
        Self::data_dir().join("daemon.log")
    }
    /// Path of the mimir executable, for hook commands and spawning the daemon.
    ///
    /// On Linux, once the binary is replaced (e.g. `cargo install`) while this process
    /// runs, `current_exe()` returns `/path/mimir (deleted)`. The new binary sits at the
    /// original path, so use that.
    pub fn mimir_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap_or_else(|_| "mimir".into());
        strip_deleted(exe)
    }
    pub fn socket() -> PathBuf {
        if let Ok(p) = std::env::var("MIMIR_SOCKET") {
            return PathBuf::from(p);
        }
        let base = std::env::var("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join("mimir.sock")
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentConfig {
    /// Executable to run, e.g. "claude". Empty means the agent's default.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Claude only: settings files (`~` expanded) merged into the settings file mimir passes
    /// with `--settings`, e.g. the file a `claude` wrapper passes itself. Claude Code reads
    /// only one `--settings`, so without this a wrapper's file is ignored.
    #[serde(default)]
    pub settings: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProjectConfig {
    pub name: Option<String>,
    pub path: PathBuf,
    pub default_agent: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// Leader key that always returns to Normal mode, e.g. "ctrl-space", "ctrl-a".
    pub leader: String,
    pub default_agent: String,
    /// Projects offered in the new-session picker (also auto-added to state).
    pub projects: Vec<ProjectConfig>,
    /// Folders whose subdirectories are offered as projects when starting a session.
    /// `~` is expanded. Default: ["~/Projects"].
    pub projects_dirs: Vec<String>,
    /// Agent overrides by adapter name ("claude", "agy").
    pub agents: HashMap<String, AgentConfig>,
    /// Shell for shell panes. Defaults to $SHELL.
    pub shell: Option<String>,
    /// Command for the "syna" reviewer pane. Default: "syna".
    #[serde(alias = "syn_command")]
    pub syna_command: Option<String>,
    pub notifications: bool,
    /// Key overrides: action name -> key, e.g. { new = "n" }.
    pub keys: HashMap<String, String>,
    /// Build factory settings (`[factory]`).
    pub factory: FactoryConfig,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct FactoryConfig {
    /// Worker slots shared by all runs (adjustable at runtime from the UIs).
    pub worker_slots: u8,
    /// Build/review rounds before escalating to the user.
    pub max_review_rounds: u8,
    /// Agent adapter used for orchestrator, workers and reviewer.
    pub agent: String,
    /// Claude `--permission-mode` for workers. Default "auto": Claude approves routine
    /// actions itself and only asks when something looks risky. Nobody watches factory
    /// panes, so "manual" or "acceptEdits" (which still asks for every shell command) make
    /// agents sit at prompts; such runs show as "needs you".
    pub worker_permission_mode: String,
    /// Claude `--permission-mode` for orchestrator and reviewer (default "auto").
    pub planner_permission_mode: String,
    /// Claude `--model` for the orchestrator. None: the agent's default.
    pub orchestrator_model: Option<String>,
    /// Claude `--model` for the reviewer. None: the agent's default.
    pub reviewer_model: Option<String>,
    /// Claude `--model` for workers the orchestrator picked no model for. None: the
    /// agent's default.
    pub worker_model: Option<String>,
    /// Claude `--effort` for the orchestrator. None: the agent's default.
    pub orchestrator_effort: Option<String>,
    /// Claude `--effort` for the reviewer. None: the agent's default.
    pub reviewer_effort: Option<String>,
    /// Claude `--effort` for workers the orchestrator picked no effort for. None: the
    /// agent's default.
    pub worker_effort: Option<String>,
    /// Launch factory agents without the MCP servers, claude.ai connectors and plugins
    /// they don't need, which saves context on every turn. Default true.
    pub lean_agents: bool,
    /// With `lean_agents`: MCP server names (user or project scope) and plugin names
    /// (the part before `@`) that factory agents keep.
    pub agent_mcp: Vec<String>,
    /// Review levels mimir acts on (critical, major, minor, nit). Findings at other
    /// levels are muted: kept and shown, but never sent to workers, never blocking and
    /// never offered for approval. Default: all levels.
    pub act_on: Vec<String>,
    /// A worker whose context has grown past this many tokens gets a fresh pane for its
    /// next review round instead of resuming the long session. 0 disables it.
    pub fresh_worker_after: u64,
    /// Default test command run in the worktree at the gate (per-project override below).
    pub test_cmd: Option<String>,
    /// Default lint command run in the worktree at the gate.
    pub lint_cmd: Option<String>,
    /// Changed paths matching this regex raise the "DB migration" flag at the gate.
    pub migration_regex: String,
    /// Base branch for PRs and diffs. None: the repo's default branch (origin/HEAD), else "main".
    pub pr_base: Option<String>,
    /// Who reviews runs by default: "builtin" (mimir's reviewer pane) or "syna" (the
    /// syna daemon). The New form can pick it per run.
    pub reviewer: crate::factory::RunReviewer,
    /// syna `debate_rounds` for runs reviewed by syna (0 skips the debate).
    pub syna_debate_rounds: u8,
    /// Command that starts the syna daemon when its socket is missing (run with `start`).
    /// Default: "syna-daemon".
    pub syna_daemon_command: Option<String>,
    /// Default for the New form's follow-ups row: approve review findings before they go
    /// back to the workers (false: they go back automatically).
    pub approve_findings: bool,
    /// Per-project overrides keyed by project name.
    pub projects: HashMap<String, FactoryProjectConfig>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct FactoryProjectConfig {
    pub test_cmd: Option<String>,
    pub lint_cmd: Option<String>,
    pub pr_base: Option<String>,
}

impl Default for FactoryConfig {
    fn default() -> Self {
        FactoryConfig {
            worker_slots: 3,
            max_review_rounds: 3,
            agent: "claude".into(),
            worker_permission_mode: "auto".into(),
            planner_permission_mode: "auto".into(),
            orchestrator_model: None,
            reviewer_model: None,
            worker_model: None,
            orchestrator_effort: None,
            reviewer_effort: None,
            worker_effort: None,
            lean_agents: true,
            agent_mcp: vec![],
            act_on: crate::factory::FINDING_LEVELS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            fresh_worker_after: 120_000,
            test_cmd: None,
            lint_cmd: None,
            migration_regex: r"(?i)(^|/)(migrations?|migrate|db/schema)(/|\.|$)|\.sql$".into(),
            pr_base: None,
            reviewer: crate::factory::RunReviewer::Builtin,
            syna_debate_rounds: 1,
            syna_daemon_command: None,
            approve_findings: false,
            projects: HashMap::new(),
        }
    }
}

impl FactoryConfig {
    pub fn syna_daemon_command(&self) -> &str {
        self.syna_daemon_command
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("syna-daemon")
    }
    pub fn test_cmd(&self, project: &str) -> Option<String> {
        self.projects
            .get(project)
            .and_then(|p| p.test_cmd.clone())
            .or_else(|| self.test_cmd.clone())
    }
    pub fn lint_cmd(&self, project: &str) -> Option<String> {
        self.projects
            .get(project)
            .and_then(|p| p.lint_cmd.clone())
            .or_else(|| self.lint_cmd.clone())
    }
    pub fn pr_base(&self, project: &str) -> Option<String> {
        self.projects
            .get(project)
            .and_then(|p| p.pr_base.clone())
            .or_else(|| self.pr_base.clone())
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            leader: "ctrl-space".into(),
            default_agent: "claude".into(),
            projects: vec![],
            projects_dirs: vec!["~/Projects".into()],
            agents: HashMap::new(),
            shell: None,
            syna_command: None,
            notifications: true,
            keys: HashMap::new(),
            factory: FactoryConfig::default(),
        }
    }
}

impl Config {
    pub fn load() -> Config {
        let path = Paths::config_file();
        match std::fs::read_to_string(&path) {
            Ok(s) => match toml::from_str(&s) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("mimir: invalid config {}: {e}", path.display());
                    Config::default()
                }
            },
            Err(_) => Config::default(),
        }
    }
    pub fn syna_command(&self) -> &str {
        self.syna_command
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("syna")
    }
    pub fn shell(&self) -> String {
        // Use the first candidate that actually exists (the daemon's $SHELL may be stale,
        // e.g. /bin/bash on NixOS).
        let exists = |c: &String| {
            let p = std::path::Path::new(c);
            if p.is_absolute() {
                p.exists()
            } else {
                which(c)
            }
        };
        self.shell
            .clone()
            .into_iter()
            .chain(std::env::var("SHELL").ok())
            .chain(
                [
                    "/run/current-system/sw/bin/zsh",
                    "/bin/zsh",
                    "/bin/bash",
                    "/bin/sh",
                ]
                .map(String::from),
            )
            .find(exists)
            .unwrap_or_else(|| "sh".into())
    }
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|d| d.join(cmd).is_file()))
        .unwrap_or(false)
}

/// Expand a leading `~` to the home directory.
pub fn expand_tilde(p: &str) -> PathBuf {
    match (p.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest.trim_start_matches('/')),
        _ => PathBuf::from(p),
    }
}

/// Non-hidden subdirectories of the configured `projects_dirs`, most recently modified first.
pub fn discover_projects(roots: &[String]) -> Vec<PathBuf> {
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = vec![];
    for root in roots {
        let Ok(rd) = std::fs::read_dir(expand_tilde(root)) else {
            continue;
        };
        for e in rd.flatten() {
            let path = e.path();
            let hidden = e.file_name().to_string_lossy().starts_with('.');
            if hidden || !path.is_dir() {
                continue;
            }
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            found.push((mtime, path));
        }
    }
    found.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    found.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_removed_task_state_keys() {
        // config.toml written before the v1 task stages were removed.
        let cfg: Config = toml::from_str(
            "notifications = false\nreview_regex = \"review\"\ntest_regex = \"cargo test\"\n\
             publish_regex = \"git push\"\ndone_regex = \"gh pr merge\"\n",
        )
        .unwrap();
        assert!(!cfg.notifications);
    }

    #[test]
    fn agent_settings_without_command() {
        let c: Config =
            toml::from_str("[agents.claude]\nsettings = [\"~/.claude/settings.work.json\"]\n")
                .unwrap();
        let a = &c.agents["claude"];
        assert!(a.command.is_empty());
        assert_eq!(a.settings, ["~/.claude/settings.work.json"]);
    }

    #[test]
    fn factory_syna_reviewer_keys() {
        let d = Config::default();
        assert_eq!(d.factory.reviewer, crate::factory::RunReviewer::Builtin);
        assert_eq!(d.factory.syna_debate_rounds, 1);
        assert_eq!(d.factory.syna_daemon_command(), "syna-daemon");
        assert!(!d.factory.approve_findings);
        assert_eq!(d.factory.act_on, ["critical", "major", "minor", "nit"]);
        let c: Config = toml::from_str(
            "[factory]\nreviewer = \"syna\"\nsyna_debate_rounds = 2\n\
             syna_daemon_command = \"/x/syna-daemon\"\napprove_findings = true\n\
             act_on = [\"critical\", \"major\", \"minor\"]\n",
        )
        .unwrap();
        assert_eq!(c.factory.act_on, ["critical", "major", "minor"]);
        assert!(c.factory.approve_findings);
        assert_eq!(c.factory.reviewer, crate::factory::RunReviewer::Syna);
        assert_eq!(c.factory.syna_debate_rounds, 2);
        assert_eq!(c.factory.syna_daemon_command(), "/x/syna-daemon");
    }

    #[test]
    fn syna_command_key_and_legacy_alias() {
        assert_eq!(Config::default().syna_command(), "syna");
        let a: Config = toml::from_str("syna_command = \"x\"").unwrap();
        assert_eq!(a.syna_command(), "x");
        let b: Config = toml::from_str("syn_command = \"x\"").unwrap();
        assert_eq!(b.syna_command(), "x");
    }
}
