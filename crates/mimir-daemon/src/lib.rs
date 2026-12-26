//! The daemon: owns PTYs and state.
//!
//! Layout:
//! - `server`: shared state, socket accept loop, protocol handlers.
//! - `pty`: spawning panes in PTYs, reader/writer/waiter threads.
//! - `store`: state.json load/save and config-project merging.
//! - `worktree`: git worktree naming and git commands.
//! - `naming`: short worktree/branch names for tasks.
//! - `notify`: desktop notifications.
//! - `factory`: build factory scheduler and effect executor.
//! - `hub`: hub sessions (children, message delivery, `mimir hub`).
//! - `subagents`: Claude's built-in subagents, shown read-only in hubs.
//! - `adopt`: take over a plain Claude Code session (`mimir adopt`).
//! - `syna`: client for the syna daemon (a run's reviewer when it is syna).

mod adopt;
pub mod agents;
mod factory;
pub mod hook;
mod hub;
mod naming;
mod notify;
mod pty;
mod server;
mod state_machine;
mod store;
mod subagents;
mod syna;
mod termquery;
mod token_stats;
mod usage;
mod worktree;

pub(crate) use mimir_core::{config, model, protocol};

use crate::config::Paths;
use std::path::PathBuf;
use std::time::Duration;

/// Log a line (stderr, which is redirected to the log file when not in the foreground).
macro_rules! dlog {
    ($($arg:tt)*) => {{
        eprintln!("[mimir {}] {}", crate::model::now_secs(), format!($($arg)*));
    }};
}
pub(crate) use dlog;

/// Data directory, overridable with `MIMIR_DATA_DIR` (used for tests).
pub(crate) fn data_dir() -> PathBuf {
    match std::env::var_os("MIMIR_DATA_DIR") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => Paths::data_dir(),
    }
}
pub(crate) fn state_file() -> PathBuf {
    data_dir().join("state.json")
}
pub(crate) fn worktrees_dir() -> PathBuf {
    data_dir().join("worktrees")
}
pub(crate) fn log_file() -> PathBuf {
    data_dir().join("daemon.log")
}

pub fn run(foreground: bool) -> anyhow::Result<()> {
    if !foreground {
        redirect_output_to_log();
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(server::serve())
}

/// Point stdout/stderr at the daemon log file (append).
fn redirect_output_to_log() {
    use std::os::unix::io::AsRawFd;
    let path = log_file();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let fd = f.as_raw_fd();
        unsafe {
            libc::dup2(fd, 1);
            libc::dup2(fd, 2);
        }
        // `f` drops here; fds 1 and 2 stay open as duplicates.
    }
}

fn socket_alive() -> bool {
    std::os::unix::net::UnixStream::connect(Paths::socket()).is_ok()
}

/// Start the daemon in the background if the socket isn't answering; wait until it is.
pub fn ensure_running() -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    if socket_alive() {
        return Ok(());
    }
    let mut cmd = Command::new(crate::config::Paths::mimir_exe());
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Fully detach: new session, then double-fork so the daemon is reparented to init
    // and never becomes a zombie of the client.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(std::io::Error::last_os_error()),
                0 => Ok(()),
                _ => libc::_exit(0),
            }
        });
    }
    let mut child = cmd.spawn()?;
    let _ = child.wait(); // reap the intermediate process

    for _ in 0..60 {
        if socket_alive() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!(
        "mimir daemon did not start (socket {}); see {}",
        Paths::socket().display(),
        log_file().display()
    )
}
