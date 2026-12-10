//! Non-blocking desktop notifications and subtle platform audio feedback.

use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

struct NotifyQueue {
    pending: Mutex<Option<(String, String)>>,
    cv: Condvar,
}

fn notify_queue() -> &'static Arc<NotifyQueue> {
    static QUEUE: OnceLock<Arc<NotifyQueue>> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let q = Arc::new(NotifyQueue {
            pending: Mutex::new(None),
            cv: Condvar::new(),
        });
        let worker_q = Arc::clone(&q);
        let _ = thread::Builder::new()
            .name("mxdpi-notify".into())
            .spawn(move || {
                loop {
                    let item = {
                        let mut guard = worker_q.pending.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.is_none() {
                            guard = worker_q.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        guard.take()
                    };
                    if let Some((title, body)) = item {
                        send_platform_notification(&title, &body);
                    }
                }
            });
        q
    })
}

/// Fire-and-forget desktop notification and subtle audio cue for user-initiated or button DPI changes.
/// Coalesces rapid consecutive updates on a single dedicated background worker thread.
pub fn notify_dpi_change(device_name: &str, dpi: u16) {
    let q = notify_queue();
    let mut guard = q.pending.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((device_name.to_string(), format!("DPI: {dpi}")));
    q.cv.notify_one();
}

#[cfg(target_os = "macos")]
fn send_platform_notification(title: &str, body: &str) {
    use std::process::{Command, Stdio};

    fn escape_applescript(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }

    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        escape_applescript(body),
        escape_applescript(title)
    );
    let _ = Command::new("osascript")
        .args(["-e", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let _ = Command::new("afplay")
        .arg("/System/Library/Sounds/Tink.aiff")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(target_os = "linux")]
fn send_platform_notification(title: &str, body: &str) {
    use std::process::{Command, Stdio};

    if notify_rust::Notification::new()
        .summary(title)
        .body(body)
        .timeout(notify_rust::Timeout::Milliseconds(2000))
        .show()
        .is_err()
    {
        let _ = Command::new("notify-send")
            .args([title, body])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let _ = Command::new("canberra-gtk-play")
        .args(["-i", "bell"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(target_os = "windows")]
fn send_platform_notification(title: &str, body: &str) {
    let _ = notify_rust::Notification::new()
        .summary(title)
        .body(body)
        .show();

    unsafe {
        // MB_ICONASTERISK (0x00000040)
        windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(0x0000_0040);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn send_platform_notification(_title: &str, _body: &str) {}
