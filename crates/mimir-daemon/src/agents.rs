//! Agent adapters: how to launch/resume each agent, and how to translate its hook
//! payloads into agent-neutral `AgentEvent`s.

use crate::config::Config;
use mimir_core::factory::AskKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// Agent reported its own conversation/session id (store for resume).
    SessionStarted { id: String },
    /// Agent started working (prompt submitted / tool about to run).
    Working,
    /// Agent finished its turn and waits for the next prompt.
    Idle,
    /// Agent is blocked on the user (permission prompt, question).
    NeedsInput,
}

pub struct LaunchCtx<'a> {
    pub pane_id: &'a str,
    pub session_id: &'a str,
    pub cwd: &'a Path,
    /// Absolute path of the running mimir binary (for hook commands).
    pub mimir_exe: &'a Path,
    /// Agent conversation id to resume, if any.
    pub resume_id: Option<&'a str>,
    pub config: &'a Config,
    /// Extra system prompt (factory role instructions), e.g. `--append-system-prompt`.
    pub system_prompt: Option<&'a str>,
    /// Initial user prompt, submitted on launch.
    pub initial_prompt: Option<&'a str>,
    /// Permission mode override (agent default when unset).
    pub permission_mode: Option<&'a str>,
    /// Model override, e.g. "sonnet" (agent default when unset).
    pub model: Option<&'a str>,
    /// Effort override, e.g. "low" (agent default when unset).
    pub effort: Option<&'a str>,
    /// Some: start lean, without MCP servers, connectors and plugins except these names.
    pub lean_mcp: Option<&'a [String]>,
    /// Tools allowed without a permission prompt (e.g. `Bash(mimir report:*)`).
    pub allowed_tools: &'a [&'a str],
}

pub trait AgentAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    /// Build the command to spawn in the PTY. The daemon additionally sets cwd and the
    /// MIMIR_PANE_ID / MIMIR_SESSION_ID / MIMIR_SOCKET env vars.
    fn command(&self, ctx: &LaunchCtx) -> anyhow::Result<portable_pty::CommandBuilder>;
    /// Translate one hook payload (stdin JSON of the agent's hook) into events.
    fn map_hook(&self, payload: &serde_json::Value) -> Vec<AgentEvent>;
    /// Context size (tokens) of the conversation a hook payload belongs to, read from the
    /// agent's own records. `None`: the payload says nothing (keep the old value);
    /// `Some(None)`: no size is known now.
    fn context_tokens(&self, _payload: &serde_json::Value) -> Option<Option<u64>> {
        None
    }
    /// Cumulative token totals of the transcript a hook payload belongs to, keyed by the
    /// transcript path. `None`: the payload says nothing (or no usage yet).
    fn token_totals(
        &self,
        _payload: &serde_json::Value,
    ) -> Option<(String, mimir_core::usage::TokenTotals)> {
        None
    }
    /// The question or prompt a `NeedsInput` hook payload stopped at: (kind, text,
    /// options). `None`: the payload doesn't say.
    fn question(&self, _payload: &serde_json::Value) -> Option<(AskKind, String, Vec<String>)> {
        None
    }
    /// The agent's last message of the turn an `Idle` hook payload ends. `None`: unknown.
    fn last_message(&self, _payload: &serde_json::Value) -> Option<String> {
        None
    }
    /// Whether this adapter reports status via hooks (otherwise the daemon guesses
    /// Working/Idle from PTY output activity).
    fn has_hooks(&self) -> bool;
}

mod agy;
pub(crate) mod claude;

pub use agy::AgyAdapter;
pub use claude::ClaudeAdapter;

/// Look up an adapter by name ("claude", "agy").
pub fn adapter(name: &str) -> Option<Box<dyn AgentAdapter>> {
    match name {
        "claude" => Some(Box::new(ClaudeAdapter)),
        "agy" => Some(Box::new(AgyAdapter)),
        _ => None,
    }
}

/// Claude Code's config dir (`$CLAUDE_CONFIG_DIR`, else `~/.claude`).
pub fn claude_config_dir() -> Option<PathBuf> {
    claude::claude_dirs().map(|(d, _)| d)
}

