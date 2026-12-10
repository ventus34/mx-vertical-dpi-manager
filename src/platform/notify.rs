//! Non-blocking desktop notifications and subtle platform audio feedback.

use std::thread;

/// Fire-and-forget desktop notification and subtle audio cue for user-initiated or button DPI changes.
pub fn notify_dpi_change(device_name: &str, dpi: u16) {
    let title = device_name.to_string();
    let body = format!("DPI: {dpi}");

    let _ = thread::Builder::new()
        .name("mxdpi-notify".into())
        .spawn(move || {
            send_platform_notification(&title, &body);
        });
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
