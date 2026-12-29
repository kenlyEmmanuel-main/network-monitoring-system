//! Shows desktop notifications without ever holding up or ending the caller.

use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A notification service that hangs must not leave `notify-send` around for ever.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Sends from another thread; failures are only logged. Join the handle only when the process
/// is about to exit.
pub fn send(title: String, body: String) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .spawn(move || {
            if let Err(e) = show(&title, &body) {
                eprintln!("Notification not shown: {e}");
            }
        })
        .map_err(|e| eprintln!("Notification not shown: {e}"))
        .ok()
}

fn show(title: &str, body: &str) -> picket_core::Result<()> {
    let mut child = Command::new("notify-send")
        .args(["--app-name=Picket", "--icon=picket-window", title, body])
        .stdin(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
            result => {
                let _ = child.kill();
                child.wait()?;
                result?;
                return Err("notify-send took too long".into());
            }
        }
    };
    if !status.success() {
        return Err(format!("notify-send ended with {status}").into());
    }
    Ok(())
}