/// Names of all built-in adapters, for the agent picker.
pub fn adapter_names() -> Vec<&'static str> {
    crate::config::AGENT_NAMES.to_vec()
}

/// Install agent-global hooks where needed (`mimir install-hooks <agent>`).
/// Returns a human-readable description of what was done.
pub fn install_hooks(name: &str, mimir_exe: &Path) -> anyhow::Result<String> {
    match name {
        "claude" => {
            let (dir, _) = claude::claude_dirs()
                .ok_or_else(|| anyhow::anyhow!("cannot find Claude Code's config dir"))?;
            let skill = claude::install_handoff_skill(&dir)?;
            Ok(format!(
                "claude: wrote the mimir-handoff skill to {} (say \"send this session to mimir\" \
                 in Claude Code). No hooks are installed globally: mimir generates {} and passes \
                 it with `--settings` when it launches claude, so your own claude sessions are \
                 unaffected. If your `claude` is a wrapper that passes its own `--settings`, list \
                 that file in `[agents.claude] settings`, since claude reads only one.",
                skill.display(),
                claude::settings_path().display()
            ))
        }
        "agy" => agy::install_hooks_at(&agy::global_hooks_path()?, mimir_exe),
        other => anyhow::bail!(
            "unknown agent '{other}' (known: {})",
            adapter_names().join(", ")
        ),
    }
}

/// Build the base command for an agent: `config.agents[name]` (command + args) or `default`.
fn base_command(config: &Config, name: &str, default: &str) -> portable_pty::CommandBuilder {
    base_command_with(config, name, default, |a| a)
}

/// Like `base_command`, with `filter` applied to the configured args.
fn base_command_with(
    config: &Config,
    name: &str,
    default: &str,
    filter: impl FnOnce(Vec<String>) -> Vec<String>,
) -> portable_pty::CommandBuilder {
    let (cmd, args): (String, Vec<String>) = match config.agents.get(name) {
        Some(a) if !a.command.trim().is_empty() => (a.command.clone(), filter(a.args.clone())),
        _ => (default.to_string(), vec![]),
    };
    let mut b = portable_pty::CommandBuilder::new(cmd);
    for a in args {
        b.arg(a);
    }
    b
}

/// `<exe> hook --agent <name>` as a shell command line (exe single-quoted when needed).
pub(crate) fn hook_command(mimir_exe: &Path, agent: &str) -> String {
    format!(
        "{} hook --agent {agent}",
        shell_quote(&mimir_exe.to_string_lossy())
    )
}

fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c));
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Classify a tool name (any agent) as a file-editing tool. Case-insensitive.
pub fn is_edit_tool(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if n.contains("blob") || n.contains("todo") {
        return false;
    }
    [
        "edit",
        "write",
        "replace",
        "create_file",
        "file_change",
        "code_action",
        "propose_code",
    ]
    .iter()
    .any(|k| n.contains(k))
}

/// Read a string field, returning None for missing/empty.
pub(crate) fn str_field<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup() {
        assert_eq!(adapter("claude").unwrap().name(), "claude");
        assert_eq!(adapter("agy").unwrap().name(), "agy");
        assert!(adapter("codex").is_none());
        assert!(install_hooks("nope", Path::new("/x")).is_err());
        assert!(
            install_hooks("claude", Path::new("/x"))
                .unwrap()
                .contains("--settings")
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(
            hook_command(Path::new("/usr/bin/mimir"), "agy"),
            "/usr/bin/mimir hook --agent agy"
        );
        assert_eq!(
            hook_command(Path::new("/my dir/it's/mimir"), "claude"),
            "'/my dir/it'\\''s/mimir' hook --agent claude"
        );
    }

    #[test]
    fn edit_tools() {
        for t in [
            "Edit",
            "Write",
            "MultiEdit",
            "NotebookEdit",
            "write_to_file",
            "replace_file_content",
            "multi_replace_file_content",
            "create_file",
            "edit_notebook",
            "file_change",
        ] {
            assert!(is_edit_tool(t), "{t}");
        }
        for t in [
            "Bash",
            "Read",
            "run_command",
            "view_file",
            "Grep",
            "write_blob",
            "TodoWrite",
        ] {
            assert!(!is_edit_tool(t), "{t}");
        }
    }
}
