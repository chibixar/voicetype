use crate::config::Config;
use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

pub fn copy_only(text: &str) {
    let _ = copy_wl(text, false);
    let _ = copy_wl(text, true);
}

pub fn inject_text(cfg: &Config, text: &str) -> &'static str {
    if cfg.paste_mode == "type" {
        if let Ok(status) = Command::new("ydotool")
            .env("YDOTOOL_SOCKET", &cfg.ydotool_socket)
            .args(["type", "--key-delay", "1", "--", text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            if status.success() {
                return "Typed";
            }
        }
    }

    // Set both Wayland clipboard and primary selection so Shift+Insert works in terminals & GUI apps
    copy_only(text);

    thread::sleep(Duration::from_millis(35));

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
