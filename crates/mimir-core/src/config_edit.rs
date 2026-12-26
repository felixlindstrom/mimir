//! Registry of user-editable settings and a comment-preserving writer for `config.toml`.

use crate::config::{AGENT_NAMES, Config};
use anyhow::{Context, Result, bail};
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub enum SettingValue {
    Bool(bool),
    Int(i64),
    Str(String),
    StrList(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SettingKind {
    Bool,
    Int { min: i64, max: i64 },
    Str,
    OptStr,
    StrList,
    Choice(&'static [&'static str]),
}

pub struct SettingDef {
    /// Dotted key, e.g. "factory.worker_slots".
    pub key: &'static str,
    /// "General" or "Factory".
    pub section: &'static str,
    pub kind: SettingKind,
    pub doc: &'static str,
}

const PERMISSION_MODES: &[&str] = &[
    "auto",
    "default",
    "acceptEdits",
    "plan",
    "bypassPermissions",
];

static SETTINGS: &[SettingDef] = &[
    SettingDef {
        key: "leader",
        section: "General",
        kind: SettingKind::Str,
        doc: "Leader key that always returns to Normal mode, e.g. ctrl-space.",
    },
    SettingDef {
        key: "default_agent",
        section: "General",
        kind: SettingKind::Choice(AGENT_NAMES),
        doc: "Agent adapter used for new sessions.",
    },
    SettingDef {
        key: "shell",
        section: "General",
        kind: SettingKind::OptStr,
        doc: "Shell for shell panes. Empty: $SHELL.",
    },
    SettingDef {
        key: "notifications",
        section: "General",
        kind: SettingKind::Bool,
        doc: "Send desktop notifications.",
    },
    SettingDef {
        key: "projects_dirs",
        section: "General",
        kind: SettingKind::StrList,
        doc: "Folders whose subdirectories are offered as projects (comma-separated, ~ expanded).",
    },
    SettingDef {
        key: "factory.worker_slots",
        section: "Factory",
        kind: SettingKind::Int { min: 1, max: 32 },
        doc: "Worker slots shared by all runs.",
    },
    SettingDef {
        key: "factory.max_review_rounds",
        section: "Factory",
        kind: SettingKind::Int { min: 1, max: 20 },
        doc: "Build/review rounds before escalating to you.",
    },
    SettingDef {
        key: "factory.agent",
        section: "Factory",
        kind: SettingKind::Choice(AGENT_NAMES),
        doc: "Agent adapter for orchestrator, workers and reviewer.",
    },
    SettingDef {
        key: "factory.worker_permission_mode",
        section: "Factory",
        kind: SettingKind::Choice(PERMISSION_MODES),
        doc: "Claude --permission-mode for workers (auto avoids agents sitting at prompts).",
    },
    SettingDef {
        key: "factory.planner_permission_mode",
        section: "Factory",
        kind: SettingKind::Choice(PERMISSION_MODES),
        doc: "Claude --permission-mode for orchestrator and reviewer.",
    },
    SettingDef {
        key: "factory.orchestrator_model",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Claude --model for the orchestrator. Empty: the agent's default.",
    },
    SettingDef {
        key: "factory.reviewer_model",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Claude --model for the reviewer. Empty: the agent's default.",
    },
    SettingDef {
        key: "factory.worker_model",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Claude --model for workers with no model picked. Empty: the agent's default.",
    },
    SettingDef {
        key: "factory.orchestrator_effort",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Claude --effort for the orchestrator (low/medium/high/max). Empty: the agent's default.",
    },
    SettingDef {
        key: "factory.reviewer_effort",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Claude --effort for the reviewer. Empty: the agent's default.",
    },
    SettingDef {
        key: "factory.worker_effort",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Claude --effort for workers with no effort picked. Empty: the agent's default.",
    },
    SettingDef {
        key: "factory.lean_agents",
        section: "Factory",
        kind: SettingKind::Bool,
        doc: "Start factory agents without MCP servers, claude.ai connectors and plugins (saves context).",
    },
    SettingDef {
        key: "factory.agent_mcp",
        section: "Factory",
        kind: SettingKind::StrList,
        doc: "MCP servers and plugins factory agents keep with lean_agents (comma separated).",
    },
    SettingDef {
        key: "factory.act_on",
        section: "Factory",
        kind: SettingKind::StrList,
        doc: "Review finding levels the workers act on (critical, major, minor, nit); others are shown but muted.",
    },
    SettingDef {
        key: "factory.fresh_worker_after",
        section: "Factory",
        kind: SettingKind::Int {
            min: 0,
            max: 1_000_000,
        },
        doc: "Context tokens after which a worker's next review round starts in a fresh pane (0: never).",
    },
    SettingDef {
        key: "factory.test_cmd",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Test command run in the worktree at the gate.",
    },
    SettingDef {
        key: "factory.lint_cmd",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Lint command run in the worktree at the gate.",
    },
    SettingDef {
        key: "factory.migration_regex",
        section: "Factory",
        kind: SettingKind::Str,
        doc: "Changed paths matching this regex raise the DB migration flag at the gate.",
    },
    SettingDef {
        key: "factory.pr_base",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Base branch for PRs and diffs. Empty: the repo's default branch.",
    },
    SettingDef {
        key: "factory.reviewer",
        section: "Factory",
        kind: SettingKind::Choice(&["builtin", "syna"]),
        doc: "Default reviewer of runs: mimir's reviewer pane (builtin) or the syna daemon.",
    },
    SettingDef {
        key: "factory.syna_debate_rounds",
        section: "Factory",
        kind: SettingKind::Int { min: 0, max: 2 },
        doc: "syna debate rounds for runs reviewed by syna (0 skips the debate).",
    },
    SettingDef {
        key: "factory.syna_daemon_command",
        section: "Factory",
        kind: SettingKind::OptStr,
        doc: "Command that starts the syna daemon (run with `start`). Empty: syna-daemon.",
    },
];

pub fn settings() -> &'static [SettingDef] {
    SETTINGS
}

