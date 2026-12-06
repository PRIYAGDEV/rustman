//! Desktop notifications for failed monitor runs.
//!
//! Linux uses `notify-rust` (D-Bus), macOS shells out to `osascript`, and other
//! platforms are a no-op so a monitor can never fail because of a notification.

/// Shows a desktop notification, ignoring any failure.
pub fn show(title: &str, body: &str) {
    #[cfg(target_os = "linux")]
    {
        let _ = notify_rust::Notification::new()
            .summary(title)
            .body(body)
            .show();
    }

    #[cfg(target_os = "macos")]
    {
        let script = applescript(title, body);
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .spawn();
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (title, body);
    }
}

/// Escapes a title and body for an AppleScript `display notification` call.
pub fn applescript(title: &str, body: &str) -> String {
    format!(
        "display notification \"{}\" with title \"{}\"",
        escape(body),
        escape(title)
    )
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applescript_escapes_quotes_and_backslashes() {
        let script = applescript("Run \"failed\"", "2 of 3 tests");
        assert_eq!(
            script,
            "display notification \"2 of 3 tests\" with title \"Run \\\"failed\\\"\""
        );

        let script = applescript("a\\b", "c");
        assert!(script.contains("a\\\\b"));
    }
}
