//! Google Antigravity CLI (`agy`) adapter.
//!
//! Facts (verified against https://antigravity.google/docs/hooks.md, the CLI changelog and
//! the hooks reference embedded in agy 1.5.13):
//! - Hooks are read from `.agents/hooks.json` (project) or `~/.gemini/config/hooks.json`
//!   (global). There is no per-launch settings flag, so mimir installs a global hook
//!   (`mimir install-hooks agy`) that no-ops unless `MIMIR_PANE_ID` is set.
//! - The file maps hook *names* to definitions: `{"<name>": {"enabled"?, "<Event>": [...]}}`.
//!   Tool events (`PreToolUse`/`PostToolUse`) use `[{"matcher", "hooks": [handler]}]`;
//!   `SessionStart`/`PreInvocation`/`PostInvocation`/`Stop` take handlers directly.
//! - Payloads are camelCase: `conversationId` (all events), `hookEventName` (since 1.5.4),
//!   `toolCall{id,name,args}` (tool events; `run_command` args carry `CommandLine`),
//!   `fullyIdle`/`terminationReason` (Stop), `invocationNum` (Pre/PostInvocation).
//! - Hooks must print a JSON object on stdout; `PreToolUse` requires a `decision`, so mimir
//!   does not subscribe to it (it would risk interfering with permission handling).
//! - Resume: `agy --conversation <id>`.
//!
//! agy has no hook for permission prompts / questions, so `NeedsInput` is never emitted.

use super::{AgentAdapter, AgentEvent, LaunchCtx, base_command, hook_command, str_field};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct AgyAdapter;

/// Key of mimir's entry in hooks.json.
const HOOK_NAME: &str = "mimir";
/// Marker used to detect that mimir's hook is installed.
const MARKER: &str = "hook --agent agy";

pub fn global_hooks_path() -> anyhow::Result<PathBuf> {
    let base = directories::BaseDirs::new().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    Ok(base
        .home_dir()
        .join(".gemini")
        .join("config")
        .join("hooks.json"))
}

/// mimir's hook definition (the value stored under `"mimir"`).
pub fn hook_definition(mimir_exe: &Path) -> Value {
    let handler =
        json!({ "type": "command", "command": hook_command(mimir_exe, "agy"), "timeout": 5 });
    json!({
        "enabled": true,
        "SessionStart": [handler],
        "PreInvocation": [handler],
        "PostInvocation": [handler],
        "PostToolUse": [{ "matcher": "*", "hooks": [handler] }],
        "Stop": [handler],
    })
}

/// Merge mimir's hook into the hooks.json at `path` without touching other entries.
/// Idempotent. The original file is copied to `hooks.json.mimir-bak` once (if absent).
pub fn install_hooks_at(path: &Path, mimir_exe: &Path) -> anyhow::Result<String> {
    let existing = match std::fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(anyhow::anyhow!("reading {}: {e}", path.display())),
    };
    let mut root: serde_json::Map<String, Value> = match existing.as_deref().map(str::trim) {
        None | Some("") => serde_json::Map::new(),
        Some(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => m,
            Ok(_) => anyhow::bail!("{} is not a JSON object; not modifying it", path.display()),
            Err(e) => anyhow::bail!(
                "{} is not valid JSON ({e}); not modifying it",
                path.display()
            ),
        },
    };
    let def = hook_definition(mimir_exe);
    if root.get(HOOK_NAME) == Some(&def) {
        return Ok(format!(
            "agy: mimir hook already installed in {}",
            path.display()
        ));
    }
    let mut backup_note = String::new();
    if let Some(orig) = &existing {
        let bak = backup_path(path);
        if !bak.exists() {
            std::fs::write(&bak, orig)?;
            backup_note = format!(" (original backed up to {})", bak.display());
        }
    }
    root.insert(HOOK_NAME.to_string(), def);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = serde_json::to_string_pretty(&Value::Object(root))?;
    out.push('\n');
    std::fs::write(path, out)?;
    Ok(format!(
        "agy: installed mimir hook \"{HOOK_NAME}\" in {}{backup_note}. It only reports to mimir \
         inside mimir panes (MIMIR_PANE_ID set) and does nothing elsewhere.",
        path.display()
    ))
}

fn backup_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".mimir-bak");
    PathBuf::from(s)
}

/// Whether the hooks file at `path` contains mimir's agy hook.
pub fn hooks_installed_at(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|s| s.contains(MARKER))
        .unwrap_or(false)
}

/// `agy [config args] [--conversation <id>]`
fn build_command(ctx: &LaunchCtx) -> portable_pty::CommandBuilder {
    let mut cmd = base_command(ctx.config, "agy", "agy");
    if let Some(id) = ctx.resume_id.filter(|s| !s.is_empty()) {
        cmd.arg("--conversation");
        cmd.arg(id);
    }
    cmd
}