fn opt(s: &Option<String>) -> Option<SettingValue> {
    s.clone().map(SettingValue::Str)
}

/// Effective value from a loaded Config. None = unset Option field.
pub fn get(cfg: &Config, key: &str) -> Option<SettingValue> {
    use SettingValue::*;
    let f = &cfg.factory;
    match key {
        "leader" => Some(Str(cfg.leader.clone())),
        "default_agent" => Some(Str(cfg.default_agent.clone())),
        "shell" => opt(&cfg.shell),
        "notifications" => Some(Bool(cfg.notifications)),
        "projects_dirs" => Some(StrList(cfg.projects_dirs.clone())),
        "factory.worker_slots" => Some(Int(f.worker_slots as i64)),
        "factory.max_review_rounds" => Some(Int(f.max_review_rounds as i64)),
        "factory.agent" => Some(Str(f.agent.clone())),
        "factory.worker_permission_mode" => Some(Str(f.worker_permission_mode.clone())),
        "factory.planner_permission_mode" => Some(Str(f.planner_permission_mode.clone())),
        "factory.orchestrator_model" => opt(&f.orchestrator_model),
        "factory.reviewer_model" => opt(&f.reviewer_model),
        "factory.worker_model" => opt(&f.worker_model),
        "factory.orchestrator_effort" => opt(&f.orchestrator_effort),
        "factory.reviewer_effort" => opt(&f.reviewer_effort),
        "factory.worker_effort" => opt(&f.worker_effort),
        "factory.lean_agents" => Some(Bool(f.lean_agents)),
        "factory.agent_mcp" => Some(StrList(f.agent_mcp.clone())),
        "factory.act_on" => Some(StrList(f.act_on.clone())),
        "factory.fresh_worker_after" => Some(Int(f.fresh_worker_after as i64)),
        "factory.test_cmd" => opt(&f.test_cmd),
        "factory.lint_cmd" => opt(&f.lint_cmd),
        "factory.migration_regex" => Some(Str(f.migration_regex.clone())),
        "factory.pr_base" => opt(&f.pr_base),
        "factory.reviewer" => Some(Str(match f.reviewer {
            crate::factory::RunReviewer::Builtin => "builtin",
            crate::factory::RunReviewer::Syna => "syna",
        }
        .into())),
        "factory.syna_debate_rounds" => Some(Int(f.syna_debate_rounds as i64)),
        "factory.syna_daemon_command" => opt(&f.syna_daemon_command),
        _ => None,
    }
}

/// Value from `Config::default()`.
pub fn default_value(key: &str) -> Option<SettingValue> {
    get(&Config::default(), key)
}

