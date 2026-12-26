//! Claude Code adapter.
//!
//! Hooks are injected per launch via `claude --settings <file>` (merged by Claude Code with
//! the user's own settings), so nothing global is installed. Claude Code reads only one
//! `--settings`, so settings files named in `[agents.claude] settings` or passed as
//! `--settings` in its `args` (e.g. by a `claude` wrapper) are merged into that file. Hook payload reference:
//! https://code.claude.com/docs/en/hooks (snake_case fields: `session_id`,
//! `hook_event_name`, `permission_mode`, `tool_name`, `tool_input`, `notification_type`).

use super::{AgentAdapter, AgentEvent, LaunchCtx, base_command_with, hook_command, str_field};
use crate::config::{Config, Paths};
use mimir_core::factory::AskKind;
use mimir_core::usage::{ModelTokens, TokenTotals};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub struct ClaudeAdapter;

/// Hook events mimir subscribes to. Tool events take a matcher.
const EVENTS: &[(&str, bool)] = &[
    ("SessionStart", false),
    ("UserPromptSubmit", false),
    ("PreToolUse", true),
    ("PostToolUse", true),
    ("Stop", false),
    ("Notification", false),
];

/// Where the generated settings file lives.
pub fn settings_path() -> PathBuf {
    Paths::data_dir().join("hooks").join("claude-settings.json")
}

/// The settings JSON whose hooks forward every event to `mimir hook --agent claude`.
pub fn settings_json(mimir_exe: &Path) -> Value {
    let handler = json!({
        "type": "command",
        "command": hook_command(mimir_exe, "claude"),
        "timeout": 5
    });
    let mut hooks = serde_json::Map::new();
    for (ev, tool) in EVENTS {
        let group = if *tool {
            json!({ "matcher": "*", "hooks": [handler.clone()] })
        } else {
            json!({ "hooks": [handler.clone()] })
        };
        hooks.insert(ev.to_string(), json!([group]));
    }
    json!({ "hooks": hooks })
}

/// Write the settings file to `path` (creating parent dirs). Skips the write if unchanged.
pub fn write_settings(path: &Path, mimir_exe: &Path) -> anyhow::Result<()> {
    write_json(path, &settings_json(mimir_exe))
}

fn write_json(path: &Path, v: &Value) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let content = serde_json::to_string_pretty(v)?;
    if std::fs::read_to_string(path).ok().as_deref() != Some(content.as_str()) {
        std::fs::write(path, content)?;
    }
    Ok(())
}

/// Claude Code's config dir (`$CLAUDE_CONFIG_DIR`, else `~/.claude`) and its global config
/// file (`<dir>/.claude.json` with `$CLAUDE_CONFIG_DIR`, else `~/.claude.json`).
pub(crate) fn claude_dirs() -> Option<(PathBuf, PathBuf)> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) if !d.is_empty() => {
            let d = PathBuf::from(d);
            let global = d.join(".claude.json");
            Some((d, global))
        }
        _ => {
            let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
            Some((home.join(".claude"), home.join(".claude.json")))
        }
    }
}

/// The Claude Code skill that hands the current session over to mimir (`mimir adopt`).
pub const HANDOFF_SKILL: &str = "---
name: mimir-handoff
description: Hand this Claude Code session over to mimir. Use when the user says \"send this session to mimir\", \"move this to mimir\", \"hand off to mimir\" or similar.
---

# Hand this session over to mimir

1. Run `mimir adopt` with the Bash tool (no arguments).
2. Relay its output to the user in one line.
3. Stop. Do nothing else: mimir terminates this Claude Code process in a couple of seconds
   and resumes this conversation in a new mimir session.

If the command fails, show its error message and stop.
";

/// Write the handoff skill to `<claude_dir>/skills/mimir-handoff/SKILL.md`. Replaces an
/// existing file only if that is also a `mimir-handoff` skill; returns the path.
pub fn install_handoff_skill(claude_dir: &Path) -> anyhow::Result<PathBuf> {
    let path = claude_dir
        .join("skills")
        .join("mimir-handoff")
        .join("SKILL.md");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if existing == HANDOFF_SKILL {
            return Ok(path);
        }
        let named = existing
            .strip_prefix("---")
            .and_then(|rest| rest.split("\n---").next())
            .is_some_and(|fm| fm.lines().any(|l| l.trim() == "name: mimir-handoff"));
        if !named {
            anyhow::bail!(
                "{} exists and is not the mimir-handoff skill; not overwriting it",
                path.display()
            );
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, HANDOFF_SKILL)?;
    Ok(path)
}

/// Remove `--settings <v>` pairs and `--settings=<v>` from `args`; returns the remaining args
/// and the removed values.
fn split_settings_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut rest, mut vals) = (vec![], vec![]);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--settings" {
            if let Some(v) = it.next() {
                vals.push(v.clone());
            }
        } else if let Some(v) = a.strip_prefix("--settings=") {
            vals.push(v.to_string());
        } else {
            rest.push(a.clone());
        }
    }
    (rest, vals)
}

