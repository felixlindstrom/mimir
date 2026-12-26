//! Client for the syna daemon, used when a run's reviewer is syna.
//!
//! syna speaks newline-delimited JSON over a Unix socket (see syna's `docs/protocol.md`
//! and `docs/mimir.md`). One syna review per mimir run (`client_ref` = run id, `origin` =
//! "mimir"), one iteration per mimir review round: the first round submits, later rounds
//! `rereview`. [`run_round`] does one round end to end (connect, starting the syna daemon
//! if needed; submit/rereview or reattach; wait for the iteration) and reports through a
//! callback, so it can be tested against a fake syna server without the mimir daemon.
//! The wire types and the finding mapping live in `mimir_core::factory::syna`.

use mimir_core::factory::ReportFinding;
use mimir_core::factory::syna::{SynaIteration, SynaReview, to_report_findings};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};

/// The syna protocol version this client understands.
pub const SCHEMA_VERSION: u64 = 1;
/// `origin` of mimir's reviews.
pub const ORIGIN: &str = "mimir";

/// syna's socket: `SYNA_SOCKET`, else `$XDG_RUNTIME_DIR/syna.sock`, else
/// `/tmp/syna-<uid>.sock`.
pub fn socket_path(
    syna_socket: Option<OsString>,
    xdg_runtime: Option<OsString>,
    uid: u32,
) -> PathBuf {
    if let Some(s) = syna_socket.filter(|s| !s.is_empty()) {
        return PathBuf::from(s);
    }
    if let Some(d) = xdg_runtime.filter(|s| !s.is_empty()) {
        return PathBuf::from(d).join("syna.sock");
    }
    PathBuf::from(format!("/tmp/syna-{uid}.sock"))
}

/// [`socket_path`] from this process's environment.
pub fn default_socket() -> PathBuf {
    socket_path(
        std::env::var_os("SYNA_SOCKET"),
        std::env::var_os("XDG_RUNTIME_DIR"),
        unsafe { libc::getuid() },
    )
}

// ---- Requests ----

pub fn hello_req() -> Value {
    json!({"type": "hello", "client": "mimir", "subscribe": true})
}

pub fn submit_req(
    base: &str,
    workdir: &str,
    client_ref: &str,
    debate_rounds: u8,
    instructions: &str,
) -> Value {
    json!({
        "type": "submit",
        "target": {"kind": "unpushed", "base": base, "workdir": workdir},
        "hidden": true,
        "origin": ORIGIN,
        "client_ref": client_ref,
        "debate_rounds": debate_rounds,
        "instructions": instructions,
    })
}

pub fn rereview_req(review_id: &str, instructions: &str) -> Value {
    json!({"type": "rereview", "review_id": review_id, "instructions": instructions})
}

pub fn get_review_req(review_id: &str) -> Value {
    json!({"type": "get_review", "review_id": review_id})
}

pub fn find_review_req(client_ref: &str) -> Value {
    json!({"type": "find_review", "client_ref": client_ref, "origin": ORIGIN})
}

pub fn cancel_req(review_id: &str) -> Value {
    json!({"type": "cancel", "review_id": review_id})
}

pub fn archive_req(review_id: &str) -> Value {
    json!({"type": "archive", "review_id": review_id})
}

// ---- Connection ----

/// A push from the daemon (subscribers get these besides responses).
#[derive(Debug)]
enum Push {
    State(Vec<SynaReview>),
    Progress {
        review_id: String,
        iteration: u32,
        line: String,
    },
}

#[derive(Debug)]
enum Incoming {
    Response {
        id: Option<u64>,
        result: Result<Value, String>,
    },
    Push(Push),
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct WireState {
    reviews: Vec<SynaReview>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Wire {
    #[serde(rename = "type")]
    kind: String,
    id: Option<u64>,
    ok: bool,
    data: Option<Value>,
    error: Option<String>,
    state: Option<WireState>,
    review_id: String,
    iteration: u32,
    line: String,
}

/// Parse one line from syna; None for messages mimir does not use (chat output, …) or
/// lines it cannot read.
fn parse_incoming(line: &str) -> Option<Incoming> {
    let w: Wire = serde_json::from_str(line.trim()).ok()?;
    match w.kind.as_str() {
        "response" => Some(Incoming::Response {
            id: w.id,
            result: if w.ok {
                Ok(w.data.unwrap_or(Value::Null))
            } else {
                Err(w.error.unwrap_or_else(|| "request failed".into()))
            },
        }),
        "state" => Some(Incoming::Push(Push::State(w.state?.reviews))),
        "progress" => Some(Incoming::Push(Push::Progress {
            review_id: w.review_id,
            iteration: w.iteration,
            line: w.line,
        })),
        _ => None,
    }
}

/// syna answered a request with `ok: false` (as opposed to a transport error or timeout).
#[derive(Debug)]
pub struct Refused {
    pub kind: String,
    pub error: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "syna {}: {}", self.kind, self.error)
    }
}

