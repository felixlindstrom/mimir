//! Agent plan usage (rate-limit windows such as Claude's 5-hour session and weekly limits).
//!
//! Agent-neutral: the daemon fills these per agent (Claude today, others later) and
//! clients only render them.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One rate-limit window of an agent's plan.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageWindow {
    /// Stable id: "session", "week", "week_opus", "week_sonnet".
    pub key: String,
    /// Human label, e.g. "Current session", "Current week (all models)".
    pub label: String,
    /// Percent used, 0..=100.
    pub percent: f64,
    /// When the window resets (unix secs), if known.
    pub resets_at: Option<u64>,
}

/// Plan usage of one agent.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AgentUsage {
    /// Agent name, e.g. "claude".
    pub agent: String,
    /// Plan description, e.g. "team · max 5x".
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    /// Unix secs of the last successful fetch, 0 = never.
    pub fetched_at: u64,
    /// Last error; `windows` keep the last good values.
    pub error: Option<String>,
    /// Percent samples over time per window key (for trends and pace).
    #[serde(default)]
    pub history: BTreeMap<String, Vec<UsageSample>>,
}

impl AgentUsage {
    pub fn window(&self, key: &str) -> Option<&UsageWindow> {
        self.windows.iter().find(|w| w.key == key)
    }
}

/// One sample of a window's percent at a point in time.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct UsageSample {
    /// Unix secs.
    pub at: u64,
    pub percent: f64,
}

/// Token usage summed over an agent's transcript(s).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct TokenTotals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Assistant messages counted.
    pub turns: u64,
    /// Token totals per model id.
    #[serde(default)]
    pub models: BTreeMap<String, ModelTokens>,
}

/// Token usage of one model. Old state stored just the output tokens as a number.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(from = "ModelTokensRepr")]
pub struct ModelTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Assistant messages counted.
    pub turns: u64,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ModelTokensRepr {
    Output(u64),
    Full {
        #[serde(default)]
        input: u64,
        #[serde(default)]
        output: u64,
        #[serde(default)]
        cache_read: u64,
        #[serde(default)]
        cache_write: u64,
        #[serde(default)]
        turns: u64,
    },
}

impl From<ModelTokensRepr> for ModelTokens {
    fn from(r: ModelTokensRepr) -> Self {
        match r {
            ModelTokensRepr::Output(output) => ModelTokens {
                output,
                ..Default::default()
            },
            ModelTokensRepr::Full {
                input,
                output,
                cache_read,
                cache_write,
                turns,
            } => ModelTokens {
                input,
                output,
                cache_read,
                cache_write,
                turns,
            },
        }
    }
}

impl ModelTokens {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, o: &ModelTokens) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.turns += o.turns;
    }

    pub fn sub_saturating(&mut self, o: &ModelTokens) {
        self.input = self.input.saturating_sub(o.input);
        self.output = self.output.saturating_sub(o.output);
        self.cache_read = self.cache_read.saturating_sub(o.cache_read);
        self.cache_write = self.cache_write.saturating_sub(o.cache_write);
        self.turns = self.turns.saturating_sub(o.turns);
    }

    /// Share of prompt tokens served from cache, in percent.
    pub fn cache_hit_pct(&self) -> Option<f64> {
        let denom = self.input + self.cache_read + self.cache_write;
        (denom > 0).then_some(self.cache_read as f64 / denom as f64 * 100.0)
    }
}

impl TokenTotals {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, other: &TokenTotals) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.turns += other.turns;
        for (m, n) in &other.models {
            self.models.entry(m.clone()).or_default().add(n);
        }
    }

    /// Share of prompt tokens served from cache, in percent.
    pub fn cache_hit_pct(&self) -> Option<f64> {
        let denom = self.input + self.cache_read + self.cache_write;
        (denom > 0).then_some(self.cache_read as f64 / denom as f64 * 100.0)
    }
}

/// Token usage of every Claude session on this machine (not only mimir panes), from the
/// transcripts under `~/.claude/projects`. Filled by the daemon.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct TokenStats {
    /// Unix secs of the scan.
    pub computed_at: u64,
    /// One summary per window length, shortest first (7 and 14 days).
    pub windows: Vec<TokenWindow>,
}

/// Token usage over the last `days` days.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct TokenWindow {
    pub days: u32,
    /// All tokens, with the per-model split in `totals.models`.
    pub totals: TokenTotals,
    /// Biggest projects first (at most [`TOP_PROJECTS`]).
    pub projects: Vec<ProjectTokens>,
    /// Sessions started in the window (main transcripts, not subagents).
    pub sessions: u64,
    /// Sum of those sessions' first-turn context: the fixed overhead (system prompt, tools,
    /// CLAUDE.md, …) every turn re-reads.
    pub first_turn_sum: u64,
}

/// How many projects a [`TokenWindow`] keeps.
pub const TOP_PROJECTS: usize = 8;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ProjectTokens {
    pub name: String,
    pub tokens: ModelTokens,
}