/// The user's extra settings: `[agents.claude] settings` entries, then `--settings` values
/// from its `args`. Each is a file path or inline JSON; unreadable ones are skipped.
fn user_settings(config: &Config) -> Vec<Value> {
    let Some(a) = config.agents.get("claude") else {
        return vec![];
    };
    let from_args = split_settings_args(&a.args).1;
    a.settings
        .iter()
        .chain(from_args.iter())
        .filter_map(|v| {
            let val = if v.trim_start().starts_with('{') {
                serde_json::from_str(v).unwrap_or(Value::Null)
            } else {
                read_json(&mimir_core::config::expand_tilde(v))
            };
            if val.is_object() {
                Some(val)
            } else {
                eprintln!("mimir: ignoring unreadable claude settings '{v}'");
                None
            }
        })
        .collect()
}

fn merge_into(dst: &mut Value, src: &Value) {
    match (dst, src) {
        (Value::Object(d), Value::Object(s)) => {
            for (k, v) in s {
                match d.get_mut(k) {
                    Some(e) => merge_into(e, v),
                    None => {
                        d.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (Value::Array(d), Value::Array(s)) => {
            for v in s {
                if !d.contains(v) {
                    d.push(v.clone());
                }
            }
        }
        (d, s) => *d = s.clone(),
    }
}

/// Deep-merge `base` in order, then `ours`: objects merge, arrays concatenate without
/// duplicates, later scalars win.
pub fn merge_settings(base: &[Value], ours: &Value) -> Value {
    let mut out = Value::Object(Default::default());
    for v in base {
        merge_into(&mut out, v);
    }
    merge_into(&mut out, ours);
    out
}

/// Write `v` to `<data_dir>/hooks/<prefix>-<content hash>.json` and return the path.
fn write_hashed(prefix: &str, v: &Value) -> anyhow::Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let content = serde_json::to_string(v)?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut h);
    let path = Paths::data_dir()
        .join("hooks")
        .join(format!("{prefix}-{:016x}.json", h.finish()));
    write_json(&path, v)?;
    Ok(path)
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null)
}

/// Settings for a lean launch: the hook settings plus every plugin named in `settings`
/// (the user's and the project's settings files) turned off, unless `keep` names it
/// (the part before `@`).
pub fn lean_settings_json(mimir_exe: &Path, settings: &[Value], keep: &[String]) -> Value {
    let mut v = settings_json(mimir_exe);
    let mut plugins = serde_json::Map::new();
    for s in settings {
        let Some(m) = s.get("enabledPlugins").and_then(Value::as_object) else {
            continue;
        };
        for id in m.keys() {
            let name = id.split('@').next().unwrap_or(id);
            if !keep.iter().any(|k| k == name || k == id) {
                plugins.insert(id.clone(), Value::Bool(false));
            }
        }
    }
    if !plugins.is_empty() {
        v["enabledPlugins"] = Value::Object(plugins);
    }
    v
}

/// `--mcp-config` JSON with the MCP servers in `keep`, looked up in the global config's user
/// servers, its servers for `cwd`, and `<cwd>/.mcp.json` (later ones win). None if none match.
pub fn lean_mcp_json(
    global: &Value,
    project_mcp: &Value,
    cwd: &Path,
    keep: &[String],
) -> Option<Value> {
    let sources = [
        global.get("mcpServers"),
        global
            .get("projects")
            .and_then(|p| p.get(cwd.to_string_lossy().as_ref()))
            .and_then(|p| p.get("mcpServers")),
        project_mcp.get("mcpServers"),
    ];
    let mut servers = serde_json::Map::new();
    for src in sources.into_iter().flatten().filter_map(Value::as_object) {
        for (name, def) in src {
            if keep.iter().any(|k| k == name) {
                servers.insert(name.clone(), def.clone());
            }
        }
    }
    (!servers.is_empty()).then(|| json!({ "mcpServers": servers }))
}

/// Write the lean settings for `ctx` and return its path and the `--mcp-config` JSON.
/// The file name carries a hash of its content, so panes of different projects never race
/// on one file.
fn prepare_lean(ctx: &LaunchCtx, keep: &[String]) -> anyhow::Result<(PathBuf, Option<String>)> {
    let (dir, global_path) = claude_dirs().unzip();
    let user = user_settings(ctx.config);
    let mut settings = user.clone();
    if let Some(d) = &dir {
        settings.push(read_json(&d.join("settings.json")));
    }
    for f in ["settings.json", "settings.local.json"] {
        settings.push(read_json(&ctx.cwd.join(".claude").join(f)));
    }
    let v = lean_settings_json(ctx.mimir_exe, &settings, keep);
    let path = write_hashed("claude-settings-lean", &merge_settings(&user, &v))?;
    let global = global_path.map(|p| read_json(&p)).unwrap_or(Value::Null);
    let mcp = lean_mcp_json(
        &global,
        &read_json(&ctx.cwd.join(".mcp.json")),
        ctx.cwd,
        keep,
    );
    Ok((path, mcp.map(|m| m.to_string())))
}

/// `claude [config args] --settings <file> [--strict-mcp-config [--mcp-config <json>]]
/// [--append-system-prompt <s>] [--resume <id>] [--permission-mode <m>] [--model <m>]
/// [--effort <e>] [--allowedTools <a,b>] [-- <prompt>]`
///
/// A lean launch (`ctx.lean_mcp`) also sets `ENABLE_CLAUDEAI_MCP_SERVERS=false`.
fn build_command(
    ctx: &LaunchCtx,
    settings: &Path,
    mcp_config: Option<&str>,
) -> portable_pty::CommandBuilder {
    let mut cmd = base_command_with(ctx.config, "claude", "claude", |a| {
        split_settings_args(&a).0
    });
    cmd.arg("--settings");
    cmd.arg(settings.as_os_str());
    if ctx.lean_mcp.is_some() {
        cmd.env("ENABLE_CLAUDEAI_MCP_SERVERS", "false");
        cmd.arg("--strict-mcp-config");
        if let Some(m) = mcp_config {
            cmd.arg("--mcp-config");
            cmd.arg(m);
        }
    }
    if let Some(s) = ctx.system_prompt.filter(|s| !s.is_empty()) {
        cmd.arg("--append-system-prompt");
        cmd.arg(s);
    }
    if let Some(id) = ctx.resume_id.filter(|s| !s.is_empty()) {
        cmd.arg("--resume");
        cmd.arg(id);
    }
    if let Some(m) = ctx.permission_mode.filter(|s| !s.is_empty()) {
        cmd.arg("--permission-mode");
        cmd.arg(m);
    }
    // After the configured args, so the role's model wins over a global `--model`.
    if let Some(m) = ctx.model.filter(|s| !s.is_empty()) {
        cmd.arg("--model");
        cmd.arg(m);
    }
    if let Some(e) = ctx.effort.filter(|s| !s.is_empty()) {
        cmd.arg("--effort");
        cmd.arg(e);
    }
    if !ctx.allowed_tools.is_empty() {
        cmd.arg("--allowedTools");
        cmd.arg(ctx.allowed_tools.join(","));
    }
    if let Some(p) = ctx.initial_prompt.filter(|s| !s.trim().is_empty()) {
        // `--` ends option parsing, so a variadic option can't swallow the prompt.
        cmd.arg("--");
        cmd.arg(p);
    }
    cmd
}

impl AgentAdapter for ClaudeAdapter {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn command(&self, ctx: &LaunchCtx) -> anyhow::Result<portable_pty::CommandBuilder> {
        if let Some(keep) = ctx.lean_mcp {
            let (settings, mcp) = prepare_lean(ctx, keep)?;
            return Ok(build_command(ctx, &settings, mcp.as_deref()));
        }
        let user = user_settings(ctx.config);
        if user.is_empty() {
            let settings = settings_path();
            write_settings(&settings, ctx.mimir_exe)?;
            return Ok(build_command(ctx, &settings, None));
        }
        let merged = merge_settings(&user, &settings_json(ctx.mimir_exe));
        let settings = write_hashed("claude-settings", &merged)?;
        Ok(build_command(ctx, &settings, None))
    }

    fn map_hook(&self, p: &Value) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        // Every payload carries session_id; reporting it each time captures the resume id
        // even if SessionStart was missed (and follows /clear, which starts a new session).
        if let Some(id) = str_field(p, "session_id") {
            out.push(AgentEvent::SessionStarted { id: id.to_string() });
        }
        let tool = str_field(p, "tool_name").unwrap_or("");
        match str_field(p, "hook_event_name").unwrap_or("") {
            "UserPromptSubmit" => out.push(AgentEvent::Working),
            "PreToolUse" => {
                out.push(AgentEvent::Working);
                // These tools always stop and ask the user (plan approval / a question).
                if matches!(tool, "ExitPlanMode" | "AskUserQuestion") {
                    out.push(AgentEvent::NeedsInput);
                }
            }
            // The tool ran (any permission prompt was answered): the agent is busy again.
            "PostToolUse" => out.push(AgentEvent::Working),
            "Stop" => out.push(AgentEvent::Idle),
            "Notification" => {
                let kind = str_field(p, "notification_type").unwrap_or("");
                let msg = str_field(p, "message").unwrap_or("").to_ascii_lowercase();
                match kind {
                    "permission_prompt" | "elicitation_dialog" => out.push(AgentEvent::NeedsInput),
                    // Fires ~60s after Stop; the pane is already Idle, don't re-notify.
                    "idle_prompt" => {}
                    "" if msg.contains("permission") => out.push(AgentEvent::NeedsInput),
                    _ => {}
                }
            }
            _ => {}
        }
        out
    }

    fn has_hooks(&self) -> bool {
        true
    }

    fn question(&self, p: &Value) -> Option<(AskKind, String, Vec<String>)> {
        match str_field(p, "hook_event_name")? {
            "PreToolUse" => match str_field(p, "tool_name")? {
                "AskUserQuestion" => ask_user_question(p.get("tool_input")?),
                "ExitPlanMode" => Some((
                    AskKind::Permission,
                    "wants approval for its plan".into(),
                    vec![],
                )),
                _ => None,
            },
            "Notification" => {
                let kind = str_field(p, "notification_type").unwrap_or("");
                let msg = str_field(p, "message").unwrap_or("");
                let asks = matches!(kind, "permission_prompt" | "elicitation_dialog")
                    || (kind.is_empty() && msg.to_ascii_lowercase().contains("permission"));
                let text = if msg.is_empty() {
                    "is waiting for input"
                } else {
                    msg
                };
                asks.then(|| (AskKind::Permission, text.to_string(), vec![]))
            }
            _ => None,
        }
    }

    fn last_message(&self, p: &Value) -> Option<String> {
        if str_field(p, "hook_event_name")? != "Stop" {
            return None;
        }
        if let Some(m) = str_field(p, "last_assistant_message").filter(|m| !m.trim().is_empty()) {
            return Some(m.to_string());
        }
        transcript_last_message(Path::new(str_field(p, "transcript_path")?))
    }

    fn context_tokens(&self, p: &Value) -> Option<Option<u64>> {
        let path = str_field(p, "transcript_path")?;
        Some(transcript_context_tokens(Path::new(path)))
    }

    fn token_totals(&self, p: &Value) -> Option<(String, TokenTotals)> {
        let path = str_field(p, "transcript_path")?;
        let totals = transcript_token_totals(Path::new(path))?;
        Some((path.to_string(), totals))
    }
}