/// Parse text a user typed for this setting. `Ok(None)` means "unset" (OptStr, empty).
pub fn parse_input(def: &SettingDef, input: &str) -> Result<Option<SettingValue>, String> {
    let t = input.trim();
    match def.kind {
        SettingKind::Bool => match t.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" => Ok(Some(SettingValue::Bool(true))),
            "false" | "no" | "off" => Ok(Some(SettingValue::Bool(false))),
            _ => Err("expected true/false (yes/no, on/off)".into()),
        },
        SettingKind::Int { min, max } => {
            let n: i64 = t.parse().map_err(|_| format!("'{t}' is not a number"))?;
            if n < min || n > max {
                return Err(format!("must be between {min} and {max}"));
            }
            Ok(Some(SettingValue::Int(n)))
        }
        SettingKind::Str => {
            if t.is_empty() {
                return Err("must not be empty".into());
            }
            Ok(Some(SettingValue::Str(t.to_string())))
        }
        SettingKind::OptStr => Ok((!t.is_empty()).then(|| SettingValue::Str(t.to_string()))),
        SettingKind::StrList => Ok(Some(SettingValue::StrList(
            t.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
        ))),
        SettingKind::Choice(opts) => {
            if opts.contains(&t) {
                Ok(Some(SettingValue::Str(t.to_string())))
            } else {
                Err(format!("must be one of: {}", opts.join(", ")))
            }
        }
    }
}

/// Text for the edit field.
pub fn display(v: &SettingValue) -> String {
    match v {
        SettingValue::Bool(b) => b.to_string(),
        SettingValue::Int(n) => n.to_string(),
        SettingValue::Str(s) => s.clone(),
        SettingValue::StrList(l) => l.join(", "),
    }
}

fn to_item(v: SettingValue) -> toml_edit::Item {
    use toml_edit::{Array, Value, value};
    match v {
        SettingValue::Bool(b) => value(b),
        SettingValue::Int(n) => value(n),
        SettingValue::Str(s) => value(s),
        SettingValue::StrList(l) => {
            let mut a = Array::new();
            for s in l {
                a.push(Value::from(s));
            }
            value(a)
        }
    }
}

/// Set (Some) or remove (None: reset to default) `key` in the TOML file at `path`, keeping
/// comments and formatting. Validates the result parses as a `Config` before an atomic write.
pub fn write_setting(path: &Path, key: &str, value: Option<SettingValue>) -> Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let (table_name, leaf) = match key.split_once('.') {
        Some((t, k)) => (Some(t), k),
        None => (None, key),
    };
    let table: &mut toml_edit::Table = match table_name {
        None => doc.as_table_mut(),
        Some(t) => {
            if value.is_none() && doc.get(t).is_none() {
                return Ok(());
            }
            let item = doc
                .entry(t)
                .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
            match item.as_table_mut() {
                Some(tb) => tb,
                None => bail!("[{t}] in config is not a table"),
            }
        }
    };
    match value {
        Some(v) => {
            // Keep the existing key's decor (trailing comments) when replacing a value.
            match table.get_mut(leaf).and_then(|i| i.as_value_mut()) {
                Some(old) => {
                    let decor = old.decor().clone();
                    if let Ok(new) = to_item(v).into_value() {
                        *old = new;
                        *old.decor_mut() = decor;
                    }
                }
                None => {
                    table.insert(leaf, to_item(v));
                }
            }
        }
        None => {
            table.remove(leaf);
        }
    }
    let new_text = doc.to_string();
    toml::from_str::<Config>(&new_text).map_err(|e| anyhow::anyhow!("invalid config: {e}"))?;

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, new_text).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    Ok(())
}

