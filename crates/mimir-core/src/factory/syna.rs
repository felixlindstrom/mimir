//! Minimal serde types for the syna daemon's wire format (see syna's `docs/protocol.md`
//! and `docs/json-output.md`), and the mapping of a syna result to mimir findings.
//!
//! Only the fields mimir needs; every field has a default and unknown keys are ignored,
//! as syna's compatibility rules require. mimir does not depend on the syna crates.

use super::{ReportFinding, Severity};
use serde::{Deserialize, Serialize};

/// A syna review (one per mimir run).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct SynaReview {
    pub id: String,
    /// Oldest first.
    pub iterations: Vec<SynaIteration>,
    pub archived: bool,
    pub client_ref: Option<String>,
}

impl SynaReview {
    pub fn last_iteration(&self) -> Option<&SynaIteration> {
        self.iterations.last()
    }
    pub fn iteration(&self, n: u32) -> Option<&SynaIteration> {
        self.iterations.iter().find(|i| i.n == n)
    }
}

/// One review iteration (one per mimir review round).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct SynaIteration {
    /// 1-based.
    pub n: u32,
    /// `queued`, `running`, `done`, `failed`, `cancelled`.
    pub status: String,
    /// Set when `failed`.
    pub error: Option<String>,
    pub result: Option<SynaResult>,
}

impl SynaIteration {
    /// Done, failed or cancelled.
    pub fn is_finished(&self) -> bool {
        matches!(self.status.as_str(), "done" | "failed" | "cancelled")
    }
}

/// A finished iteration's result.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct SynaResult {
    /// `APPROVE`, `APPROVE_WITH_COMMENTS`, `DISPUTED`, `REQUEST_CHANGES`.
    pub verdict: String,
    pub counts: SynaCounts,
    pub findings: Vec<SynaFinding>,
}

/// syna's `counts`; only `blocking` is used: the non-withdrawn critical/major findings
/// of any status. `None` when syna omitted it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct SynaCounts {
    pub blocking: Option<u32>,
}

