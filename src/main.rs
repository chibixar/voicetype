mod audio;
mod config;
mod groq;
mod history;
mod inject;
mod ui;
mod window;

use anyhow::{Context, Result};
use audio::AudioRecorder;
use config::Config;
use groq::GroqClient;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use ui::{UiCommand, UiHandle};
use window::{WindowTarget, WindowTracker};

fn socket_path() -> PathBuf {
    Config::runtime_dir().join("voicetype.sock")
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mode = args.first().map(|s| s.as_str()).unwrap_or("toggle");

    let res = match mode {
        "daemon" => run_daemon(),
        "--cancel" | "cancel" => send_command("cancel"),
        "--copy" | "copy" => send_command("copy"),
        "--toggle" | "toggle" | "" => send_command("toggle"),
        "last" => cmd_last(),
        "history" => {
            let n = args
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(20);
            cmd_history(n)
        }
        "status" => query_status(),
        "--help" | "-h" => {
            println!("Usage: voicetype [toggle | --copy | --cancel | last | history [N] | status | daemon]");
            Ok(())
        }
        other => {
            eprintln!("Unknown argument: {other}");
            std::process::exit(2);
        }
    };

    if let Err(e) = res {
        eprintln!("[voicetype] {e:#}");
        std::process::exit(1);
    }
}

fn send_command(cmd: &str) -> Result<()> {
    let sock = socket_path();

    if let Ok(mut stream) = UnixStream::connect(&sock) {
        let _ = stream.write_all(format!("{cmd}\n").as_bytes());
        return Ok(());
    }

    // If canceling or copy-finishing when daemon isn't even running, nothing to do
    if cmd == "cancel" || cmd == "copy" {
        return Ok(());
    }

    // Auto-start daemon detached
    let exe = env::current_exe().context("Failed to locate voicetype binary")?;
    Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Failed to spawn voicetype daemon")?;

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(mut stream) = UnixStream::connect(&sock) {
            let _ = stream.write_all(format!("{cmd}\n").as_bytes());
            return Ok(());
        }
        thread::sleep(Duration::from_millis(12));
    }

    anyhow::bail!("Timed out waiting for voicetype daemon socket")
}

fn cmd_last() -> Result<()> {
    match history::last() {
        Some(text) => {
            inject::copy_only(&text);
            println!("{text}");
            Ok(())
        }
        None => {
            eprintln!("No dictation history yet");
            std::process::exit(1);
        }
    }
}

fn cmd_history(limit: usize) -> Result<()> {
    let entries = history::list(limit);
    if entries.is_empty() {
        println!("(empty)");
        return Ok(());
    }
    for (i, entry) in entries.iter().enumerate() {
        println!("{:>2}. {}", i + 1, entry);
    }
    Ok(())
}

fn query_status() -> Result<()> {
    let sock = socket_path();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        println!("stopped");
        return Ok(());
    };
    stream.write_all(b"status\n")?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line)?;
    println!("{}", line.trim());
    Ok(())
}

enum DaemonState {
    Idle,
    Listening {
        rec: AudioRecorder,
        target: WindowTarget,
    },
    Transcribing(Arc<AtomicBool>),
}

fn run_daemon() -> Result<()> {
    let sock = socket_path();
    // If another daemon is already listening on the socket, exit cleanly
    if UnixStream::connect(&sock).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(&sock);

    let audio_level = Arc::new(AtomicU32::new(0));
    let ui = Arc::new(UiHandle::spawn(Arc::clone(&audio_level))?);
    let win_tracker = Arc::new(WindowTracker::new());

    let initial_proxy = Config::load().map(|c| c.proxy).unwrap_or_default();
    let groq = Arc::new(Mutex::new(GroqClient::new(&initial_proxy)?));
    let state = Arc::new(Mutex::new(DaemonState::Idle));

    let listener = UnixListener::bind(&sock)
        .with_context(|| format!("Failed to bind socket {}", sock.display()))?;

    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream);
            if reader.read_line(&mut line).is_err() {
                continue;
            }
        }
        let cmd = line.trim();

        match cmd {
            "toggle" => handle_toggle(&state, &ui, &groq, &win_tracker, &audio_level, false),
            "copy" => handle_toggle(&state, &ui, &groq, &win_tracker, &audio_level, true),
            "cancel" => handle_cancel(&state, &ui),
            "status" => {
                let s = match &*state.lock().unwrap() {
                    DaemonState::Idle => "idle\n",
                    DaemonState::Listening { .. } => "listening\n",
                    DaemonState::Transcribing(_) => "transcribing\n",
                };
                let _ = stream.write_all(s.as_bytes());
            }
            _ => {}
        }
    }

    Ok(())
}