impl AgentAdapter for AgyAdapter {
    fn name(&self) -> &'static str {
        "agy"
    }

    fn command(&self, ctx: &LaunchCtx) -> anyhow::Result<portable_pty::CommandBuilder> {
        Ok(build_command(ctx))
    }

    fn map_hook(&self, p: &Value) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        if let Some(id) = str_field(p, "conversationId") {
            out.push(AgentEvent::SessionStarted { id: id.to_string() });
        }
        // `hookEventName` exists since agy 1.5.4; infer from fields for older versions.
        let event = str_field(p, "hookEventName").unwrap_or_else(|| {
            if p.get("toolCall").is_some() {
                "PostToolUse"
            } else if p.get("fullyIdle").is_some() || p.get("terminationReason").is_some() {
                "Stop"
            } else if p.get("invocationNum").is_some() {
                "PreInvocation"
            } else {
                ""
            }
        });
        match event {
            "PreInvocation" | "PostInvocation" | "PreToolUse" | "PostToolUse" => {
                out.push(AgentEvent::Working)
            }
            "Stop" => out.push(AgentEvent::Idle),
            _ => {}
        }
        out
    }

    fn has_hooks(&self) -> bool {
        global_hooks_path()
            .map(|p| hooks_installed_at(&p))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn tmpdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("mimir-agy-test-{}", crate::model::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn install_into_missing_file() {
        let d = tmpdir();
        let path = d.join("config").join("hooks.json");
        assert!(!hooks_installed_at(&path));
        let msg = install_hooks_at(&path, Path::new("/opt/mimir")).unwrap();
        assert!(msg.contains("installed"));
        assert!(hooks_installed_at(&path));
        assert!(!backup_path(&path).exists());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["mimir"]["Stop"][0]["command"],
            "/opt/mimir hook --agent agy"
        );
        assert_eq!(v["mimir"]["PostToolUse"][0]["matcher"], "*");
        assert!(v["mimir"].get("PreToolUse").is_none());
    }

    #[test]
    fn install_merges_and_is_idempotent() {
        let d = tmpdir();
        let path = d.join("hooks.json");
        let orig = r#"{"lint": {"PostToolUse": [{"matcher": "write_to_file", "hooks": [{"command": "./lint.sh"}]}]}}"#;
        std::fs::write(&path, orig).unwrap();
        install_hooks_at(&path, Path::new("/opt/mimir")).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["lint"]["PostToolUse"][0]["hooks"][0]["command"],
            "./lint.sh"
        );
        assert!(v.get("mimir").is_some());
        assert_eq!(std::fs::read_to_string(backup_path(&path)).unwrap(), orig);

        let after_first = std::fs::read_to_string(&path).unwrap();
        let msg = install_hooks_at(&path, Path::new("/opt/mimir")).unwrap();
        assert!(msg.contains("already"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after_first);

        // New exe path updates our entry; the original backup is kept as-is.
        install_hooks_at(&path, Path::new("/new/mimir")).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["mimir"]["Stop"][0]["command"],
            "/new/mimir hook --agent agy"
        );
        assert!(v.get("lint").is_some());
        assert_eq!(std::fs::read_to_string(backup_path(&path)).unwrap(), orig);
    }

    #[test]
    fn refuses_invalid_json() {
        let d = tmpdir();
        let path = d.join("hooks.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(install_hooks_at(&path, Path::new("/opt/mimir")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn launch_args() {
        let cfg = Config::default();
        let ctx = LaunchCtx {
            pane_id: "p",
            session_id: "s",
            cwd: Path::new("/tmp"),
            mimir_exe: Path::new("/opt/mimir"),
            resume_id: Some("ec33ebf9"),
            config: &cfg,
            // Factory options are ignored by agy.
            system_prompt: Some("role"),
            initial_prompt: Some("go"),
            permission_mode: Some("acceptEdits"),
            model: Some("opus"),
            effort: None,
            lean_mcp: None,
            allowed_tools: &["Bash(mimir report:*)"],
        };
        let argv: Vec<String> = build_command(&ctx)
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv, ["agy", "--conversation", "ec33ebf9"]);
    }

    #[test]
    fn maps_events() {
        let a = AgyAdapter;
        let sid = || AgentEvent::SessionStarted {
            id: "ec33ebf9-0cba".into(),
        };
        let common = |ev: &str| {
            json!({"conversationId":"ec33ebf9-0cba","workspacePaths":["/w"],"modelName":"auto",
                "lastUserInput":"Fix the failing unit test","hookEventName":ev,"cwd":"/w"})
        };
        assert_eq!(a.map_hook(&common("SessionStart")), vec![sid()]);
        let mut p = common("PreInvocation");
        p["invocationNum"] = json!(0);
        assert_eq!(a.map_hook(&p), vec![sid(), AgentEvent::Working]);

        let mut p = common("PostToolUse");
        p["toolCall"] =
            json!({"id":"toolu_01","name":"run_command","args":{"CommandLine":"npm test"}});
        p["stepIdx"] = json!(5);
        assert_eq!(a.map_hook(&p), vec![sid(), AgentEvent::Working]);
        let mut p = common("PostToolUse");
        p["toolCall"] = json!({"name":"write_to_file","args":{"TargetFile":"/w/a.rs"}});
        assert_eq!(a.map_hook(&p), vec![sid(), AgentEvent::Working]);

        let mut p = common("Stop");
        p["terminationReason"] = json!("NO_TOOL_CALL");
        p["fullyIdle"] = json!(true);
        assert_eq!(a.map_hook(&p), vec![sid(), AgentEvent::Idle]);

        // Pre-1.5.4 payload without hookEventName.
        let p = json!({"conversationId":"ec33ebf9-0cba","executionNum":1,"terminationReason":"NO_TOOL_CALL","fullyIdle":true});
        assert_eq!(a.map_hook(&p), vec![sid(), AgentEvent::Idle]);
    }
}