/// How far a transcript has been summed, so each hook only reads the new lines.
#[derive(Default)]
struct Cursor {
    /// Bytes consumed (always just past a '\n').
    offset: u64,
    /// Contribution of each message id (Claude Code writes several lines per message).
    by_id: HashMap<String, TokenTotals>,
    totals: TokenTotals,
}

fn cursors() -> &'static Mutex<HashMap<PathBuf, Cursor>> {
    static CURSORS: OnceLock<Mutex<HashMap<PathBuf, Cursor>>> = OnceLock::new();
    CURSORS.get_or_init(Default::default)
}

/// Token totals summed over all assistant messages in a Claude transcript file, read
/// incrementally. Subagents write their own transcripts, which are not included (see
/// `subagents`). `None` if unreadable or no usage yet.
pub fn transcript_token_totals(path: &Path) -> Option<TokenTotals> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut map = cursors().lock().unwrap_or_else(|e| e.into_inner());
    let cur = map.entry(path.to_path_buf()).or_default();
    if len < cur.offset {
        *cur = Cursor::default();
    }
    if len > cur.offset {
        f.seek(SeekFrom::Start(cur.offset)).ok()?;
        let mut r = BufReader::new(f);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = r.read_until(b'\n', &mut buf).ok()?;
            // EOF or a line still being written: pick it up next time.
            if n == 0 || buf.last() != Some(&b'\n') {
                break;
            }
            cur.offset += n as u64;
            if let Some((id, c)) = tokens_in_line(&String::from_utf8_lossy(&buf)) {
                if let Some(old) = cur.by_id.insert(id, c.clone()) {
                    sub_totals(&mut cur.totals, &old);
                }
                cur.totals.add(&c);
            }
        }
    }
    (cur.totals.turns > 0).then(|| cur.totals.clone())
}

