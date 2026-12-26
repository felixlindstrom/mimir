//! Plan usage providers: fetch each agent's rate-limit windows (Claude's 5-hour session
//! and weekly limits, as shown by Claude Code's `/usage`).
//!
//! Providers are blocking (they shell out to curl); the poller in `server` runs them on
//! the blocking pool.

use crate::model::now_secs;
use anyhow::{Context, Result, anyhow, bail};
use mimir_core::usage::{AgentUsage, UsageSample, UsageWindow, window_len_secs};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Something that can report an agent's plan usage.
pub trait UsageProvider: Send + Sync {
    fn agent(&self) -> &'static str;
    /// Fetch current usage. `fetched_at`/`error` are filled in by the caller.
    fn fetch(&self) -> Result<AgentUsage>;
}

/// All registered providers.
pub fn providers() -> Vec<Box<dyn UsageProvider>> {
    vec![Box::new(Claude)]
}

// ---- Claude ----

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

pub struct Claude;

struct ClaudeCreds {
    token: String,
    subscription: Option<String>,
    tier: Option<String>,
}

fn claude_credentials_path() -> Option<PathBuf> {
    let dir = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => directories::BaseDirs::new()?.home_dir().join(".claude"),
    };
    Some(dir.join(".credentials.json"))
}

/// Read the OAuth token Claude Code stored. Never writes or refreshes it.
fn read_claude_creds() -> Result<ClaudeCreds> {
    let not_logged_in = || anyhow!("not logged in to Claude Code");
    let path = claude_credentials_path().ok_or_else(not_logged_in)?;
    let text = std::fs::read_to_string(&path).map_err(|_| not_logged_in())?;
    let v: Value =
        serde_json::from_str(&text).map_err(|_| anyhow!("could not parse {}", path.display()))?;
    let o = v.get("claudeAiOauth").ok_or_else(not_logged_in)?;
    let token = o
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(not_logged_in)?
        .to_string();
    if let Some(exp_ms) = o.get("expiresAt").and_then(Value::as_u64)
        && exp_ms / 1000 <= now_secs()
    {
        bail!("Claude token expired; open claude to refresh it");
    }
    let s = |k: &str| {
        o.get(k)
            .and_then(Value::as_str)
            .filter(|x| !x.is_empty())
            .map(str::to_string)
    };
    Ok(ClaudeCreds {
        token,
        subscription: s("subscriptionType"),
        tier: s("rateLimitTier"),
    })
}

/// "default_claude_max_5x" -> "max 5x"; "default_claude_pro" -> "pro".
fn pretty_tier(tier: &str) -> String {
    let t = tier.strip_prefix("default_").unwrap_or(tier);
    let t = t.strip_prefix("claude_").unwrap_or(t);
    t.replace('_', " ")
}

fn plan_label(subscription: Option<&str>, tier: Option<&str>) -> Option<String> {
    let parts: Vec<String> = [subscription.map(str::to_string), tier.map(pretty_tier)]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// GET the usage endpoint with curl. Headers (with the token) go through stdin so the
/// token never appears in argv.
fn curl_usage(token: &str) -> Result<Value> {
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--fail-with-body",
            "--max-time",
            "15",
            "-H",
            "@-",
            CLAUDE_USAGE_URL,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run curl")?;
    {
        let mut stdin = child.stdin.take().context("curl stdin")?;
        let headers = format!(
            "Authorization: Bearer {token}\nanthropic-beta: oauth-2025-04-20\nContent-Type: application/json\nUser-Agent: mimir\n"
        );
        stdin
            .write_all(headers.as_bytes())
            .context("writing to curl")?;
    }
    let out = child.wait_with_output().context("waiting for curl")?;
    if !out.status.success() {
        // curl's stderr ("curl: (22) The requested URL returned error: 401") holds no token.
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        let line: String = line.chars().take(160).collect();
        let code = out
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        bail!(
            "usage request failed (curl exit {code}){}",
            if line.is_empty() {
                String::new()
            } else {
                format!(": {line}")
            }
        );
    }
    serde_json::from_slice(&out.stdout).map_err(|_| anyhow!("usage response was not JSON"))
}

impl UsageProvider for Claude {
    fn agent(&self) -> &'static str {
        "claude"
    }
    fn fetch(&self) -> Result<AgentUsage> {
        let creds = read_claude_creds()?;
        let v = curl_usage(&creds.token)?;
        Ok(AgentUsage {
            agent: self.agent().into(),
            plan: plan_label(creds.subscription.as_deref(), creds.tier.as_deref()),
            windows: parse_usage(&v),
            fetched_at: 0,
            error: None,
            history: Default::default(),
        })
    }
}

