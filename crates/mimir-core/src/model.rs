//! Shared data model. Persisted by the daemon to `state.json` and broadcast to clients.

use crate::factory::{Role, Run};
use crate::hub::{Hub, HubRole};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

pub type Id = String;

pub fn new_id() -> Id {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Runtime status of a pane (and, aggregated, of a session).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default, PartialOrd, Ord)]
pub enum Status {
    /// Process exited.
    Exited,
    /// Agent finished its turn; your move.
    #[default]
    Idle,
    /// Agent is busy.
    Working,
    /// Agent is blocked on you (permission prompt etc.). Highest priority.
    Waiting,
}

impl Status {
    pub fn dot(self) -> &'static str {
        match self {
            Status::Working => "●",
            Status::Waiting => "◐",
            Status::Idle => "○",
            Status::Exited => "✕",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Project {
    pub id: Id,
    pub name: String,
    pub path: PathBuf,
    /// Adapter name, e.g. "claude" or "agy".
    pub default_agent: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    /// Whether mimir created `branch` for this session (as opposed to checking out a branch
    /// that already existed). Only branches mimir created are deleted when the worktree is
    /// removed. Defaults to false for sessions stored before this field existed.
    #[serde(default)]
    pub created_branch: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum PaneKind {
    /// A coding agent. `agent_session_id` is the agent's own conversation id, used for resume.
    Agent {
        agent: String,
        agent_session_id: Option<String>,
    },
    Shell,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Pane {
    pub id: Id,
    pub kind: PaneKind,
    pub cwd: PathBuf,
    pub title: String,
    pub status: Status,
    /// Unix seconds of last PTY output (used for output-based idle detection).
    #[serde(default)]
    pub last_output: u64,
    /// Tokens in the agent's context window, as last reported (agent panes only).
    #[serde(default)]
    pub context_tokens: Option<u64>,
    /// Token totals per transcript path (several after /clear or resume; agent panes only).
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<String, crate::usage::TokenTotals>,
    /// Command a Shell pane runs instead of an interactive shell (it drops into a shell
    /// when the command quits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

impl Pane {
    /// Token totals summed over all of this pane's transcripts.
    pub fn token_totals(&self) -> crate::usage::TokenTotals {
        let mut t = crate::usage::TokenTotals::default();
        for v in self.tokens.values() {
            t.add(v);
        }
        t
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Session {
    pub id: Id,
    pub project_id: Id,
    pub title: String,
    pub worktree: Option<Worktree>,
    pub panes: Vec<Pane>,
    pub created_at: u64,
    pub archived: bool,
    /// Set when this session belongs to a factory run (its panes are the run's agents).
    #[serde(default)]
    pub run_id: Option<Id>,
    /// Set when this session is a hub: a long-lived orchestrator with children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub: Option<Hub>,
}

impl Session {
    /// Aggregate status: the "most urgent" pane status.
    pub fn status(&self) -> Status {
        self.panes
            .iter()
            .map(|p| p.status)
            .max()
            .unwrap_or(Status::Exited)
    }
    /// Largest known context size among the session's agent panes.
    pub fn context_tokens(&self) -> Option<u64> {
        self.panes.iter().filter_map(|p| p.context_tokens).max()
    }
    /// Token totals summed over the session's panes.
    pub fn token_totals(&self) -> crate::usage::TokenTotals {
        let mut t = crate::usage::TokenTotals::default();
        for p in &self.panes {
            t.add(&p.token_totals());
        }
        t
    }
    /// Token totals of a hub: its open panes, built-in subagents, closed children and
    /// everything no longer listed. Never shrinks. (Just the panes' for other sessions.)
    pub fn hub_tokens(&self) -> crate::usage::TokenTotals {
        let mut t = self.token_totals();
        if let Some(h) = &self.hub {
            h.subagents.iter().for_each(|a| t.add(&a.tokens));
            h.children
                .iter()
                .filter(|c| c.closed_at.is_some())
                .for_each(|c| t.add(&c.tokens));
            t.add(&h.retired_tokens);
        }
        t
    }
    /// Sample the hub's token totals into its history if they changed.
    pub fn sample_hub_tokens(&mut self, now: u64) {
        let t = self.hub_tokens();
        if let Some(h) = &mut self.hub
            && h.token_history.last().map_or(t.total() > 0, |s| {
                (s.total, s.output) != (t.total(), t.output)
            })
        {
            crate::factory::sample_tokens(&mut h.token_history, &t, now);
        }
    }
    pub fn cwd(&self, project: &Project) -> PathBuf {
        self.worktree
            .as_ref()
            .map(|w| w.path.clone())
            .unwrap_or_else(|| project.path.clone())
    }
}

/// Client view state, persisted so reopening lands where you left off.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct UiState {
    pub selected_session: Option<Id>,
    /// session id -> index of the active pane
    pub selected_pane: HashMap<Id, usize>,
    /// collapsed project ids in the sidebar
    pub collapsed: Vec<Id>,
    pub show_archived: bool,
    #[serde(default)]
    pub factory: FactoryUi,
    /// Sidebar width in columns (None = default width).
    #[serde(default)]
    pub sidebar_width: Option<u16>,
    /// project id -> the last choices made in the New dialog for that project.
    #[serde(default)]
    pub new_defaults: HashMap<Id, NewDefaults>,
    /// Recently used sessions and runs, most recent first (the sidebar's "Recent" group).
    #[serde(default)]
    pub recent: Vec<RecentRef>,
}

/// A recently used sidebar item.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum RecentRef {
    Session(Id),
    Run(Id),
}

/// What the New dialog creates.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum NewKind {
    /// A normal session.
    #[default]
    Normal,
    /// A build-factory request (run).
    Builder,
    /// A hub session: a long-lived orchestrator with children.
    Hub,
}

/// The last choices made in the New dialog for one project, used as the
/// dialog's defaults the next time. Title, branch and request text are never
/// remembered.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct NewDefaults {
    pub kind: NewKind,
    /// Normal session: create a worktree.
    pub worktree: bool,
    /// Normal session: agent name (None = the project's default agent).
    pub agent: Option<String>,
    /// Builder: work directly in the project folder instead of a new worktree.
    pub in_place: bool,
    /// Builder: what to do with the result (None = pick from the repo).
    pub target: Option<crate::factory::Target>,
    /// Builder: skip the review stage.
    pub skip_review: bool,
    /// Builder: who reviews (None = `[factory] reviewer`).
    pub reviewer: Option<crate::factory::RunReviewer>,
    /// Builder: approve review findings before they go back to the workers (None =
    /// `[factory] approve_findings`).
    pub approve_findings: Option<bool>,
}

impl Default for NewDefaults {
    fn default() -> Self {
        NewDefaults {
            kind: NewKind::Normal,
            worktree: true,
            agent: None,
            in_place: false,
            target: None,
            skip_review: false,
            reviewer: None,
            approve_findings: None,
        }
    }
}

/// Factory view state of the TUI (persisted by the daemon).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct FactoryUi {
    /// Overview view: 1 kanban, 2 pipeline rows + inbox (default), 3 timeline, 4 worker lanes.
    pub view: u8,
    /// Board filter: only this project (None = all).
    pub project_filter: Option<Id>,
    /// Board filter: only runs that need you.
    pub needs_me_only: bool,
    pub selected_run: Option<Id>,
}

impl Default for FactoryUi {
    fn default() -> Self {
        FactoryUi {
            view: 2,
            project_filter: None,
            needs_me_only: false,
            selected_run: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct AppState {
    pub projects: Vec<Project>,
    pub sessions: Vec<Session>,
    pub ui: UiState,
    #[serde(default)]
    pub runs: Vec<Run>,
    /// Worker slots shared by all runs (adjustable at runtime; 0 = use config default).
    #[serde(default)]
    pub worker_slots: u8,
    /// Plan usage per agent (filled by the daemon's usage poller).
    #[serde(default)]
    pub usage: Vec<crate::usage::AgentUsage>,
    /// Token usage of all Claude sessions on this machine (filled by the daemon).
    #[serde(default)]
    pub token_stats: Option<crate::usage::TokenStats>,
}

impl AppState {
    pub fn usage_for(&self, agent: &str) -> Option<&crate::usage::AgentUsage> {
        self.usage.iter().find(|u| u.agent == agent)
    }
    pub fn project(&self, id: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.id == id)
    }
    pub fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }
    pub fn session_mut(&mut self, id: &str) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }
    pub fn run(&self, id: &str) -> Option<&Run> {
        self.runs.iter().find(|r| r.id == id)
    }
    pub fn run_mut(&mut self, id: &str) -> Option<&mut Run> {
        self.runs.iter_mut().find(|r| r.id == id)
    }
    /// The run a pane belongs to, with its role.
    pub fn run_for_pane(&self, pane_id: &str) -> Option<(&Run, Role)> {
        self.runs
            .iter()
            .find_map(|r| r.role_of(pane_id).map(|(role, _)| (r, role)))
    }
    /// The hub session a pane has a role in (its orchestrator or an open child).
    pub fn hub_for_pane(&self, pane_id: &str) -> Option<(&Session, HubRole)> {
        self.sessions
            .iter()
            .find_map(|s| Some((s, s.hub.as_ref()?.role_of(pane_id)?)))
    }
    /// Worker slots in use across all runs.
    pub fn busy_slots(&self) -> usize {
        self.runs.iter().map(|r| r.active_workers()).sum()
    }
    /// Runs that need the user, oldest first.
    pub fn runs_needing_you(&self) -> Vec<&Run> {
        let mut v: Vec<&Run> = self.runs.iter().filter(|r| r.needs_you()).collect();
        v.sort_by_key(|r| r.stage_since());
        v
    }
    /// Resolve a run by full id, short id ("r-9313") or id prefix. When several runs match,
    /// the unfinished ones win if exactly one is left (finished runs keep their ids).
    pub fn find_run(&self, id: &str) -> Result<&Run, String> {
        let id = id.trim();
        if let Some(r) = self.runs.iter().find(|r| r.id == id) {
            return Ok(r);
        }
        let rest = id.strip_prefix("r-").unwrap_or(id);
        let mut hits: Vec<&Run> = if rest.is_empty() {
            vec![]
        } else {
            self.runs
                .iter()
                .filter(|r| r.id.starts_with(rest))
                .collect()
        };
        if hits.len() > 1 {
            let live: Vec<&Run> = hits.iter().copied().filter(|r| !r.is_closed()).collect();
            if live.len() == 1 {
                hits = live;
            }
        }
        match hits.as_slice() {
            [] => Err(format!("no run {id} (see `mimir runs`)")),
            [r] => Ok(r),
            many => {
                let list: Vec<String> = many
                    .iter()
                    .map(|r| format!("{} ({})", r.short_id(), &r.id[..r.id.len().min(8)]))
                    .collect();
                Err(format!(
                    "run id {id} is ambiguous: {}; use more of the id",
                    list.join(", ")
                ))
            }
        }
    }
    /// Find a pane by id (read-only).
    pub fn find_pane(&self, pane_id: &str) -> Option<&Pane> {
        self.sessions
            .iter()
            .flat_map(|s| s.panes.iter())
            .find(|p| p.id == pane_id)
    }
    /// Find (session, pane) by pane id.
    pub fn find_pane_mut(&mut self, pane_id: &str) -> Option<(&mut Session, usize)> {
        for s in self.sessions.iter_mut() {
            if let Some(i) = s.panes.iter().position(|p| p.id == pane_id) {
                return Some((s, i));
            }
        }
        None
    }
}

/// Turn a task title into a branch/dir-safe slug.
pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    let out: String = out.chars().take(40).collect();
    if out.is_empty() {
        "task".into()
    } else {
        out.trim_end_matches('-').to_string()
    }
}

/// Words dropped by [`keyword_slug`]: filler that says nothing about the task.
const STOPWORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "in",
    "on",
    "at",
    "to",
    "of",
    "for",
    "from",
    "with",
    "by",
    "and",
    "or",
    "but",
    "so",
    "if",
    "then",
    "when",
    "that",
    "this",
    "these",
    "those",
    "it",
    "its",
    "is",
    "are",
    "was",
    "be",
    "been",
    "i",
    "me",
    "my",
    "we",
    "our",
    "you",
    "your",
    "can",
    "could",
    "should",
    "would",
    "will",
    "do",
    "does",
    "did",
    "not",
    "no",
    "just",
    "please",
    "make",
    "sure",
    "sometimes",
    "also",
    "there",
    "here",
    "some",
    "any",
    "all",
    "what",
    "which",
    "how",
    "why",
    "into",
    "as",
    "up",
    "out",
    "let",
    "lets",
    "want",
    "need",
    "like",
    "get",
    "have",
    "has",
    "very",
    "really",
];