fn sub_totals(t: &mut TokenTotals, o: &TokenTotals) {
    t.input = t.input.saturating_sub(o.input);
    t.output = t.output.saturating_sub(o.output);
    t.cache_read = t.cache_read.saturating_sub(o.cache_read);
    t.cache_write = t.cache_write.saturating_sub(o.cache_write);
    t.turns = t.turns.saturating_sub(o.turns);
    for (m, n) in &o.models {
        if let Some(v) = t.models.get_mut(m) {
            v.sub_saturating(n);
            if v.total() == 0 && v.turns == 0 {
                t.models.remove(m);
            }
        }
    }
}

/// `(message id, contribution)` of an assistant transcript line with usage.
fn tokens_in_line(line: &str) -> Option<(String, TokenTotals)> {
    if !line.contains("\"assistant\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if str_field(&v, "type")? != "assistant" {
        return None;
    }
    let model = v.pointer("/message/model").and_then(Value::as_str);
    if model == Some("<synthetic>") {
        return None;
    }
    let id = v
        .pointer("/message/id")
        .and_then(Value::as_str)
        .or_else(|| str_field(&v, "requestId"))?;
    let u = v.pointer("/message/usage")?;
    let num = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut t = TokenTotals {
        input: num("input_tokens"),
        output: num("output_tokens"),
        cache_read: num("cache_read_input_tokens"),
        cache_write: num("cache_creation_input_tokens"),
        turns: 1,
        ..Default::default()
    };
    if t.total() == 0 {
        return None;
    }
    if let Some(m) = model {
        let mt = ModelTokens {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_write: t.cache_write,
            turns: 1,
        };
        t.models.insert(m.to_string(), mt);
    }
    Some((id.to_string(), t))
}