/// Map the `/api/oauth/usage` payload to windows. Tolerates missing/null fields.
pub fn parse_usage(v: &Value) -> Vec<UsageWindow> {
    const MAP: [(&str, &str, &str); 4] = [
        ("five_hour", "session", "Current session"),
        ("seven_day", "week", "Current week (all models)"),
        ("seven_day_opus", "week_opus", "Current week (Opus)"),
        ("seven_day_sonnet", "week_sonnet", "Current week (Sonnet)"),
    ];
    MAP.iter()
        .filter_map(|(field, key, label)| {
            let o = v.get(field).filter(|o| o.is_object())?;
            let percent = o
                .get("utilization")
                .and_then(|u| {
                    u.as_f64()
                        .or_else(|| u.as_str().and_then(|s| s.parse().ok()))
                })
                .unwrap_or(0.0)
                .clamp(0.0, 100.0);
            let resets_at = o
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339);
            Some(UsageWindow {
                key: (*key).into(),
                label: (*label).into(),
                percent,
                resets_at,
            })
        })
        .collect()
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's days_from_civil).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)` into unix seconds (fraction dropped).
/// Returns None for malformed input or times before the epoch.
pub fn parse_rfc3339(s: &str) -> Option<u64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let p = s.get(r)?;
        p.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| p.parse().ok())?
    };
    if b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d, h, mi, se) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    let offset = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        c @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let (oh, om) = (num(i + 1..i + 3)?, num(i + 4..i + 6)?);
            if oh > 23 || om > 59 {
                return None;
            }
            let o = oh * 3600 + om * 60;
            if *c == b'+' { o } else { -o }
        }
        _ => return None,
    };
    let t = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset;
    u64::try_from(t).ok()
}

/// Most samples kept per window (a week of 5-minute polls is ~2016).
pub const MAX_SAMPLES: usize = 2100;