/// A short branch/dir-safe name from free text: the first three non-filler words, at most 30
/// chars. `"In the TUI you can start new sessions"` → `"tui-start-new"`.
pub fn keyword_slug(s: &str) -> String {
    let words: Vec<String> = slugify_words(s)
        .into_iter()
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .take(3)
        .collect();
    let mut out = String::new();
    for w in words {
        let extra = if out.is_empty() { w.len() } else { w.len() + 1 };
        if !out.is_empty() && out.len() + extra > 30 {
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(&w);
    }
    let out: String = out.chars().take(30).collect();
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        slugify(s)
    } else {
        out.to_string()
    }
}

/// Lowercase ASCII alphanumeric words of `s`.
fn slugify_words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_run_resolves_ids() {
        let mut st = AppState::default();
        for id in ["abcd1111", "abcd2222", "9313ffff"] {
            st.runs.push(Run::new(id.into(), "p".into(), "x".into()));
        }
        assert_eq!(st.find_run("abcd1111").unwrap().id, "abcd1111");
        assert_eq!(st.find_run("r-9313").unwrap().id, "9313ffff");
        assert_eq!(st.find_run("9313f").unwrap().id, "9313ffff");
        assert_eq!(st.find_run("r-9313ff").unwrap().id, "9313ffff");
        let e = st.find_run("r-zzzz").unwrap_err();
        assert!(e.contains("no run r-zzzz"), "{e}");
        let e = st.find_run("r-").unwrap_err();
        assert!(e.contains("no run"), "{e}");
        let e = st.find_run("abcd").unwrap_err();
        assert!(e.contains("ambiguous") && e.contains("r-abcd"), "{e}");
        assert_eq!(st.find_run("abcd2").unwrap().id, "abcd2222");
        // A landed run that is still open keeps the id ambiguous; an archived or ended one
        // doesn't make the id of a live one ambiguous.
        st.runs[0].stage = crate::factory::Stage::Done;
        assert!(st.find_run("r-abcd").is_err());
        st.runs[0].archived = true;
        assert_eq!(st.find_run("r-abcd").unwrap().id, "abcd2222");
        st.runs[0].archived = false;
        st.runs[0].stage = crate::factory::Stage::Failed;
        assert_eq!(st.find_run("r-abcd").unwrap().id, "abcd2222");
    }

    #[test]
    fn slug() {
        assert_eq!(slugify("Fix the Login bug!!"), "fix-the-login-bug");
        assert_eq!(slugify("  "), "task");
    }

    #[test]
    fn keyword() {
        assert_eq!(
            keyword_slug("In the TUI you can start new sessions or new requests"),
            "tui-start-new"
        );
        assert_eq!(
            keyword_slug("Sometimes the target is not remote, I just..."),
            "target-remote"
        );
        assert_eq!(keyword_slug("  "), "task");
        assert_eq!(keyword_slug("the and or"), "the-and-or");
        assert!(
            keyword_slug("supercalifragilisticexpialidocious antidisestablishmentarianism").len()
                <= 30
        );
    }

    #[test]
    fn pane_without_tokens_loads() {
        let json = r#"{"id":"p1","kind":"Shell","cwd":"/tmp","title":"t","status":"Idle"}"#;
        let p: Pane = serde_json::from_str(json).unwrap();
        assert!(p.tokens.is_empty());
        assert_eq!(p.token_totals(), crate::usage::TokenTotals::default());
    }

    #[test]
    fn session_sums_pane_tokens() {
        let json = r#"{"id":"p1","kind":"Shell","cwd":"/tmp","title":"t","status":"Idle"}"#;
        let mut p: Pane = serde_json::from_str(json).unwrap();
        let t = crate::usage::TokenTotals {
            input: 1,
            output: 2,
            turns: 1,
            ..Default::default()
        };
        p.tokens.insert("a".into(), t.clone());
        p.tokens.insert("b".into(), t);
        let sess = Session {
            id: "s".into(),
            project_id: "pr".into(),
            title: "s".into(),
            worktree: None,
            panes: vec![p.clone(), p],
            created_at: 0,
            archived: false,
            run_id: None,
            hub: None,
        };
        let tot = sess.token_totals();
        assert_eq!((tot.input, tot.output, tot.turns), (4, 8, 4));
    }

    #[test]
    fn old_session_loads_and_normal_sessions_have_no_hub_key() {
        let json = r#"{"id":"s","project_id":"p","title":"t","worktree":null,"panes":[],
            "created_at":1,"archived":false}"#;
        let mut s: Session = serde_json::from_str(json).unwrap();
        assert!(s.hub.is_none() && s.run_id.is_none());
        assert!(!serde_json::to_string(&s).unwrap().contains("hub"));
        s.hub = Some(Hub::new("o".into()));
        let back: Session = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        // Every hub field but the pane id may be missing.
        let h: Hub = serde_json::from_str(r#"{"orchestrator_pane":"o"}"#).unwrap();
        assert_eq!(h, Hub::new("o".into()));
    }

    #[test]
    fn hub_tokens_count_everything_once() {
        let tok = |output: u64| crate::usage::TokenTotals {
            output,
            turns: 1,
            ..Default::default()
        };
        let pane = |id: &str, output: u64| {
            let mut p: Pane = serde_json::from_str(
                r#"{"id":"x","kind":"Shell","cwd":"/tmp","title":"t","status":"Idle"}"#,
            )
            .unwrap();
            p.id = id.into();
            p.tokens.insert("t".into(), tok(output));
            p
        };
        let mut s: Session = serde_json::from_str(
            r#"{"id":"s","project_id":"p","title":"t","worktree":null,"panes":[],
            "created_at":1,"archived":false}"#,
        )
        .unwrap();
        s.panes = vec![pane("o", 1), pane("c", 10)];
        assert_eq!(s.hub_tokens(), s.token_totals());
        let mut h = Hub::new("o".into());
        let child = |id: &str, closed_at, tokens| crate::hub::HubChild {
            id: id.into(),
            pane_id: id.into(),
            closed_at,
            tokens,
            ..Default::default()
        };
        // An open child counts through its pane, a closed one through its snapshot.
        h.children = vec![child("c", None, tok(5)), child("d", Some(1), tok(100))];
        h.subagents = vec![crate::hub::Subagent {
            id: "a".into(),
            pane_id: "o".into(),
            tokens: tok(1_000),
            ..Default::default()
        }];
        h.retired_tokens = tok(10_000);
        s.hub = Some(h);
        assert_eq!(s.hub_tokens().output, 11_111);
        assert_eq!(s.token_totals().output, 11);
        s.sample_hub_tokens(5);
        s.sample_hub_tokens(500);
        assert_eq!(s.hub.as_ref().unwrap().token_history.len(), 1);
        let st = AppState {
            sessions: vec![s],
            ..Default::default()
        };
        assert_eq!(st.hub_for_pane("o").unwrap().1, HubRole::Orchestrator);
        assert_eq!(st.hub_for_pane("c").unwrap().1, HubRole::Child);
        assert!(st.hub_for_pane("d").is_none());
    }

    #[test]
    fn usage_without_history_loads() {
        let json = r#"{"agent":"claude","plan":null,"windows":[],"fetched_at":0,"error":null}"#;
        let u: crate::usage::AgentUsage = serde_json::from_str(json).unwrap();
        assert!(u.history.is_empty());
    }

    #[test]
    fn ui_without_new_defaults_loads() {
        let json =
            r#"{"selected_session":null,"selected_pane":{},"collapsed":[],"show_archived":false}"#;
        let ui: UiState = serde_json::from_str(json).unwrap();
        assert!(ui.new_defaults.is_empty());
        assert!(ui.recent.is_empty());
        let d: NewDefaults = serde_json::from_str(r#"{"kind":"Builder"}"#).unwrap();
        assert_eq!(d.kind, NewKind::Builder);
        assert!(d.worktree);
        assert!(!d.skip_review);
        assert_eq!(d.approve_findings, None);
    }

    #[test]
    fn ui_recent_round_trips() {
        let ui = UiState {
            recent: vec![RecentRef::Run("r1".into()), RecentRef::Session("s1".into())],
            ..Default::default()
        };
        let back: UiState = serde_json::from_str(&serde_json::to_string(&ui).unwrap()).unwrap();
        assert_eq!(back, ui);
    }
}