/// An AskUserQuestion `tool_input` as a question: one question gives its text and option
/// labels; several are listed as numbered lines (no options).
fn ask_user_question(input: &Value) -> Option<(AskKind, String, Vec<String>)> {
    let qs = input.get("questions")?.as_array()?;
    let parsed: Vec<(String, Vec<String>)> = qs
        .iter()
        .filter_map(|q| {
            let text = str_field(q, "question")?;
            let text = match str_field(q, "header") {
                Some(h) if qs.len() > 1 => format!("{h}: {text}"),
                _ => text.to_string(),
            };
            let opts = q
                .get("options")
                .and_then(Value::as_array)
                .map(|o| {
                    o.iter()
                        .filter_map(|o| str_field(o, "label").map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Some((text, opts))
        })
        .collect();
    match parsed.len() {
        0 => None,
        1 => {
            let (text, opts) = parsed.into_iter().next()?;
            Some((AskKind::Dialog, text, opts))
        }
        _ => {
            let text = parsed
                .iter()
                .enumerate()
                .map(|(i, (t, o))| {
                    if o.is_empty() {
                        format!("{}. {t}", i + 1)
                    } else {
                        format!("{}. {t} ({})", i + 1, o.join(" / "))
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some((AskKind::Dialog, text, vec![]))
        }
    }
}

/// Text of the last main-thread assistant message of a Claude transcript (its text
/// blocks joined; Claude Code writes one line per content block). `None` if unreadable
/// or that message has no text.
pub fn transcript_last_message(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(1024 * 1024);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(len - start).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.split('\n').skip(usize::from(start > 0)).collect();
    let mut id: Option<String> = None;
    let mut parts: Vec<String> = Vec::new();
    for line in lines.into_iter().rev() {
        if !line.contains("\"assistant\"") {
            if id.is_some() && line.contains("\"user\"") {
                break;
            }
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if str_field(&v, "type") != Some("assistant")
            || v.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let mid = v
            .pointer("/message/id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match &id {
            None => id = Some(mid),
            Some(cur) if *cur != mid => break,
            Some(_) => {}
        }
        let blocks = v.pointer("/message/content");
        let mut texts: Vec<String> = match blocks {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .filter(|b| str_field(b, "type") == Some("text"))
                .filter_map(|b| str_field(b, "text").map(str::to_string))
                .collect(),
            _ => vec![],
        };
        texts.reverse();
        parts.extend(texts);
    }
    parts.reverse();
    let out = parts.join("\n\n");
    (!out.trim().is_empty()).then_some(out)
}

/// Largest transcript tail scanned for the last usage record.
const MAX_TAIL: u64 = 16 * 1024 * 1024;

/// Context size at the end of a Claude transcript (JSONL): the prompt size of the last
/// main-thread assistant message, or the post-compaction size if a compaction came later.
pub fn transcript_context_tokens(path: &Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let mut tail = 64 * 1024;
    loop {
        let start = len.saturating_sub(tail);
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = Vec::new();
        f.by_ref().take(len - start).read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        // Unless we read from the beginning, the first line is cut off.
        let lines = text.split('\n').skip(usize::from(start > 0));
        for line in lines.collect::<Vec<_>>().into_iter().rev() {
            if let Some(found) = usage_in_line(line) {
                return found;
            }
        }
        if start == 0 || tail >= MAX_TAIL {
            return None;
        }
        tail *= 4;
    }
}

/// `Some(size)` if this transcript line settles the current context size.
fn usage_in_line(line: &str) -> Option<Option<u64>> {
    // Cheap pre-filter: most lines are tool results and user messages.
    if !line.contains("compact_boundary") && !line.contains("\"assistant\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    let num = |v: Option<&Value>| v.and_then(Value::as_u64).unwrap_or(0);
    match str_field(&v, "type")? {
        "system" if str_field(&v, "subtype") == Some("compact_boundary") => Some(
            v.pointer("/compactMetadata/postTokens")
                .and_then(Value::as_u64),
        ),
        // Subagent messages don't count toward the main conversation's context.
        "assistant" if v.get("isSidechain").and_then(Value::as_bool) != Some(true) => {
            let u = v.pointer("/message/usage")?;
            let total = num(u.get("input_tokens"))
                + num(u.get("cache_creation_input_tokens"))
                + num(u.get("cache_read_input_tokens"));
            // Synthetic messages (API errors, interrupts) carry zero usage: skip them.
            (total > 0).then_some(Some(total))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn ev(v: Value) -> Vec<AgentEvent> {
        ClaudeAdapter.map_hook(&v)
    }
    fn sid() -> AgentEvent {
        AgentEvent::SessionStarted {
            id: "abc-123".into(),
        }
    }

    #[test]
    fn handoff_skill_install() {
        let dir = std::env::temp_dir().join(format!("mimir-test-{}", crate::model::new_id()));
        let path = install_handoff_skill(&dir).unwrap();
        assert_eq!(path, dir.join("skills/mimir-handoff/SKILL.md"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), HANDOFF_SKILL);
        assert!(HANDOFF_SKILL.starts_with("---\nname: mimir-handoff\n"));
        // An outdated copy of our own skill is replaced.
        std::fs::write(&path, "---\nname: mimir-handoff\n---\nold\n").unwrap();
        install_handoff_skill(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), HANDOFF_SKILL);
        // Someone else's file is left alone.
        std::fs::write(&path, "---\nname: other\n---\nmine\n").unwrap();
        assert!(install_handoff_skill(&dir).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().contains("mine"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_context() {
        let dir = std::env::temp_dir().join(format!("mimir-test-{}", crate::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let asst = |side: bool, i: u64, cc: u64, cr: u64| {
            json!({"type":"assistant","isSidechain":side,"message":{"usage":{
                "input_tokens":i,"cache_creation_input_tokens":cc,"cache_read_input_tokens":cr,"output_tokens":9}}})
            .to_string()
        };
        let user = json!({"type":"user","message":{"content":"x".repeat(200_000)}}).to_string();
        let write = |lines: &[String]| std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        write(std::slice::from_ref(&user));
        assert_eq!(transcript_context_tokens(&path), None);
        // Main-thread usage wins over a later subagent message and zero-usage messages,
        // even when a large line forces reading further back.
        write(&[
            asst(false, 4, 1000, 28000),
            user,
            asst(true, 1, 1, 1),
            asst(false, 0, 0, 0),
        ]);
        assert_eq!(transcript_context_tokens(&path), Some(29004));
        // A later compaction reports its post size.
        let boundary = json!({"type":"system","subtype":"compact_boundary",
            "compactMetadata":{"preTokens":29004,"postTokens":12273}})
        .to_string();
        write(&[asst(false, 4, 1000, 28000), boundary]);
        assert_eq!(transcript_context_tokens(&path), Some(12273));
        assert_eq!(transcript_context_tokens(&dir.join("missing.jsonl")), None);
        assert_eq!(
            ClaudeAdapter.context_tokens(&json!({"hook_event_name":"Stop"})),
            None
        );
        assert_eq!(
            ClaudeAdapter.context_tokens(&json!({"transcript_path": path.to_str().unwrap()})),
            Some(Some(12273))
        );
    }

    #[test]
    fn transcript_tokens_incremental() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("mimir-test-{}", crate::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let asst = |id: &str, side: bool, i: u64, o: u64, cr: u64, cw: u64| {
            json!({"type":"assistant","isSidechain":side,"message":{"id":id,"model":"claude-opus","usage":{
                "input_tokens":i,"output_tokens":o,"cache_read_input_tokens":cr,"cache_creation_input_tokens":cw}}})
            .to_string()
        };
        let user = json!({"type":"user","message":{"content":"assistant"}}).to_string();
        let synth = json!({"type":"assistant","message":{"id":"s","model":"<synthetic>","usage":{
            "input_tokens":5,"output_tokens":5}}})
        .to_string();
        assert_eq!(transcript_token_totals(&path), None);
        // Same id twice (streamed message): counted once, with the latest usage.
        std::fs::write(
            &path,
            [
                asst("m1", false, 10, 1, 100, 20),
                asst("m1", false, 10, 5, 100, 20),
                user,
                synth,
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();
        let t = transcript_token_totals(&path).unwrap();
        assert_eq!(
            (t.input, t.output, t.cache_read, t.cache_write, t.turns),
            (10, 5, 100, 20, 1)
        );
        assert_eq!(t.models["claude-opus"].output, 5);
        assert_eq!(
            (t.models["claude-opus"].input, t.models["claude-opus"].turns),
            (10, 1)
        );

        // Appended lines are picked up; a partial trailing line waits for its newline.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let side = asst("m2", true, 1, 2, 3, 4);
        write!(f, "{}\n{}", side, &side[..10]).unwrap();
        let t = transcript_token_totals(&path).unwrap();
        assert_eq!((t.input, t.output, t.turns), (11, 7, 2));
        let off = cursors().lock().unwrap()[&path].offset;
        writeln!(f, "{}", &asst("m3", false, 1, 1, 0, 0)[10..]).unwrap();
        // The completed line had m2's first 10 bytes glued to m3's rest: it's m3.
        let t = transcript_token_totals(&path).unwrap();
        assert_eq!((t.input, t.output, t.turns), (12, 8, 3));
        assert!(cursors().lock().unwrap()[&path].offset > off);
        // Unchanged file: same totals.
        assert_eq!(transcript_token_totals(&path).unwrap().turns, 3);

        // Truncation (rewrite smaller) starts over.
        drop(f);
        std::fs::write(&path, asst("x", false, 7, 7, 0, 0) + "\n").unwrap();
        let t = transcript_token_totals(&path).unwrap();
        assert_eq!((t.input, t.output, t.turns), (7, 7, 1));
        assert_eq!(t.models["claude-opus"].output, 7);
        assert_eq!(
            (t.models["claude-opus"].input, t.models["claude-opus"].turns),
            (7, 1)
        );

        let (k, _) = ClaudeAdapter
            .token_totals(&json!({"transcript_path": path.to_str().unwrap()}))
            .unwrap();
        assert_eq!(k, path.to_str().unwrap());
        assert_eq!(ClaudeAdapter.token_totals(&json!({})), None);
    }

    #[test]
    fn settings_shape() {
        let v = settings_json(Path::new("/opt/mimir"));
        let h = &v["hooks"];
        for (e, tool) in EVENTS {
            let g = &h[*e][0];
            assert_eq!(g["hooks"][0]["type"], "command");
            assert_eq!(g["hooks"][0]["command"], "/opt/mimir hook --agent claude");
            assert_eq!(g.get("matcher").is_some(), *tool, "{e}");
        }
    }

    #[test]
    fn writes_settings_file() {
        let dir = std::env::temp_dir().join(format!("mimir-test-{}", crate::model::new_id()));
        let path = dir.join("hooks").join("claude-settings.json");
        write_settings(&path, Path::new("/opt/mimir")).unwrap();
        write_settings(&path, Path::new("/opt/mimir")).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(v["hooks"]["Stop"].is_array());
    }

    #[test]
    fn split_settings() {
        let a: Vec<String> = [
            "--model",
            "x",
            "--settings",
            "/a.json",
            "--settings=/b.json",
            "-v",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (rest, vals) = split_settings_args(&a);
        assert_eq!(rest, ["--model", "x", "-v"]);
        assert_eq!(vals, ["/a.json", "/b.json"]);
    }

    #[test]
    fn merge_keeps_both() {
        let user = json!({
            "env": {"A": "1"},
            "permissions": {"allow": ["x", "y"]},
            "enabledPlugins": {"p@m": true},
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "u"}]}]}
        });
        let ours = json!({
            "permissions": {"allow": ["y", "z"]},
            "enabledPlugins": {"p@m": false},
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "m"}]}],
                      "Notification": [{"hooks": []}]}
        });
        let m = merge_settings(&[user], &ours);
        assert_eq!(m["env"]["A"], "1");
        assert_eq!(m["permissions"]["allow"], json!(["x", "y", "z"]));
        assert_eq!(m["enabledPlugins"]["p@m"], false);
        assert_eq!(m["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(m["hooks"]["Notification"].as_array().unwrap().len(), 1);
        let only = json!({"hooks": {}});
        assert_eq!(merge_settings(&[], &only), only);
    }

    #[test]
    fn launch_args() {
        let mut cfg = Config::default();
        cfg.agents.insert(
            "claude".into(),
            crate::config::AgentConfig {
                command: "/bin/claude".into(),
                args: vec![
                    "--model".into(),
                    "opus".into(),
                    "--settings".into(),
                    "/w.json".into(),
                ],
                settings: vec![],
            },
        );
        let ctx = LaunchCtx {
            pane_id: "p",
            session_id: "s",
            cwd: Path::new("/tmp"),
            mimir_exe: Path::new("/opt/mimir"),
            resume_id: Some("abc"),
            config: &cfg,
            system_prompt: None,
            initial_prompt: None,
            permission_mode: None,
            model: None,
            effort: None,
            lean_mcp: None,
            allowed_tools: &[],
        };
        // build_command only (command() also writes the real settings file).
        let cmd = build_command(&ctx, Path::new("/s.json"), None);
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            [
                "/bin/claude",
                "--model",
                "opus",
                "--settings",
                "/s.json",
                "--resume",
                "abc"
            ]
        );
        let ctx = LaunchCtx {
            resume_id: None,
            config: &Config::default(),
            ..ctx
        };
        let argv: Vec<String> = build_command(&ctx, Path::new("/s.json"), None)
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv, ["claude", "--settings", "/s.json"]);

        // Factory panes: role prompt, permission override, allowed tools and initial prompt.
        let ctx = LaunchCtx {
            system_prompt: Some("be a worker"),
            initial_prompt: Some("do the task"),
            permission_mode: Some("acceptEdits"),
            model: Some("haiku"),
            allowed_tools: &["Bash(mimir report:*)", "Bash(git diff:*)"],
            resume_id: Some("abc"),
            ..ctx
        };
        let argv: Vec<String> = build_command(&ctx, Path::new("/s.json"), None)
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            [
                "claude",
                "--settings",
                "/s.json",
                "--append-system-prompt",
                "be a worker",
                "--resume",
                "abc",
                "--permission-mode",
                "acceptEdits",
                "--model",
                "haiku",
                "--allowedTools",
                "Bash(mimir report:*),Bash(git diff:*)",
                "--",
                "do the task"
            ]
        );

        // Effort comes after the model; a lean launch drops MCP servers and connectors.
        let keep = vec!["notes".to_string()];
        let ctx = LaunchCtx {
            system_prompt: None,
            initial_prompt: None,
            permission_mode: None,
            allowed_tools: &[],
            resume_id: None,
            model: Some("sonnet"),
            effort: Some("low"),
            lean_mcp: Some(&keep),
            ..ctx
        };
        let cmd = build_command(&ctx, Path::new("/s.json"), Some("{\"mcpServers\":{}}"));
        let argv: Vec<String> = cmd
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv,
            [
                "claude",
                "--settings",
                "/s.json",
                "--strict-mcp-config",
                "--mcp-config",
                "{\"mcpServers\":{}}",
                "--model",
                "sonnet",
                "--effort",
                "low"
            ]
        );
        assert_eq!(
            cmd.get_env("ENABLE_CLAUDEAI_MCP_SERVERS")
                .map(|v| v.to_string_lossy().into_owned())
                .as_deref(),
            Some("false")
        );
        // Not lean: no env, no MCP flags.
        let ctx = LaunchCtx {
            lean_mcp: None,
            effort: None,
            ..ctx
        };
        let cmd = build_command(&ctx, Path::new("/s.json"), None);
        assert!(cmd.get_env("ENABLE_CLAUDEAI_MCP_SERVERS").is_none());
        assert_eq!(cmd.get_argv().len(), 5);
    }

    #[test]
    fn lean_settings_turn_off_plugins() {
        let user = json!({"enabledPlugins": {"ui@m": true, "metrics@co": true}});
        let project = json!({"enabledPlugins": {"lsp@m": true}});
        let v = lean_settings_json(
            Path::new("/opt/mimir"),
            &[user, Value::Null, project],
            &["metrics".into()],
        );
        assert!(v["hooks"]["Stop"].is_array());
        assert_eq!(v["enabledPlugins"], json!({"ui@m": false, "lsp@m": false}));
        // Nothing enabled anywhere: no enabledPlugins key at all.
        let v = lean_settings_json(Path::new("/opt/mimir"), &[Value::Null], &[]);
        assert!(v.get("enabledPlugins").is_none());
    }

    #[test]
    fn lean_mcp_keeps_listed_servers() {
        let global = json!({
            "mcpServers": {"notes": {"command": "notes-mcp"}, "big": {"url": "x"}},
            "projects": {"/w": {"mcpServers": {"local": {"command": "l"}}}}
        });
        let project = json!({"mcpServers": {"notes": {"command": "project-notes"}}});
        let keep = ["notes".to_string(), "local".to_string()];
        assert_eq!(
            lean_mcp_json(&global, &project, Path::new("/w"), &keep),
            Some(json!({"mcpServers": {
                "notes": {"command": "project-notes"},
                "local": {"command": "l"}
            }}))
        );
        assert_eq!(
            lean_mcp_json(&global, &Value::Null, Path::new("/w"), &[]),
            None
        );
    }

    #[test]
    fn maps_events() {
        assert_eq!(
            ev(json!({"session_id":"abc-123","hook_event_name":"SessionStart","source":"startup"})),
            vec![sid()]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"UserPromptSubmit","permission_mode":"plan","prompt":"hi"})
            ),
            vec![sid(), AgentEvent::Working]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"PreToolUse","permission_mode":"default",
                "tool_name":"Bash","tool_input":{"command":"cargo test"}})
            ),
            vec![sid(), AgentEvent::Working]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"PostToolUse","tool_name":"Bash",
                "tool_input":{"command":"cargo test"},"tool_response":{}})
            ),
            vec![sid(), AgentEvent::Working]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"PreToolUse","permission_mode":"auto",
                "tool_name":"AskUserQuestion","tool_input":{}})
            ),
            vec![sid(), AgentEvent::Working, AgentEvent::NeedsInput]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"PreToolUse","permission_mode":"plan",
                "tool_name":"ExitPlanMode","tool_input":{"plan":"..."}})
            ),
            vec![sid(), AgentEvent::Working, AgentEvent::NeedsInput]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"PostToolUse","permission_mode":"plan",
                "tool_name":"ExitPlanMode","tool_input":{"plan":"..."}})
            ),
            vec![sid(), AgentEvent::Working]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"Notification",
                "message":"Claude needs your permission to use Bash","notification_type":"permission_prompt"})
            ),
            vec![sid(), AgentEvent::NeedsInput]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"Notification",
                "message":"Claude is waiting for your input","notification_type":"idle_prompt"})
            ),
            vec![sid()]
        );
        assert_eq!(
            ev(
                json!({"session_id":"abc-123","hook_event_name":"Notification",
                "message":"Claude needs your permission to use Edit"})
            ),
            vec![sid(), AgentEvent::NeedsInput]
        );
        assert_eq!(
            ev(json!({"session_id":"abc-123","hook_event_name":"Stop","stop_hook_active":false})),
            vec![sid(), AgentEvent::Idle]
        );
        assert_eq!(ev(json!({"raw":"garbage"})), vec![]);
    }

    #[test]
    fn questions() {
        let q = |v: Value| ClaudeAdapter.question(&v);
        assert_eq!(
            q(
                json!({"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion",
                "tool_input":{"questions":[{"question":"Which table?","header":"Table",
                "options":[{"label":"users","description":"x"},{"label":"accounts"}]}]}})
            ),
            Some((
                AskKind::Dialog,
                "Which table?".into(),
                vec!["users".into(), "accounts".into()]
            ))
        );
        assert_eq!(
            q(
                json!({"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion",
                "tool_input":{"questions":[
                    {"question":"Which table?","header":"Table","options":[{"label":"users"},{"label":"accounts"}]},
                    {"question":"Add an index?","header":"Index"}]}})
            ),
            Some((
                AskKind::Dialog,
                "1. Table: Which table? (users / accounts)\n2. Index: Add an index?".into(),
                vec![]
            ))
        );
        assert_eq!(
            q(json!({"hook_event_name":"PreToolUse","tool_name":"ExitPlanMode","tool_input":{}})),
            Some((
                AskKind::Permission,
                "wants approval for its plan".into(),
                vec![]
            ))
        );
        assert_eq!(
            q(
                json!({"hook_event_name":"Notification","notification_type":"permission_prompt",
                "message":"Claude needs your permission to use Bash"})
            ),
            Some((
                AskKind::Permission,
                "Claude needs your permission to use Bash".into(),
                vec![]
            ))
        );
        assert_eq!(
            q(json!({"hook_event_name":"Notification","message":"Claude needs your permission to use Edit"}))
                .map(|x| x.0),
            Some(AskKind::Permission)
        );
        assert_eq!(
            q(
                json!({"hook_event_name":"Notification","notification_type":"idle_prompt",
                "message":"Claude is waiting for your input"})
            ),
            None
        );
        assert_eq!(
            q(json!({"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{}})),
            None
        );
    }

    #[test]
    fn last_message() {
        let lm = |v: Value| ClaudeAdapter.last_message(&v);
        assert_eq!(
            lm(json!({"hook_event_name":"Stop","last_assistant_message":"Should I use A or B?"})),
            Some("Should I use A or B?".into())
        );
        assert_eq!(
            lm(json!({"hook_event_name":"PreToolUse","last_assistant_message":"x"})),
            None
        );

        let dir = std::env::temp_dir().join(format!("mimir-test-{}", crate::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let asst = |id: &str, side: bool, content: Value| {
            json!({"type":"assistant","isSidechain":side,"message":{"id":id,"role":"assistant","content":content}})
                .to_string()
        };
        let user = json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]}})
            .to_string();
        let lines = [
            asst("m1", false, json!([{"type":"text","text":"old"}])),
            user,
            asst(
                "m2",
                false,
                json!([{"type":"text","text":"Done with the schema."}]),
            ),
            asst(
                "m2",
                false,
                json!([{"type":"tool_use","name":"Bash","input":{}}]),
            ),
            asst(
                "m2",
                false,
                json!([{"type":"text","text":"Which table should I use?"}]),
            ),
            asst("s1", true, json!([{"type":"text","text":"subagent"}])),
            json!({"type":"system","subtype":"x"}).to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        assert_eq!(
            transcript_last_message(&path),
            Some("Done with the schema.\n\nWhich table should I use?".into())
        );
        assert_eq!(
            lm(json!({"hook_event_name":"Stop","transcript_path": path.to_str().unwrap()})),
            Some("Done with the schema.\n\nWhich table should I use?".into())
        );
        assert_eq!(transcript_last_message(&dir.join("missing.jsonl")), None);
    }
}