impl std::error::Error for Refused {}

/// syna says the review does not exist (`get_review`: "unknown review …", `find_review`:
/// "no review with client_ref …"). Any other error means syna may still have it.
fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Refused>().is_some_and(|r| {
        r.error.starts_with("unknown review") || r.error.starts_with("no review with client_ref")
    })
}

/// A subscribed connection to the syna daemon.
pub struct Conn {
    writer: OwnedWriteHalf,
    rx: UnboundedReceiver<Incoming>,
    reader: JoinHandle<()>,
    next_id: u64,
    /// Pushes that arrived while waiting for a response.
    pushes: VecDeque<Push>,
    request_timeout: Duration,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Conn {
    /// Connect and say hello (subscribed); fails unless syna speaks schema version 1.
    pub async fn connect(socket: &Path, request_timeout: Duration) -> anyhow::Result<Conn> {
        let stream = UnixStream::connect(socket).await?;
        let (r, writer) = stream.into_split();
        let (tx, rx) = unbounded_channel();
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if let Some(m) = parse_incoming(&l)
                    && tx.send(m).is_err()
                {
                    break;
                }
            }
        });
        let mut c = Conn {
            writer,
            rx,
            reader,
            next_id: 1,
            pushes: VecDeque::new(),
            request_timeout,
        };
        let hello = c.request(hello_req()).await?;
        let v = hello.get("schema_version").and_then(Value::as_u64);
        if v != Some(SCHEMA_VERSION) {
            anyhow::bail!(
                "syna speaks schema version {}, mimir needs {SCHEMA_VERSION}",
                v.map(|v| v.to_string()).unwrap_or_else(|| "?".into())
            );
        }
        Ok(c)
    }

    /// Send a request and wait for its response's `data` (an error for `ok: false`).
    pub async fn request(&mut self, mut req: Value) -> anyhow::Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        req["id"] = json!(id);
        let kind = req["type"].as_str().unwrap_or("request").to_string();
        let mut line = serde_json::to_vec(&req)?;
        line.push(b'\n');
        self.writer.write_all(&line).await?;
        self.writer.flush().await?;
        let wait = async {
            loop {
                match self.rx.recv().await {
                    None => anyhow::bail!("syna closed the connection"),
                    Some(Incoming::Response {
                        id: Some(i),
                        result,
                    }) if i == id => {
                        return result.map_err(|e| {
                            anyhow::Error::new(Refused {
                                kind: kind.clone(),
                                error: e,
                            })
                        });
                    }
                    Some(Incoming::Response { .. }) => {}
                    Some(Incoming::Push(p)) => self.pushes.push_back(p),
                }
            }
        };
        match timeout(self.request_timeout, wait).await {
            Ok(r) => r,
            Err(_) => anyhow::bail!("syna did not answer {kind} in time"),
        }
    }

    /// The next push (an error once the connection is closed).
    async fn next_push(&mut self) -> anyhow::Result<Push> {
        if let Some(p) = self.pushes.pop_front() {
            return Ok(p);
        }
        loop {
            match self.rx.recv().await {
                None => anyhow::bail!("syna closed the connection"),
                Some(Incoming::Push(p)) => return Ok(p),
                Some(Incoming::Response { .. }) => {}
            }
        }
    }

    /// Take the buffered pushes and return the latest progress line of `review_id`'s
    /// iteration `n` among them.
    fn buffered_progress(&mut self, review_id: &str, n: u32) -> Option<String> {
        self.pushes
            .drain(..)
            .filter_map(|p| match p {
                Push::Progress {
                    review_id: r,
                    iteration,
                    line,
                } if r == review_id && iteration == n && !line.trim().is_empty() => Some(line),
                _ => None,
            })
            .next_back() // dropping the drain removes the rest too
    }

    async fn review(&mut self, req: Value) -> anyhow::Result<SynaReview> {
        Ok(serde_json::from_value(self.request(req).await?)?)
    }

    async fn get_review(&mut self, review_id: &str) -> anyhow::Result<SynaReview> {
        let data = self.request(get_review_req(review_id)).await?;
        Ok(serde_json::from_value(
            data.get("review").cloned().unwrap_or(Value::Null),
        )?)
    }
}