impl TokenWindow {
    /// Average prompt size per turn (fresh input plus cache reads and writes).
    pub fn context_per_turn(&self) -> Option<u64> {
        let t = &self.totals;
        (t.turns > 0).then(|| (t.input + t.cache_read + t.cache_write) / t.turns)
    }

    /// Average first-turn context of the sessions started in the window.
    pub fn first_turn_avg(&self) -> Option<u64> {
        (self.sessions > 0).then(|| self.first_turn_sum / self.sessions)
    }
}

/// Length of a window by key: "session" = 5h, "week*" = 7d.
pub fn window_len_secs(key: &str) -> Option<u64> {
    if key == "session" {
        Some(5 * 3600)
    } else if key.starts_with("week") {
        Some(7 * 86_400)
    } else {
        None
    }
}

/// Burn rate of a window and where it lands.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Pace {
    /// Percent points per hour.
    pub per_hour: f64,
    /// When the limit is hit at this pace, if before the reset (unix secs).
    pub hits_limit_at: Option<u64>,
    /// Percent at the reset at this pace, when the limit is not hit first.
    pub projected_at_reset: Option<f64>,
}

/// Pace of `win` from the samples taken in its current period.
pub fn pace(win: &UsageWindow, samples: &[UsageSample], now: u64) -> Option<Pace> {
    let resets_at = win.resets_at?;
    let start = resets_at.saturating_sub(window_len_secs(&win.key)?);
    let mut cur = samples.iter().filter(|s| s.at >= start);
    let first = cur.next()?;
    let last = cur.next_back()?;
    if last.at < first.at + 600 {
        return None;
    }
    let hours = (last.at - first.at) as f64 / 3600.0;
    let per_hour = ((last.percent - first.percent) / hours).max(0.0);
    let current = win.percent;
    let remaining_h = resets_at.saturating_sub(now) as f64 / 3600.0;
    let at_reset = current + per_hour * remaining_h;
    if per_hour > 0.0 && at_reset >= 100.0 {
        let secs = ((100.0 - current).max(0.0) / per_hour * 3600.0) as u64;
        Some(Pace {
            per_hour,
            hits_limit_at: Some(now + secs),
            projected_at_reset: None,
        })
    } else {
        Some(Pace {
            per_hour,
            hits_limit_at: None,
            projected_at_reset: Some(at_reset.min(100.0)),
        })
    }
}

/// Compact token count: "950", "12.3k", "4.5M", "1.2B".
pub fn fmt_tokens(n: u64) -> String {
    let f = n as f64;
    if n >= 1_000_000_000 {
        format!("{:.1}B", f / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", f / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}k", f / 1e3)
    } else {
        n.to_string()
    }
}