/// Like `Config::load` but returns the error. A missing file is `Ok(Config::default())`.
pub fn try_load(path: &Path) -> Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(s) => toml::from_str(&s).with_context(|| format!("invalid config {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mimir-cfgedit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("config.toml")
    }

    fn def(key: &str) -> &'static SettingDef {
        settings().iter().find(|d| d.key == key).unwrap()
    }

    #[test]
    fn keeps_comments_and_other_keys() {
        let p = tmp("keep");
        std::fs::write(
            &p,
            "# my config\nleader = \"ctrl-a\" # leader\nnotifications = false\n",
        )
        .unwrap();
        write_setting(&p, "default_agent", Some(SettingValue::Str("agy".into()))).unwrap();
        write_setting(&p, "leader", Some(SettingValue::Str("ctrl-b".into()))).unwrap();
        let t = std::fs::read_to_string(&p).unwrap();
        assert!(t.contains("# my config"));
        assert!(t.contains("# leader"));
        assert!(t.contains("notifications = false"));
        let c = try_load(&p).unwrap();
        assert_eq!(c.default_agent, "agy");
        assert_eq!(c.leader, "ctrl-b");
    }

    #[test]
    fn creates_file_and_factory_table() {
        let p = tmp("create");
        std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
        write_setting(&p, "factory.worker_slots", Some(SettingValue::Int(5))).unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().contains("[factory]"));
        assert_eq!(try_load(&p).unwrap().factory.worker_slots, 5);
    }

    #[test]
    fn none_removes_key() {
        let p = tmp("remove");
        std::fs::write(&p, "[factory]\nworker_slots = 7\ntest_cmd = \"x\"\n").unwrap();
        write_setting(&p, "factory.worker_slots", None).unwrap();
        let c = try_load(&p).unwrap();
        assert_eq!(c.factory.worker_slots, 3);
        assert_eq!(c.factory.test_cmd.as_deref(), Some("x"));
        // Removing from a missing table is a no-op.
        let q = tmp("remove2");
        write_setting(&q, "factory.pr_base", None).unwrap();
    }

    #[test]
    fn invalid_value_leaves_file_untouched() {
        let p = tmp("invalid");
        std::fs::write(&p, "# c\nnotifications = true\n").unwrap();
        let before = std::fs::read_to_string(&p).unwrap();
        assert!(
            write_setting(&p, "notifications", Some(SettingValue::Str("maybe".into()))).is_err()
        );
        assert!(write_setting(&p, "factory.worker_slots", Some(SettingValue::Int(1000))).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before);
    }

    #[test]
    fn get_and_default_match_kind() {
        let cfg = Config::default();
        for d in settings() {
            for v in [get(&cfg, d.key), default_value(d.key)] {
                match d.kind {
                    SettingKind::Bool => {
                        assert!(matches!(v, Some(SettingValue::Bool(_))), "{}", d.key)
                    }
                    SettingKind::Int { .. } => {
                        assert!(matches!(v, Some(SettingValue::Int(_))), "{}", d.key)
                    }
                    SettingKind::Str | SettingKind::Choice(_) => {
                        assert!(matches!(v, Some(SettingValue::Str(_))), "{}", d.key)
                    }
                    SettingKind::OptStr => {
                        assert!(v.is_none() || matches!(v, Some(SettingValue::Str(_))))
                    }
                    SettingKind::StrList => {
                        assert!(matches!(v, Some(SettingValue::StrList(_))), "{}", d.key)
                    }
                }
            }
            // Defaults must be accepted by parse_input (except unset OptStr).
            if let Some(v) = default_value(d.key) {
                assert_eq!(parse_input(d, &display(&v)).unwrap(), Some(v), "{}", d.key);
            }
        }
        assert_eq!(get(&cfg, "nope"), None);
    }

    #[test]
    fn parse_input_edge_cases() {
        assert_eq!(
            parse_input(def("notifications"), " Yes ").unwrap(),
            Some(SettingValue::Bool(true))
        );
        assert_eq!(
            parse_input(def("notifications"), "off").unwrap(),
            Some(SettingValue::Bool(false))
        );
        assert!(parse_input(def("notifications"), "maybe").is_err());
        assert!(parse_input(def("factory.worker_slots"), "0").is_err());
        assert!(parse_input(def("factory.worker_slots"), "33").is_err());
        assert!(parse_input(def("factory.worker_slots"), "x").is_err());
        assert_eq!(
            parse_input(def("factory.worker_slots"), "32").unwrap(),
            Some(SettingValue::Int(32))
        );
        assert_eq!(parse_input(def("shell"), "  ").unwrap(), None);
        assert!(parse_input(def("leader"), "").is_err());
        assert_eq!(
            parse_input(def("projects_dirs"), " ~/a, ,~/b,").unwrap(),
            Some(SettingValue::StrList(vec!["~/a".into(), "~/b".into()]))
        );
        assert!(parse_input(def("default_agent"), "gpt").is_err());
        assert!(parse_input(def("default_agent"), "agy").is_ok());
        assert_eq!(
            display(&SettingValue::StrList(vec!["a".into(), "b".into()])),
            "a, b"
        );
    }

    #[test]
    fn try_load_errors() {
        let p = tmp("load");
        assert_eq!(try_load(&p).unwrap().leader, Config::default().leader);
        std::fs::write(&p, "leader = [").unwrap();
        assert!(try_load(&p).is_err());
    }
}