impl SynaResult {
    /// syna approved: verdict `APPROVE` or `APPROVE_WITH_COMMENTS`, or no blocking findings.
    pub fn approved(&self) -> bool {
        matches!(self.verdict.as_str(), "APPROVE" | "APPROVE_WITH_COMMENTS")
            || self.counts.blocking == Some(0)
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct SynaFinding {
    /// `A1`, `B2`, `C1` … (unique within one iteration).
    pub id: String,
    /// `agreed`, `contested`, `advisory`, `withdrawn`.
    pub status: String,
    /// `critical`, `major`, `minor`, `nit`.
    pub severity: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub title: String,
    pub body: String,
}

/// mimir findings for a syna result, following syna's verdict: withdrawn findings are
/// skipped. When syna approved (see `SynaResult::approved`) nothing blocks, so every
/// finding is a nit and the run goes to the gate. Otherwise (`REQUEST_CHANGES`,
/// `DISPUTED`, unknown verdicts) critical/major findings of any status block, which is
/// syna's own definition of blocking, and everything else is a nit. Workers are left
/// unset, so the engine routes each finding by file (falling back to worker-1).
pub fn to_report_findings(r: &SynaResult) -> Vec<ReportFinding> {
    let approved = r.approved();
    r.findings
        .iter()
        .filter(|f| f.status != "withdrawn")
        .map(|f| {
            let severity = match f.severity.as_str() {
                "critical" | "major" if !approved => Severity::Blocking,
                _ => Severity::Nit,
            };
            let mut text = format!("{} {}", f.id, f.title.trim());
            match f.status.as_str() {
                "contested" => text.push_str(" (contested)"),
                "advisory" => text.push_str(" (advisory)"),
                _ => {}
            }
            let body = f.body.trim();
            if !body.is_empty() {
                text.push_str("\n\n");
                text.push_str(body);
            }
            ReportFinding {
                severity,
                worker: None,
                file: f.file.clone().filter(|s| !s.trim().is_empty()),
                line: f.line,
                text,
                level: Some(f.severity.trim().to_ascii_lowercase()).filter(|l| !l.is_empty()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example from syna's docs/json-output.md.
    const EXAMPLE: &str = r#"{
      "schema_version": 1,
      "review_id": "r-9f8e7d6c",
      "iteration": 1,
      "verdict": "REQUEST_CHANGES",
      "counts": {"agreed": 1, "contested": 1, "advisory": 1, "blocking": 1},
      "summaries": {"Claude-A": "Adds a cache; one off-by-one."},
      "findings": [
        {
          "id": "A1", "reviewer": "Claude-A", "status": "agreed", "severity": "major",
          "file": "src/cache.rs", "line": 42, "title": "Off-by-one in eviction",
          "body": "The loop keeps one entry too many.",
          "debate": [
            {"round": 1, "reviewer": "Claude-B", "stance": "agree", "comment": "Confirmed.", "severity": null}
          ],
          "previous_id": null
        },
        {
          "id": "B1", "reviewer": "Claude-B", "status": "contested", "severity": "minor",
          "file": "src/cache.rs", "line": 10, "title": "Lock held across await",
          "body": "...", "debate": [], "previous_id": null
        },
        {
          "id": "C1", "reviewer": "Claude-C", "status": "advisory", "severity": "minor",
          "file": null, "line": null, "title": "Reuse the LRU helper",
          "body": "", "debate": [], "previous_id": null
        }
      ],
      "previous": [],
      "scope": {"kind": "branch", "base_ref": "main", "pr": null},
      "reviewers": [],
      "debate_rounds": 2
    }"#;

    #[test]
    fn parses_the_documented_example() {
        let r: SynaResult = serde_json::from_str(EXAMPLE).unwrap();
        assert_eq!(r.verdict, "REQUEST_CHANGES");
        assert_eq!(r.counts.blocking, Some(1));
        let f = to_report_findings(&r);
        assert_eq!(f.len(), 3);
        assert_eq!(f[0].severity, Severity::Blocking);
        assert_eq!(f[0].file.as_deref(), Some("src/cache.rs"));
        assert_eq!(f[0].line, Some(42));
        assert_eq!(f[0].worker, None);
        assert_eq!(
            f[0].text,
            "A1 Off-by-one in eviction\n\nThe loop keeps one entry too many."
        );
        assert_eq!(f[1].severity, Severity::Nit);
        assert_eq!(f[1].text, "B1 Lock held across await (contested)\n\n...");
        assert_eq!(f[2].text, "C1 Reuse the LRU helper (advisory)");
        assert_eq!(f[2].file, None);
        assert_eq!(f[0].level.as_deref(), Some("major"));
        assert_eq!(f[1].level.as_deref(), Some("minor"));
        assert_eq!(f[2].level.as_deref(), Some("minor"));
    }

    #[test]
    fn severities_and_withdrawn() {
        let finding = |id: &str, status: &str, severity: &str| SynaFinding {
            id: id.into(),
            status: status.into(),
            severity: severity.into(),
            title: "t".into(),
            ..Default::default()
        };
        let r = SynaResult {
            verdict: "DISPUTED".into(),
            findings: vec![
                finding("A1", "agreed", "critical"),
                finding("A2", "withdrawn", "critical"),
                finding("A3", "contested", "major"),
                finding("B1", "agreed", "minor"),
                finding("B2", "agreed", "nit"),
                finding("B3", "agreed", "weird"),
                finding("C1", "contested", "minor"),
                finding("C2", "advisory", "minor"),
            ],
            ..Default::default()
        };
        let f = to_report_findings(&r);
        let sev: Vec<_> = f.iter().map(|f| (f.text.as_str(), f.severity)).collect();
        assert_eq!(
            sev,
            vec![
                ("A1 t", Severity::Blocking),
                ("A3 t (contested)", Severity::Blocking),
                ("B1 t", Severity::Nit),
                ("B2 t", Severity::Nit),
                ("B3 t", Severity::Nit),
                ("C1 t (contested)", Severity::Nit),
                ("C2 t (advisory)", Severity::Nit),
            ]
        );
    }

    fn result(verdict: &str, blocking: Option<u32>) -> SynaResult {
        let finding = |id: &str, status: &str, severity: &str| SynaFinding {
            id: id.into(),
            status: status.into(),
            severity: severity.into(),
            title: "t".into(),
            ..Default::default()
        };
        SynaResult {
            verdict: verdict.into(),
            counts: SynaCounts { blocking },
            findings: vec![
                finding("A1", "agreed", "minor"),
                finding("A2", "agreed", "major"),
            ],
        }
    }

    fn severities(r: &SynaResult) -> Vec<Severity> {
        to_report_findings(r).iter().map(|f| f.severity).collect()
    }

    #[test]
    fn approved_verdicts_never_block() {
        for v in ["APPROVE_WITH_COMMENTS", "APPROVE"] {
            assert_eq!(
                severities(&result(v, None)),
                vec![Severity::Nit, Severity::Nit],
                "{v}"
            );
        }
    }

    #[test]
    fn zero_blocking_count_never_blocks() {
        assert_eq!(
            severities(&result("REQUEST_CHANGES", Some(0))),
            vec![Severity::Nit, Severity::Nit]
        );
    }

    #[test]
    fn unknown_verdict_uses_the_per_finding_rule() {
        assert_eq!(
            severities(&result("", None)),
            vec![Severity::Nit, Severity::Blocking]
        );
    }

    #[test]
    fn counts_are_optional() {
        let r: SynaResult = serde_json::from_str(r#"{"verdict":"DISPUTED"}"#).unwrap();
        assert_eq!(r.counts.blocking, None);
        assert!(!r.approved());
    }

    #[test]
    fn review_ignores_unknown_keys() {
        let j = r#"{"id":"r-1","project_id":"p-1","title":"x","new_key":{"a":1},
            "hidden":true,"origin":"mimir","client_ref":"run-1",
            "iterations":[{"n":1,"status":"running","started_at":5,"result":null},
                          {"n":2,"status":"failed","error":"boom","extra":true}]}"#;
        let r: SynaReview = serde_json::from_str(j).unwrap();
        assert_eq!(r.id, "r-1");
        assert_eq!(r.client_ref.as_deref(), Some("run-1"));
        assert!(!r.iterations[0].is_finished());
        let last = r.last_iteration().unwrap();
        assert!(last.is_finished());
        assert_eq!(last.error.as_deref(), Some("boom"));
        assert_eq!(r.iteration(1).unwrap().status, "running");
        for s in ["done", "cancelled"] {
            let i = SynaIteration {
                status: s.into(),
                ..Default::default()
            };
            assert!(i.is_finished());
        }
    }
}
