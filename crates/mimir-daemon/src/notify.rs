//! Desktop notifications (best effort; errors ignored).

pub fn desktop(summary: String, body: String) {
    let show = move || {
        let _ = notify_rust::Notification::new()
            .appname("mimir")
            .summary(&summary)
            .body(&body)
            .show();
    };
    // Also callable from plain threads (e.g. the PTY waiter), outside the tokio runtime.
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn_blocking(show);
        }
        Err(_) => {
            std::thread::spawn(show);
        }
    }
}
