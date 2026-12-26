//! Connection to the daemon: a writer half used by the event loop, and a reader thread
//! that decodes NDJSON `ServerMsg`s into the shared event channel.

use super::Event;
use crate::protocol::{ClientMsg, ServerMsg, decode, encode};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::Sender;

pub struct Conn {
    stream: UnixStream,
}

impl Conn {
    pub fn connect(tx: Sender<Event>) -> anyhow::Result<Conn> {
        let path = crate::config::Paths::socket();
        let stream = UnixStream::connect(&path)
            .map_err(|e| anyhow::anyhow!("cannot connect to daemon at {}: {e}", path.display()))?;
        let reader = stream.try_clone()?;
        std::thread::Builder::new()
            .name("mimir-conn".into())
            .spawn(move || {
                let mut r = BufReader::new(reader);
                let mut line = String::new();
                loop {
                    line.clear();
                    match r.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    let msg = match decode::<ServerMsg>(&line) {
                        Ok(m) => m,
                        Err(e) => ServerMsg::Error(format!("bad message from daemon: {e}")),
                    };
                    let ev = Event::Server(Box::new(msg));
                    if tx.send(ev).is_err() {
                        return;
                    }
                }
                let _ = tx.send(Event::Disconnected);
            })?;
        Ok(Conn { stream })
    }

    pub fn send(&mut self, msg: &ClientMsg) -> anyhow::Result<()> {
        self.stream.write_all(&encode(msg))?;
        Ok(())
    }

    pub fn flush(&mut self) -> anyhow::Result<()> {
        self.stream.flush()?;
        Ok(())
    }
}
