# AGENTS.md

Guidelines for working on the `voicetype` repository.

## Overview

`voicetype` is a single-binary Rust Wayland voice dictation daemon + CLI trigger:

- `src/main.rs` — CLI entrypoint (`toggle`, `--copy`, `--cancel`, `last`, `history`, `status`, `daemon`) and Unix socket IPC (`$XDG_RUNTIME_DIR/voicetype.sock`).
- `src/config.rs` — Parses `~/.config/voicetype/config.env` (`KEY="value"` format, hot-reloaded on every dictation).
- `src/audio.rs` — Streams raw 16 kHz s16le mono PCM from `pw-record` in RAM, computes smoothed RMS for the live waveform, trims leading/trailing silence, and encodes a WAV buffer in memory.
- `src/groq.rs` — Persistent keep-alive HTTP/2 `reqwest` client for Groq Whisper (`whisper-large-v3` with automatic `429` fallback to `whisper-large-v3-turbo`) and optional verbatim LLM cleanup (`openai/gpt-oss-20b`).
- `src/window.rs` — Captures and refocuses the active window across KWin (D-Bus Scripting), Hyprland (`hyprctl`), and Sway (`swaymsg`).
- `src/inject.rs` — Wayland clipboard snapshot/copy/restore (`wl-copy` / `wl-paste`) and paste/typing via `ydotool`.
- `src/ui.rs` — Native Wayland `zwlr_layer_shell_v1` overlay pill (`smithay-client-toolkit` + Cairo/Pango) with 5-bar live waveform and zero focus stealing.
- `src/history.rs` — Ephemeral ring buffer of recent transcripts stored in `$XDG_RUNTIME_DIR/voicetype.history` (mode `0600`).

## Build, Test, and Install

```bash
cargo test
cargo build --release
install -Dm755 target/release/voicetype ~/.local/bin/voicetype
systemctl --user restart voicetype
voicetype status
```

## Key Invariants

- **Clipboard before focus:** Always run `wl-copy` *before* `focus_window()` so `wl-copy`'s temporary Wayland focus popup cannot cause the compositor to restore focus to a hovered window right before `Shift+Insert`.
- **Never paste stale clipboard in `type` mode:** If `ydotool type` fails in `PASTE_MODE="type"`, copy the new transcript and return `"Copied"` rather than falling through to `Shift+Insert`.
- **Clean layer-shell teardown:** Destroy `LayerSurface` when idle and recreate it on demand so KWin always maps/unmaps cleanly without ghost surfaces.
- **No secrets in repo:** Never commit `~/.config/voicetype/config.env` or real API keys.
- **Keep dependencies minimal and zero-warning:** All unit tests and `cargo build --release` should pass with zero compiler warnings.
