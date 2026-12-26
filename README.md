# voicetype

Fast, system-wide voice dictation for Linux Wayland (KDE Plasma, Hyprland, Sway, etc.) written in Rust.

## Features

- **Native Wayland `layer-shell` overlay** (`smithay-client-toolkit` + Cairo/Pango) — zero focus stealing, HiDPI-aware, live 5-bar mic waveform, timer, and shortcut hints.
- **Resident daemon (`~15 MB` RAM, 0% CPU when idle)** — wakes over a Unix domain socket in milliseconds and cleanly destroys its layer surface when hidden.
- **In-memory PipeWire capture** — streams raw 16 kHz mono PCM from `pw-record` in RAM with zero temporary files.
- **Groq Whisper + optional LLM cleanup** — reuses a persistent keep-alive HTTP/2 connection (with optional proxy support) to run `whisper-large-v3` and optional transcript cleanup (`openai/gpt-oss-20b`).
- **Works in terminals and GUI apps** — copies to both Wayland clipboard and primary selection and pastes via `ydotool` (`Shift+Insert`), supporting full Unicode.

## Requirements

- Wayland compositor supporting `zwlr_layer_shell_v1` (KDE Plasma 6, Hyprland, Sway, etc.)
- `pw-record` (PipeWire), `wl-copy` (`wl-clipboard`), and `ydotool` + `ydotoold`
- Build dependencies: Rust toolchain, `cairo`, `pango`, `wayland-client`, `openssl` dev headers

## Build & Install

```bash
cargo build --release
install -Dm755 target/release/voicetype ~/.local/bin/voicetype
install -Dm600 config.env.example ~/.config/voicetype/config.env
```

Edit `~/.config/voicetype/config.env` and set your `GROQ_API_KEY`.

### Optional: Start daemon on login (systemd user service)

```bash
cat > ~/.config/systemd/user/voicetype.service <<'EOF'
[Unit]
Description=VoiceType Wayland dictation daemon
PartOf=graphical-session.target
After=graphical-session.target pipewire.service

[Service]
Type=simple
ExecStart=%h/.local/bin/voicetype daemon
Restart=on-failure
RestartSec=1

[Install]
WantedBy=graphical-session.target
EOF

systemctl --user daemon-reload
systemctl --user enable --now voicetype
```

### Usage & Shortcuts

Bind these commands in your desktop environment's global shortcuts (e.g. KDE System Settings → Keyboard → Shortcuts):

- **Toggle listening / paste:** `~/.local/bin/voicetype` (e.g. `Ctrl+Alt+V`)
- **Stop listening & copy to clipboard only:** `~/.local/bin/voicetype --copy` (e.g. `Ctrl+Alt+C`)
- **Cancel listening / transcription:** `~/.local/bin/voicetype --cancel` (e.g. `Ctrl+Alt+X`)
- **Check daemon state:** `voicetype status` (`idle` / `listening` / `transcribing` / `stopped`)

## License

MIT
