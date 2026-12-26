use crate::config::Config;
use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// Snapshots the current UTF-8 text clipboard (returns None if empty or non-text).
pub fn snapshot_clipboard() -> Option<String> {
    let out = Command::new("wl-paste")
        .args(["--no-newline", "--type", "text/plain;charset=utf-8"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Restores a previously snapshotted clipboard on a background thread after paste settles.
pub fn restore_clipboard_later(previous: String) {
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(180));
        let _ = copy_wl(&previous, false);
    });
}

pub fn copy_only(text: &str) {
    let _ = copy_wl(text, false);
    let _ = copy_wl(text, true);
}

/// Triggers typing or Shift+Insert into the currently focused window.
/// Assumes `copy_only(text)` was already called when `paste_mode == "paste"`.
pub fn trigger_paste(cfg: &Config, text: &str) -> &'static str {
    if cfg.paste_mode == "type" {
        let typed = Command::new("ydotool")
            .env("YDOTOOL_SOCKET", &cfg.ydotool_socket)
            .args(["type", "--key-delay", "1", "--", text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if typed {
            return "Typed";
        }
        // Never fall through to Shift+Insert here: in "type" mode the clipboard
        // still holds the user's previous contents, so pasting would inject stale
        // text. Fall back to putting the new transcript on the clipboard instead.
        copy_only(text);
        return "Copied";
    }

    // 42 = LeftShift, 110 = Insert
    if let Ok(status) = Command::new("ydotool")
        .env("YDOTOOL_SOCKET", &cfg.ydotool_socket)
        .args(["key", "42:1", "110:1", "110:0", "42:0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        if status.success() {
            return "Pasted";
        }
    }

    "Copied"
}

fn copy_wl(text: &str, primary: bool) -> std::io::Result<()> {
    let mut cmd = Command::new("wl-copy");
    if primary {
        cmd.arg("--primary");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let _ = child.wait();
    Ok(())
}