/// History for a fresh fetch: the previous samples plus one per current window at `now`,
/// pruned to each window's current period (or its length when the reset is unknown) and
/// capped. Keys of windows that no longer exist are dropped.
pub fn merge_history(
    prev: Option<&BTreeMap<String, Vec<UsageSample>>>,
    windows: &[UsageWindow],
    now: u64,
) -> BTreeMap<String, Vec<UsageSample>> {
    let mut out = BTreeMap::new();
    for w in windows {
        let mut samples: Vec<UsageSample> = prev
            .and_then(|p| p.get(&w.key))
            .cloned()
            .unwrap_or_default();
        samples.push(UsageSample {
            at: now,
            percent: w.percent,
        });
        let len = window_len_secs(&w.key).unwrap_or(7 * 86_400);
        let start = match w.resets_at {
            Some(r) if window_len_secs(&w.key).is_some() => r.saturating_sub(len),
            _ => now.saturating_sub(len),
        };
        samples.retain(|s| s.at >= start);
        if samples.len() > MAX_SAMPLES {
            samples.drain(..samples.len() - MAX_SAMPLES);
        }
        out.insert(w.key.clone(), samples);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(
            parse_rfc3339("2025-09-04T14:00:00.123456+00:00"),
            Some(1_756_994_400)
        );
        assert_eq!(
            parse_rfc3339("2025-09-04T16:00:00+02:00"),
            Some(1_756_994_400)
        );
        assert_eq!(
            parse_rfc3339("2025-09-04T09:30:00-04:30"),
            Some(1_756_994_400)
        );
        assert_eq!(parse_rfc3339("2024-02-29T23:59:59Z"), Some(1_709_251_199));
        assert_eq!(parse_rfc3339("2025-09-04T14:00:00"), None);
        assert_eq!(parse_rfc3339("2025-13-04T14:00:00Z"), None);
        assert_eq!(parse_rfc3339("2025-09-04T14:00:00.Z"), None);
        assert_eq!(parse_rfc3339("garbage"), None);
        assert_eq!(parse_rfc3339("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn parses_sample_payload() {
        let v = json!({
            "five_hour": { "utilization": 37.0, "resets_at": "2025-09-04T14:00:00.000000+00:00" },
            "seven_day": { "utilization": 12, "resets_at": null },
            "seven_day_oauth_apps": null,
            "seven_day_opus": null,
            "seven_day_sonnet": { "resets_at": "2025-09-08T00:00:00Z" },
            "extra_usage": { "is_enabled": false }
        });
        let w = parse_usage(&v);
        assert_eq!(
            w,
            vec![
                UsageWindow {
                    key: "session".into(),
                    label: "Current session".into(),
                    percent: 37.0,
                    resets_at: Some(1_756_994_400)
                },
                UsageWindow {
                    key: "week".into(),
                    label: "Current week (all models)".into(),
                    percent: 12.0,
                    resets_at: None
                },
                UsageWindow {
                    key: "week_sonnet".into(),
                    label: "Current week (Sonnet)".into(),
                    percent: 0.0,
                    resets_at: Some(1_757_289_600)
                },
            ]
        );
        assert!(parse_usage(&json!({})).is_empty());
        assert!(parse_usage(&json!(null)).is_empty());
    }

    /// Hits the real endpoint with the local Claude Code login: `cargo test -- --ignored live_claude`.
    #[test]
    #[ignore]
    fn live_claude() {
        let u = Claude.fetch().expect("fetch");
        eprintln!("{u:?}");
        assert!(!u.windows.is_empty());
    }

    #[test]
    fn plan() {
        assert_eq!(pretty_tier("default_claude_max_5x"), "max 5x");
        assert_eq!(
            plan_label(Some("team"), Some("default_claude_max_5x")).as_deref(),
            Some("team · max 5x")
        );
        assert_eq!(plan_label(Some("pro"), None).as_deref(), Some("pro"));
        assert_eq!(plan_label(None, None), None);
    }

    fn w(key: &str, percent: f64, resets_at: Option<u64>) -> UsageWindow {
        UsageWindow {
            key: key.into(),
            label: key.into(),
            percent,
            resets_at,
        }
    }

    #[test]
    fn history_carries_over() {
        let h = merge_history(None, &[w("session", 1.0, Some(18_000))], 100);
        assert_eq!(
            h["session"],
            vec![UsageSample {
                at: 100,
                percent: 1.0
            }]
        );
        let mut prev = h;
        prev.insert(
            "gone".into(),
            vec![UsageSample {
                at: 100,
                percent: 1.0,
            }],
        );
        let h = merge_history(
            Some(&prev),
            &[w("session", 2.0, Some(18_000)), w("week", 3.0, None)],
            400,
        );
        assert_eq!(
            h["session"].iter().map(|s| s.at).collect::<Vec<_>>(),
            vec![100, 400]
        );
        assert_eq!(h["week"].len(), 1);
        assert!(!h.contains_key("gone"));
    }

    #[test]
    fn history_prunes_on_reset() {
        let prev = merge_history(None, &[w("session", 90.0, Some(18_000))], 17_000);
        // Window reset: new period [18_000, 36_000); the old sample is dropped.
        let h = merge_history(Some(&prev), &[w("session", 0.0, Some(36_000))], 18_100);
        assert_eq!(
            h["session"],
            vec![UsageSample {
                at: 18_100,
                percent: 0.0
            }]
        );
        // Unknown reset: keep the last window length (7d for unknown keys).
        let prev = merge_history(None, &[w("other", 1.0, None)], 0);
        let h = merge_history(Some(&prev), &[w("other", 1.0, None)], 7 * 86_400);
        assert_eq!(h["other"].len(), 2);
        let h = merge_history(Some(&prev), &[w("other", 1.0, None)], 7 * 86_400 + 1);
        assert_eq!(h["other"].len(), 1);
    }

    #[test]
    fn history_capped() {
        let mut prev = BTreeMap::new();
        prev.insert(
            "week".to_string(),
            (0..MAX_SAMPLES as u64 + 50)
                .map(|i| UsageSample {
                    at: 1000 + i,
                    percent: 0.0,
                })
                .collect(),
        );
        let h = merge_history(Some(&prev), &[w("week", 1.0, Some(7 * 86_400))], 5000);
        assert_eq!(h["week"].len(), MAX_SAMPLES);
        assert_eq!(h["week"].last().unwrap().at, 5000);
    }
}