/// Short relative time until `resets_at`: "in 2h 14m", "in 3d 4h", "in 45m", "now".
pub fn fmt_reset(resets_at: u64, now: u64) -> String {
    if resets_at <= now {
        return "now".into();
    }
    let secs = resets_at - now;
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    if d > 0 {
        format!("in {d}d {h}h")
    } else if h > 0 {
        format!("in {h}h {m}m")
    } else if m > 0 {
        format!("in {m}m")
    } else {
        "in <1m".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_reset_ranges() {
        assert_eq!(fmt_reset(100, 100), "now");
        assert_eq!(fmt_reset(50, 100), "now");
        assert_eq!(fmt_reset(130, 100), "in <1m");
        assert_eq!(fmt_reset(100 + 45 * 60 + 10, 100), "in 45m");
        assert_eq!(fmt_reset(2 * 3600 + 14 * 60, 0), "in 2h 14m");
        assert_eq!(fmt_reset(3 * 86_400 + 4 * 3600 + 59 * 60, 0), "in 3d 4h");
    }

    #[test]
    fn window_lookup() {
        let u = AgentUsage {
            agent: "claude".into(),
            plan: None,
            windows: vec![UsageWindow {
                key: "week".into(),
                label: "W".into(),
                percent: 3.0,
                resets_at: None,
            }],
            fetched_at: 0,
            error: None,
            history: Default::default(),
        };
        assert_eq!(u.window("week").map(|w| w.percent), Some(3.0));
        assert!(u.window("session").is_none());
    }

    fn win(key: &str, percent: f64, resets_at: u64) -> UsageWindow {
        UsageWindow {
            key: key.into(),
            label: key.into(),
            percent,
            resets_at: Some(resets_at),
        }
    }

    fn s(at: u64, percent: f64) -> UsageSample {
        UsageSample { at, percent }
    }

    #[test]
    fn pace_hits_before_reset() {
        // Session window: start 0, reset 18000. 10%/h, at 20% after 2h.
        let w = win("session", 20.0, 18_000);
        let p = pace(&w, &[s(0, 0.0), s(3600, 10.0), s(7200, 20.0)], 7200).unwrap();
        assert!((p.per_hour - 10.0).abs() < 1e-9);
        // 3h left -> 50% at reset: doesn't hit.
        assert_eq!(p.hits_limit_at, None);
        assert!((p.projected_at_reset.unwrap() - 50.0).abs() < 1e-9);

        let w = win("session", 60.0, 18_000);
        let p = pace(&w, &[s(0, 0.0), s(7200, 60.0)], 7200).unwrap();
        // 30%/h, 40 left -> 80 minutes.
        assert_eq!(p.hits_limit_at, Some(7200 + 4800));
        assert_eq!(p.projected_at_reset, None);
    }

    #[test]
    fn pace_flat_or_decreasing() {
        let w = win("session", 5.0, 18_000);
        let p = pace(&w, &[s(0, 10.0), s(3600, 5.0)], 3600).unwrap();
        assert_eq!(p.per_hour, 0.0);
        assert_eq!(p.hits_limit_at, None);
        assert_eq!(p.projected_at_reset, Some(5.0));
    }

    #[test]
    fn pace_needs_samples() {
        let w = win("session", 5.0, 18_000);
        assert!(pace(&w, &[], 100).is_none());
        assert!(pace(&w, &[s(0, 1.0)], 100).is_none());
        assert!(pace(&w, &[s(0, 1.0), s(599, 2.0)], 600).is_none());
        let no_reset = UsageWindow {
            resets_at: None,
            ..w.clone()
        };
        assert!(pace(&no_reset, &[s(0, 1.0), s(3600, 2.0)], 3600).is_none());
        let unknown = UsageWindow {
            key: "other".into(),
            ..w
        };
        assert!(pace(&unknown, &[s(0, 1.0), s(3600, 2.0)], 3600).is_none());
    }

    #[test]
    fn pace_ignores_previous_window() {
        // Window start = 20000 - 18000 = 2000; the 90% sample is from the previous period.
        let w = win("session", 10.0, 20_000);
        let p = pace(&w, &[s(0, 90.0), s(2000, 0.0), s(5600, 10.0)], 5600).unwrap();
        assert!((p.per_hour - 10.0).abs() < 1e-9);
        let p = pace(&w, &[s(0, 90.0), s(5600, 10.0)], 5600);
        assert!(p.is_none());
    }

    #[test]
    fn fmt_tokens_ranges() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(12_345), "12.3k");
        assert_eq!(fmt_tokens(4_500_000), "4.5M");
        assert_eq!(fmt_tokens(1_200_000_000), "1.2B");
    }

    #[test]
    fn token_totals_add_and_cache() {
        let mut a = TokenTotals {
            input: 10,
            output: 5,
            cache_read: 80,
            cache_write: 10,
            turns: 1,
            ..Default::default()
        };
        a.models.insert(
            "opus".into(),
            ModelTokens {
                input: 10,
                output: 5,
                cache_read: 80,
                cache_write: 10,
                turns: 1,
            },
        );
        let mut b = TokenTotals {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
            turns: 2,
            ..Default::default()
        };
        b.models.insert(
            "opus".into(),
            ModelTokens {
                input: 1,
                output: 1,
                turns: 1,
                ..Default::default()
            },
        );
        b.models.insert(
            "haiku".into(),
            ModelTokens {
                output: 1,
                turns: 1,
                ..Default::default()
            },
        );
        assert_eq!(a.cache_hit_pct(), Some(80.0));
        a.add(&b);
        assert_eq!(
            (a.input, a.output, a.cache_read, a.cache_write, a.turns),
            (11, 7, 83, 14, 3)
        );
        assert_eq!(a.total(), 115);
        let opus = &a.models["opus"];
        assert_eq!(
            (opus.input, opus.output, opus.turns, opus.total()),
            (11, 6, 2, 107)
        );
        assert_eq!(a.models["haiku"].output, 1);
        assert_eq!(a.models["haiku"].cache_hit_pct(), None);
        assert_eq!(a.models["opus"].cache_hit_pct(), Some(80.0 / 101.0 * 100.0));
        assert_eq!(TokenTotals::default().cache_hit_pct(), None);
    }

    #[test]
    fn model_tokens_deserialize_old_and_new() {
        let old: TokenTotals = serde_json::from_str(r#"{"input":1,"output":5,"cache_read":0,"cache_write":0,"turns":1,"models":{"claude-opus":5}}"#).unwrap();
        assert_eq!(
            old.models["claude-opus"],
            ModelTokens {
                output: 5,
                ..Default::default()
            }
        );
        let new: TokenTotals = serde_json::from_str(
            r#"{"input":0,"output":0,"cache_read":0,"cache_write":0,"turns":0,"models":{"claude-opus":{"input":2,"output":5,"cache_read":3,"cache_write":4,"turns":1}}}"#,
        )
        .unwrap();
        assert_eq!(
            new.models["claude-opus"],
            ModelTokens {
                input: 2,
                output: 5,
                cache_read: 3,
                cache_write: 4,
                turns: 1
            }
        );
        let back: TokenTotals =
            serde_json::from_str(&serde_json::to_string(&new).unwrap()).unwrap();
        assert_eq!(back, new);
    }
}