/// How long to wait for what.
#[derive(Clone, Debug)]
pub struct Timing {
    /// `get_review` poll while waiting (safety net besides the state pushes).
    pub poll: Duration,
    /// At most one progress line per this interval (the latest wins).
    pub progress_every: Duration,
    /// Keep reconnecting this long after the connection dropped mid-wait.
    pub reconnect_for: Duration,
    /// Upper bound for one request.
    pub request_timeout: Duration,
    /// Connect attempts after starting the syna daemon, and the pause between them.
    pub start_attempts: u32,
    pub start_backoff: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            poll: Duration::from_secs(15),
            progress_every: Duration::from_secs(1),
            reconnect_for: Duration::from_secs(120),
            request_timeout: Duration::from_secs(60),
            start_attempts: 8,
            start_backoff: Duration::from_millis(250),
        }
    }
}

/// Where syna is and how to start it.
#[derive(Clone, Debug)]
pub struct SynaCfg {
    pub socket: PathBuf,
    /// Command to start the syna daemon (run with `start`) when the socket is not
    /// answering. None: never start it.
    pub start_cmd: Option<String>,
    pub timing: Timing,
}

/// Connect; if that fails, start the syna daemon once and retry a few times.
pub async fn connect_or_start(cfg: &SynaCfg) -> anyhow::Result<Conn> {
    let t = &cfg.timing;
    let first = match Conn::connect(&cfg.socket, t.request_timeout).await {
        Ok(c) => return Ok(c),
        Err(e) => e,
    };
    let Some(cmd) = cfg.start_cmd.as_deref().filter(|c| !c.trim().is_empty()) else {
        return Err(first);
    };
    let mut words = cmd.split_whitespace();
    let prog = words.next().unwrap_or("syna-daemon");
    let started = tokio::process::Command::new(prog)
        .args(words)
        .arg("start")
        .stdin(std::process::Stdio::null())
        .output();
    match timeout(Duration::from_secs(30), started).await {
        Ok(Ok(o)) if o.status.success() => {}
        Ok(Ok(o)) => anyhow::bail!(
            "{first:#}; `{cmd} start` failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Ok(Err(e)) => anyhow::bail!("{first:#}; could not run `{cmd} start`: {e}"),
        Err(_) => anyhow::bail!("{first:#}; `{cmd} start` did not return"),
    }
    let mut last = first;
    for _ in 0..t.start_attempts.max(1) {
        match Conn::connect(&cfg.socket, t.request_timeout).await {
            Ok(c) => return Ok(c),
            Err(e) => last = e,
        }
        sleep(t.start_backoff).await;
    }
    Err(last)
}

/// Fire-and-forget request (cancel, archive): connect without starting syna.
pub async fn oneshot(cfg: &SynaCfg, req: Value) -> anyhow::Result<()> {
    let mut c = Conn::connect(&cfg.socket, cfg.timing.request_timeout).await?;
    c.request(req).await?;
    Ok(())
}

// ---- One review round ----

/// One mimir review round for syna.
#[derive(Clone, Debug, Default)]
pub struct RoundReq {
    /// The mimir run id.
    pub client_ref: String,
    pub base: String,
    pub workdir: String,
    pub debate_rounds: u8,
    pub instructions: String,
    /// The run's syna review, if known.
    pub review_id: Option<String>,
    /// Reattach after a mimir restart: keep waiting for the iteration in flight instead
    /// of starting a new one (only submit/rereview when nothing is in flight).
    pub attach: bool,
    /// Attach: the iteration that reviews this round, if it was recorded.
    pub iteration: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RoundEvent {
    /// The round is iteration `iteration` of review `review_id`.
    Submitted {
        review_id: String,
        iteration: u32,
    },
    Progress(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Done {
        verdict: String,
        findings: Vec<ReportFinding>,
    },
    Failed(String),
}

fn active(i: &SynaIteration) -> bool {
    matches!(i.status.as_str(), "queued" | "running")
}

/// The outcome of a finished iteration (None while it runs).
fn finished(i: &SynaIteration) -> Option<Outcome> {
    match i.status.as_str() {
        "done" => Some(match &i.result {
            Some(r) => Outcome::Done {
                verdict: r.verdict.clone(),
                findings: to_report_findings(r),
            },
            None => Outcome::Failed("syna finished without a result".into()),
        }),
        "failed" => Some(Outcome::Failed(
            i.error
                .clone()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| "the syna review failed".into()),
        )),
        "cancelled" => Some(Outcome::Failed("syna review was cancelled".into())),
        _ => None,
    }
}

/// Review one round with syna: connect (starting syna if needed), submit / rereview (or
/// reattach), report `Submitted`, stream progress, and return the iteration's outcome.
/// Never panics or hangs forever: failures come back as `Outcome::Failed`.
pub async fn run_round(
    cfg: &SynaCfg,
    req: &RoundReq,
    on: &mut (dyn FnMut(RoundEvent) + Send),
) -> Outcome {
    let mut conn = match connect_or_start(cfg).await {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(format!("syna unreachable: {e:#}")),
    };
    let (review_id, n) = match start(&mut conn, req).await {
        Ok(x) => x,
        Err(e) => return Outcome::Failed(format!("{e:#}")),
    };
    on(RoundEvent::Submitted {
        review_id: review_id.clone(),
        iteration: n,
    });
    watch(cfg, conn, &review_id, n, on).await
}

/// Find the run's review and the iteration to wait for, submitting or rereviewing when
/// needed.
async fn start(conn: &mut Conn, req: &RoundReq) -> anyhow::Result<(String, u32)> {
    let found = match &req.review_id {
        Some(id) => conn.get_review(id).await,
        None => conn.review(find_review_req(&req.client_ref)).await,
    };
    // Only a definite "no such review" may lead to a new submit: after a timeout or a
    // dropped connection syna may still have the review, and a second one would lose the
    // run's rereview history.
    let known = match found {
        Ok(r) => Some(r),
        Err(e) if is_not_found(&e) => None,
        Err(e) => return Err(e.context("looking up the run's syna review")),
    }
    .filter(|r| !r.archived && !r.id.is_empty());
    let Some(review) = known else {
        let r = conn
            .review(submit_req(
                &req.base,
                &req.workdir,
                &req.client_ref,
                req.debate_rounds,
                &req.instructions,
            ))
            .await?;
        let n = r
            .last_iteration()
            .map(|i| i.n)
            .ok_or_else(|| anyhow::anyhow!("syna submit returned a review without iterations"))?;
        return Ok((r.id, n));
    };
    if req.attach {
        if let Some(n) = req.iteration
            && review.iteration(n).is_some()
        {
            return Ok((review.id, n));
        }
        if let Some(last) = review.last_iteration().filter(|i| active(i)) {
            return Ok((review.id.clone(), last.n));
        }
    }
    if review.last_iteration().is_some_and(active) {
        // rereview fails while an iteration is queued or running.
        conn.request(cancel_req(&review.id)).await?;
    }
    let r = conn
        .review(rereview_req(&review.id, &req.instructions))
        .await?;
    let n = r
        .last_iteration()
        .map(|i| i.n)
        .ok_or_else(|| anyhow::anyhow!("syna rereview returned a review without iterations"))?;
    Ok((r.id, n))
}

/// Wait for iteration `n` of `review_id` to finish: state pushes plus a `get_review`
/// poll, reconnecting for a while when the connection drops.
async fn watch(
    cfg: &SynaCfg,
    mut conn: Conn,
    review_id: &str,
    n: u32,
    on: &mut (dyn FnMut(RoundEvent) + Send),
) -> Outcome {
    let t = &cfg.timing;
    let mut pending: Option<String> = None;
    let mut last_sent: Option<Instant> = None;
    let mut flush = |pending: &mut Option<String>, last_sent: &mut Option<Instant>| {
        if let Some(l) = pending.take() {
            on(RoundEvent::Progress(l));
            *last_sent = Some(Instant::now());
        }
    };
    // It may have finished already (reattach, or a quick failure).
    let mut check_now = true;
    let mut next_poll = Instant::now() + t.poll;
    loop {
        if check_now {
            check_now = false;
            next_poll = Instant::now() + t.poll;
            match conn.get_review(review_id).await {
                Ok(r) => {
                    if let Some(o) = r.iteration(n).and_then(finished) {
                        // Progress buffered while waiting for this answer: the latest line.
                        if let Some(l) = conn.buffered_progress(review_id, n) {
                            pending = Some(l);
                        }
                        flush(&mut pending, &mut last_sent);
                        return o;
                    }
                    if r.iteration(n).is_none() {
                        return Outcome::Failed(format!(
                            "syna review {review_id} has no iteration {n}"
                        ));
                    }
                }
                Err(e) => match reconnect(cfg, e).await {
                    Ok(c) => {
                        conn = c;
                        check_now = true;
                        continue;
                    }
                    Err(o) => return o,
                },
            }
        }
        let next_flush = last_sent.map(|t0| t0 + t.progress_every);
        tokio::select! {
            push = conn.next_push() => match push {
                Ok(Push::State(reviews)) => {
                    if let Some(o) = reviews
                        .iter()
                        .find(|r| r.id == review_id)
                        .and_then(|r| r.iteration(n))
                        .and_then(finished)
                    {
                        flush(&mut pending, &mut last_sent);
                        return o;
                    }
                }
                Ok(Push::Progress { review_id: rid, iteration, line }) => {
                    if rid == review_id && iteration == n && !line.trim().is_empty() {
                        pending = Some(line);
                        if next_flush.is_none_or(|at| Instant::now() >= at) {
                            flush(&mut pending, &mut last_sent);
                        }
                    }
                }
                Err(e) => match reconnect(cfg, e).await {
                    Ok(c) => {
                        conn = c;
                        check_now = true;
                    }
                    Err(o) => return o,
                },
            },
            _ = sleep_until(next_flush.unwrap_or_else(Instant::now)), if pending.is_some() => {
                flush(&mut pending, &mut last_sent);
            }
            _ = sleep_until(next_poll) => check_now = true,
        }
    }
}

/// Reconnect after the connection dropped (syna restarts resume reviews), for at most
/// `reconnect_for`. Does not start syna: a restarting syna comes back by itself.
async fn reconnect(cfg: &SynaCfg, why: anyhow::Error) -> Result<Conn, Outcome> {
    let t = &cfg.timing;
    let deadline = Instant::now() + t.reconnect_for;
    let mut backoff = Duration::from_millis(200);
    let mut last = why;
    loop {
        if Instant::now() >= deadline {
            return Err(Outcome::Failed(format!("syna unreachable: {last:#}")));
        }
        sleep(backoff.min(deadline.saturating_duration_since(Instant::now()))).await;
        match Conn::connect(&cfg.socket, t.request_timeout).await {
            Ok(c) => return Ok(c),
            Err(e) => last = e,
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mimir_core::factory::Severity;
    use std::sync::{Arc, Mutex};
    use tokio::net::UnixListener;

    #[test]
    fn socket_path_order() {
        let s = |v: &str| Some(OsString::from(v));
        assert_eq!(
            socket_path(s("/x/syna.sock"), s("/run/user/1"), 7),
            PathBuf::from("/x/syna.sock")
        );
        assert_eq!(
            socket_path(None, s("/run/user/1"), 7),
            PathBuf::from("/run/user/1/syna.sock")
        );
        assert_eq!(
            socket_path(s(""), None, 7),
            PathBuf::from("/tmp/syna-7.sock")
        );
    }

    #[test]
    fn request_json() {
        let v = submit_req("main", "/wt", "run1", 1, "do it");
        assert_eq!(
            v,
            json!({"type":"submit","target":{"kind":"unpushed","base":"main","workdir":"/wt"},
                   "hidden":true,"origin":"mimir","client_ref":"run1","debate_rounds":1,
                   "instructions":"do it"})
        );
        assert_eq!(
            rereview_req("r-1", "Round 2."),
            json!({"type":"rereview","review_id":"r-1","instructions":"Round 2."})
        );
        assert_eq!(
            find_review_req("run1"),
            json!({"type":"find_review","client_ref":"run1","origin":"mimir"})
        );
        assert_eq!(hello_req()["subscribe"], json!(true));
        assert_eq!(cancel_req("r-1")["type"], "cancel");
        assert_eq!(archive_req("r-1")["type"], "archive");
        assert_eq!(get_review_req("r-1")["review_id"], "r-1");
    }

    #[test]
    fn parses_pushes_and_responses() {
        let r = parse_incoming(r#"{"type":"response","id":3,"ok":false,"error":"nope"}"#);
        assert!(
            matches!(r, Some(Incoming::Response { id: Some(3), result: Err(e) }) if e == "nope")
        );
        let p = parse_incoming(
            r#"{"type":"progress","review_id":"r-1","iteration":2,"line":"[A] Read x","new":1}"#,
        );
        assert!(matches!(
            p,
            Some(Incoming::Push(Push::Progress { iteration: 2, .. }))
        ));
        let s = parse_incoming(
            r#"{"type":"state","state":{"schema_version":1,"projects":[],"reviews":[{"id":"r-1","iterations":[]}]}}"#,
        );
        assert!(matches!(s, Some(Incoming::Push(Push::State(v))) if v.len() == 1));
        assert!(parse_incoming(r#"{"type":"chat_output","review_id":"r","data":"x"}"#).is_none());
        assert!(parse_incoming("garbage").is_none());
    }

    // ---- fake syna server ----

    /// Scripted behavior of the fake syna.
    #[derive(Clone, Copy, PartialEq)]
    enum Script {
        /// The iteration finishes `done` with one blocking and one withdrawn finding.
        Done,
        /// The iteration fails.
        Fail,
        /// `get_review` fails with an error other than "unknown review".
        GetError,
        /// `get_review` never answers.
        GetHangs,
    }

    fn temp_socket(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mimir-syna-{tag}-{}", mimir_core::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("syna.sock")
    }

    fn review_json(id: &str, iterations: &[(u32, &str, Option<Value>, Option<&str>)]) -> Value {
        json!({
            "id": id, "project_id": "p-1", "title": "unpushed work", "archived": false,
            "hidden": true, "origin": "mimir", "client_ref": "run1", "unknown_key": [1, 2],
            "iterations": iterations.iter().map(|(n, status, result, error)| json!({
                "n": n, "status": status, "result": result, "error": error,
                "instructions": null, "started_at": 1, "finished_at": null
            })).collect::<Vec<_>>()
        })
    }

    fn result_json() -> Value {
        json!({
            "schema_version": 1, "review_id": "r-1", "iteration": 1,
            "verdict": "REQUEST_CHANGES", "counts": {"blocking": 1},
            "findings": [
                {"id": "A1", "reviewer": "Claude-A", "status": "agreed", "severity": "major",
                 "file": "src/a.rs", "line": 4, "title": "Bug", "body": "Fix it.",
                 "debate": [], "previous_id": null},
                {"id": "B1", "reviewer": "Claude-B", "status": "withdrawn", "severity": "critical",
                 "file": null, "line": null, "title": "Nope", "body": "", "debate": [],
                 "previous_id": null}
            ]
        })
    }

    /// A fake syna daemon: answers hello/find_review/submit/get_review/rereview/cancel,
    /// pushes progress lines and then a state with the finished iteration. Records the
    /// request types it saw.
    async fn fake_syna(socket: PathBuf, script: Script, seen: Arc<Mutex<Vec<Value>>>) {
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            // Iterations of the one review, shared across connections.
            let iters: Arc<Mutex<Vec<(u32, String)>>> = Arc::new(Mutex::new(vec![]));
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen.clone();
                let iters = iters.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut lines = BufReader::new(r).lines();
                    let send = |v: Value| {
                        let mut s = v.to_string();
                        s.push('\n');
                        s
                    };
                    let review = |iters: &[(u32, String)]| {
                        let its: Vec<(u32, &str, Option<Value>, Option<&str>)> = iters
                            .iter()
                            .map(|(n, st)| {
                                let res = (st == "done").then(result_json);
                                let err = (st == "failed").then_some("claude kept failing");
                                (*n, st.as_str(), res, err)
                            })
                            .collect();
                        review_json("r-1", &its)
                    };
                    while let Ok(Some(l)) = lines.next_line().await {
                        let req: Value = serde_json::from_str(&l).unwrap();
                        seen.lock().unwrap().push(req.clone());
                        let id = req["id"].clone();
                        let ok = |data: Value| {
                            send(json!({"type":"response","id":id,"ok":true,"data":data}))
                        };
                        let out = match req["type"].as_str().unwrap() {
                            "hello" => ok(json!({"schema_version": 1, "daemon_version": "0"})),
                            "find_review" => {
                                let its = iters.lock().unwrap().clone();
                                if its.is_empty() {
                                    send(
                                        json!({"type":"response","id":id,"ok":false,"error":"no review with client_ref run1"}),
                                    )
                                } else {
                                    ok(review(&its))
                                }
                            }
                            "submit" | "rereview" => {
                                let its = {
                                    let mut its = iters.lock().unwrap();
                                    let n = its.len() as u32 + 1;
                                    its.push((n, "running".into()));
                                    its.clone()
                                };
                                let n = its.len() as u32;
                                let resp = ok(review(&its));
                                w.write_all(resp.as_bytes()).await.unwrap();
                                // Then progress and the finished state.
                                for i in 0..3 {
                                    let p = send(
                                        json!({"type":"progress","review_id":"r-1","iteration":n,"line":format!("[Claude-A] step {i}")}),
                                    );
                                    w.write_all(p.as_bytes()).await.unwrap();
                                }
                                let other = send(
                                    json!({"type":"progress","review_id":"r-9","iteration":n,"line":"other review"}),
                                );
                                w.write_all(other.as_bytes()).await.unwrap();
                                let its = {
                                    let mut its = iters.lock().unwrap();
                                    its.last_mut().unwrap().1 = match script {
                                        Script::Fail => "failed".into(),
                                        _ => "done".into(),
                                    };
                                    its.clone()
                                };
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                send(
                                    json!({"type":"state","state":{"schema_version":1,"projects":[],"reviews":[review(&its)]}}),
                                )
                            }
                            "get_review" if script == Script::GetError => send(
                                json!({"type":"response","id":id,"ok":false,"error":"state is busy"}),
                            ),
                            "get_review" if script == Script::GetHangs => continue,
                            "get_review" if req["review_id"] != "r-1" => send(json!({
                                "type":"response","id":id,"ok":false,
                                "error":format!("unknown review {}", req["review_id"].as_str().unwrap_or(""))
                            })),
                            "get_review" => {
                                let its = iters.lock().unwrap().clone();
                                ok(json!({"review": review(&its), "log": []}))
                            }
                            "cancel" => {
                                if let Some(l) = iters.lock().unwrap().last_mut() {
                                    l.1 = "cancelled".into();
                                }
                                ok(json!({}))
                            }
                            _ => send(
                                json!({"type":"response","id":id,"ok":false,"error":"unknown type"}),
                            ),
                        };
                        if w.write_all(out.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
    }

    fn cfg(socket: PathBuf) -> SynaCfg {
        SynaCfg {
            socket,
            start_cmd: None,
            timing: Timing {
                poll: Duration::from_millis(200),
                progress_every: Duration::ZERO,
                reconnect_for: Duration::from_millis(300),
                request_timeout: Duration::from_secs(5),
                start_attempts: 1,
                start_backoff: Duration::from_millis(10),
            },
        }
    }

    fn round_req() -> RoundReq {
        RoundReq {
            client_ref: "run1".into(),
            base: "main".into(),
            workdir: "/wt".into(),
            debate_rounds: 1,
            instructions: "Request: x".into(),
            ..Default::default()
        }
    }

    async fn run(cfg: &SynaCfg, req: &RoundReq) -> (Outcome, Vec<RoundEvent>) {
        let mut evs = vec![];
        let o = run_round(cfg, req, &mut |e| evs.push(e)).await;
        (o, evs)
    }

    #[tokio::test]
    async fn submit_then_rereview_against_a_fake_syna() {
        let sock = temp_socket("ok");
        let seen = Arc::new(Mutex::new(vec![]));
        fake_syna(sock.clone(), Script::Done, seen.clone()).await;
        let c = cfg(sock);
        let (o, evs) = run(&c, &round_req()).await;
        let Outcome::Done { verdict, findings } = o else {
            panic!("{o:?}")
        };
        assert_eq!(verdict, "REQUEST_CHANGES");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Blocking);
        assert_eq!(findings[0].file.as_deref(), Some("src/a.rs"));
        assert_eq!(findings[0].text, "A1 Bug\n\nFix it.");
        assert_eq!(
            evs[0],
            RoundEvent::Submitted {
                review_id: "r-1".into(),
                iteration: 1
            }
        );
        let progress: Vec<&str> = evs[1..]
            .iter()
            .filter_map(|e| match e {
                RoundEvent::Progress(l) => Some(l.as_str()),
                _ => None,
            })
            .collect();
        assert!(!progress.is_empty(), "{evs:?}");
        assert!(
            progress.iter().all(|l| l.starts_with("[Claude-A] step")),
            "{evs:?}"
        );
        assert_eq!(progress.last(), Some(&"[Claude-A] step 2"));
        {
            let seen = seen.lock().unwrap();
            let types: Vec<&str> = seen.iter().map(|v| v["type"].as_str().unwrap()).collect();
            assert_eq!(&types[..3], &["hello", "find_review", "submit"]);
            let submit = &seen[2];
            assert_eq!(submit["client_ref"], "run1");
            assert_eq!(submit["hidden"], true);
            assert_eq!(submit["target"]["workdir"], "/wt");
        }
        // Round 2: the known review is reviewed again.
        let mut req = round_req();
        req.review_id = Some("r-1".into());
        req.instructions = "Round 2.".into();
        let (o, evs) = run(&c, &req).await;
        assert!(matches!(o, Outcome::Done { .. }));
        assert_eq!(
            evs[0],
            RoundEvent::Submitted {
                review_id: "r-1".into(),
                iteration: 2
            }
        );
        {
            let seen = seen.lock().unwrap();
            let rr = seen.iter().find(|v| v["type"] == "rereview").unwrap();
            assert_eq!(rr["instructions"], "Round 2.");
            assert!(!seen.iter().any(|v| v["type"] == "cancel"));
        }
        // Reattaching to a finished, recorded iteration returns its result without
        // submitting again.
        let mut req = round_req();
        req.review_id = Some("r-1".into());
        req.attach = true;
        req.iteration = Some(2);
        let before = seen_count(&seen, "rereview");
        let (o, evs) = run(&c, &req).await;
        assert!(matches!(o, Outcome::Done { .. }));
        assert_eq!(evs.len(), 1);
        assert_eq!(seen_count(&seen, "rereview"), before);
        assert_eq!(seen_count(&seen, "submit"), 1);
    }

    fn seen_count(seen: &Arc<Mutex<Vec<Value>>>, kind: &str) -> usize {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == kind)
            .count()
    }

    #[tokio::test]
    async fn lookup_errors_never_submit_a_second_review() {
        for script in [Script::GetError, Script::GetHangs] {
            let sock = temp_socket("lookup");
            let seen = Arc::new(Mutex::new(vec![]));
            fake_syna(sock.clone(), script, seen.clone()).await;
            let mut c = cfg(sock);
            c.timing.request_timeout = Duration::from_millis(200);
            let mut req = round_req();
            req.review_id = Some("r-1".into());
            req.attach = true;
            let (o, evs) = run(&c, &req).await;
            let Outcome::Failed(e) = o else {
                panic!("{o:?}")
            };
            assert!(e.contains("looking up the run's syna review"), "{e}");
            assert!(evs.is_empty());
            assert_eq!(seen_count(&seen, "submit"), 0);
            assert_eq!(seen_count(&seen, "rereview"), 0);
        }
        // "unknown review" does lead to a submit.
        let sock = temp_socket("unknown");
        let seen = Arc::new(Mutex::new(vec![]));
        fake_syna(sock.clone(), Script::Done, seen.clone()).await;
        let mut req = round_req();
        req.review_id = Some("r-gone".into());
        let (o, evs) = run(&cfg(sock), &req).await;
        assert!(matches!(o, Outcome::Done { .. }), "{o:?}");
        assert_eq!(
            evs[0],
            RoundEvent::Submitted {
                review_id: "r-1".into(),
                iteration: 1
            }
        );
        assert_eq!(seen_count(&seen, "submit"), 1);
    }

    #[tokio::test]
    async fn failed_iteration() {
        let sock = temp_socket("fail");
        let seen = Arc::new(Mutex::new(vec![]));
        fake_syna(sock.clone(), Script::Fail, seen).await;
        let (o, _) = run(&cfg(sock), &round_req()).await;
        assert_eq!(o, Outcome::Failed("claude kept failing".into()));
    }

    #[tokio::test]
    async fn connection_refused() {
        let sock = temp_socket("none");
        let mut c = cfg(sock);
        c.start_cmd = Some("/nonexistent/syna-daemon".into());
        let (o, evs) = run(&c, &round_req()).await;
        let Outcome::Failed(e) = o else { panic!() };
        assert!(e.starts_with("syna unreachable:"), "{e}");
        assert!(
            e.contains("could not run `/nonexistent/syna-daemon start`"),
            "{e}"
        );
        assert!(evs.is_empty());
    }
}