fn handle_toggle(
    state: &Arc<Mutex<DaemonState>>,
    ui: &Arc<UiHandle>,
    groq: &Arc<Mutex<GroqClient>>,
    win_tracker: &Arc<WindowTracker>,
    audio_level: &Arc<AtomicU32>,
    force_copy_only: bool,
) {
    let mut guard = state.lock().unwrap();
    match std::mem::replace(&mut *guard, DaemonState::Idle) {
        DaemonState::Idle => {
            if force_copy_only {
                return;
            }
            let cfg = match Config::load() {
                Ok(c) => c,
                Err(e) => {
                    ui.send(UiCommand::Error(e.to_string()));
                    return;
                }
            };
            if cfg.groq_api_key.is_empty() {
                ui.send(UiCommand::Error("Missing GROQ_API_KEY in config.env".into()));
                return;
            }
            let target = win_tracker.capture_active_window();
            match AudioRecorder::start(Arc::clone(audio_level)) {
                Ok(rec) => {
                    *guard = DaemonState::Listening { rec, target };
                    ui.send(UiCommand::Listening {
                        shortcut_hint: cfg.shortcut_hint,
                        copy_hint: cfg.copy_hint,
                        cancel_hint: cfg.cancel_hint,
                    });
                }
                Err(e) => {
                    ui.send(UiCommand::Error(e.to_string()));
                }
            }
        }
        DaemonState::Listening { rec, target } => {
            let target = if force_copy_only {
                WindowTarget::None
            } else {
                target
            };
            let canceled = Arc::new(AtomicBool::new(false));
            *guard = DaemonState::Transcribing(Arc::clone(&canceled));
            drop(guard);

            ui.send(UiCommand::Transcribing);

            let state_cl = Arc::clone(state);
            let ui_cl = Arc::clone(ui);
            let groq_cl = Arc::clone(groq);
            let tracker_cl = Arc::clone(win_tracker);

            thread::spawn(move || {
                let wav = rec.stop_to_wav();
                if canceled.load(Ordering::Relaxed) {
                    *state_cl.lock().unwrap() = DaemonState::Idle;
                    return;
                }
                if wav.is_empty() {
                    ui_cl.send(UiCommand::Hide);
                    *state_cl.lock().unwrap() = DaemonState::Idle;
                    return;
                }

                let cfg = match Config::load() {
                    Ok(c) => c,
                    Err(e) => {
                        if !canceled.load(Ordering::Relaxed) {
                            ui_cl.send(UiCommand::Error(e.to_string()));
                        }
                        *state_cl.lock().unwrap() = DaemonState::Idle;
                        return;
                    }
                };

                let result = (|| -> Result<String> {
                    let mut client = groq_cl.lock().unwrap();
                    client.ensure_proxy(&cfg.proxy)?;
                    let raw = client.transcribe(&cfg, wav)?;
                    if raw.is_empty() || canceled.load(Ordering::Relaxed) {
                        return Ok(String::new());
                    }
                    if cfg.ai_cleanup {
                        Ok(client.cleanup(&cfg, &raw))
                    } else {
                        Ok(raw)
                    }
                })();

                if !canceled.load(Ordering::Relaxed) {
                    match result {
                        Ok(text) if text.is_empty() => {
                            ui_cl.send(UiCommand::Hide);
                        }
                        Ok(text) => {
                            history::append(&text);
                            let is_copy_only = matches!(target, WindowTarget::None);
                            let prev_clipboard = if !is_copy_only
                                && cfg.preserve_clipboard
                                && cfg.paste_mode != "type"
                            {
                                inject::snapshot_clipboard()
                            } else {
                                None
                            };

                            // Always copy to clipboard FIRST so wl-copy's Wayland focus popup
                            // never steals focus away from the target window right before pasting.
                            if cfg.paste_mode != "type" {
                                inject::copy_only(&text);
                                thread::sleep(Duration::from_millis(30));
                            }
                            match target {
                                WindowTarget::None => {
                                    if cfg.paste_mode == "type" {
                                        inject::copy_only(&text);
                                    }
                                    ui_cl.send(UiCommand::Copied("Copied to clipboard".into()));
                                }
                                WindowTarget::Window(ref uuid) => {
                                    if tracker_cl.focus_window(uuid) {
                                        thread::sleep(Duration::from_millis(45));
                                        let status = inject::trigger_paste(&cfg, &text);
                                        if status == "Copied" {
                                            ui_cl.send(UiCommand::Copied(
                                                "Copied to clipboard".into(),
                                            ));
                                        } else {
                                            if let Some(prev) = prev_clipboard {
                                                inject::restore_clipboard_later(prev);
                                            }
                                            ui_cl.send(UiCommand::Done(status.to_string()));
                                        }
                                    } else {
                                        if cfg.paste_mode == "type" {
                                            inject::copy_only(&text);
                                        }
                                        ui_cl.send(UiCommand::Copied("Copied to clipboard".into()));
                                    }
                                }
                                WindowTarget::Unsupported => {
                                    let status = inject::trigger_paste(&cfg, &text);
                                    if status == "Copied" {
                                        ui_cl.send(UiCommand::Copied("Copied to clipboard".into()));
                                    } else {
                                        if let Some(prev) = prev_clipboard {
                                            inject::restore_clipboard_later(prev);
                                        }
                                        ui_cl.send(UiCommand::Done(status.to_string()));
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("[voicetype] Transcription error: {e:#}");
                            ui_cl.send(UiCommand::Error(e.to_string()));
                        }
                    }
                }

                *state_cl.lock().unwrap() = DaemonState::Idle;
            });
        }
        DaemonState::Transcribing(c) => {
            *guard = DaemonState::Transcribing(c);
        }
    }
}

fn handle_cancel(state: &Arc<Mutex<DaemonState>>, ui: &Arc<UiHandle>) {
    let mut guard = state.lock().unwrap();
    match std::mem::replace(&mut *guard, DaemonState::Idle) {
        DaemonState::Listening { rec, .. } => {
            drop(guard);
            rec.cancel();
            ui.send(UiCommand::Cancelled);
        }
        DaemonState::Transcribing(canceled) => {
            canceled.store(true, Ordering::Relaxed);
            *guard = DaemonState::Transcribing(canceled);
            ui.send(UiCommand::Cancelled);
        }
        DaemonState::Idle => {}
    }
}
