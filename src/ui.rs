use anyhow::{Context, Result};
use cairo::{Format, ImageSurface};
use pango::FontDescription;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::calloop::{
        channel::{self, Event as ChannelEvent, Sender},
        timer::{TimeoutAction, Timer},
        EventLoop, LoopHandle, RegistrationToken,
    },
    reexports::calloop_wayland_source::WaylandSource,
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_surface},
    Connection, QueueHandle,
};

#[derive(Debug, Clone)]
pub enum UiCommand {
    Listening {
        shortcut_hint: String,
        copy_hint: String,
        cancel_hint: String,
    },
    Transcribing,
    Done(String),
    Copied(String),
    Cancelled,
    Error(String),
    Hide,
}

#[derive(Debug, Clone)]
enum Mode {
    Hidden,
    Listening {
        shortcut_hint: String,
        copy_hint: String,
        cancel_hint: String,
        started: Instant,
    },
    Transcribing,
    Done {
        label: String,
        hide_at: Instant,
    },
    Copied {
        label: String,
        hide_at: Instant,
    },
    Cancelled {
        hide_at: Instant,
    },
    Error {
        msg: String,
        hide_at: Instant,
    },
}

pub struct UiHandle {
    tx: Sender<UiCommand>,
}

impl UiHandle {
    pub fn spawn(audio_level: Arc<AtomicU32>) -> Result<Self> {
        let (tx, rx) = channel::channel::<UiCommand>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        thread::spawn(move || {
            if let Err(e) = run_wayland_loop(rx, audio_level, ready_tx) {
                eprintln!("[voicetype-ui] Wayland loop error: {e:#}");
            }
        });

        ready_rx
            .recv()
            .context("Wayland UI thread exited unexpectedly")??;

        Ok(Self { tx })
    }

    pub fn send(&self, cmd: UiCommand) {
        let _ = self.tx.send(cmd);
    }
}

struct PillApp {
    registry_state: RegistryState,
    output_state: OutputState,
    compositor_state: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    qh: QueueHandle<Self>,

    layer: Option<LayerSurface>,
    configured: bool,
    width: u32,
    height: u32,
    scale: i32,

    mode: Mode,
    audio_level: Arc<AtomicU32>,
    bars: [f64; 5],
    tick: u64,
    timer_token: Option<RegistrationToken>,
}

impl PillApp {
    fn handle_command(&mut self, cmd: UiCommand, loop_handle: &LoopHandle<'static, Self>) {
        match cmd {
            UiCommand::Listening {
                shortcut_hint,
                copy_hint,
                cancel_hint,
            } => {
                self.mode = Mode::Listening {
                    shortcut_hint,
                    copy_hint,
                    cancel_hint,
                    started: Instant::now(),
                };
                self.bars = [0.15; 5];
                self.tick = 0;
                self.ensure_surface();
                self.schedule_frame(loop_handle);
            }
            UiCommand::Transcribing => {
                self.mode = Mode::Transcribing;
                self.tick = 0;
                self.ensure_surface();
                self.schedule_frame(loop_handle);
            }
            UiCommand::Done(label) => {
                self.mode = Mode::Done {
                    label,
                    hide_at: Instant::now() + Duration::from_millis(900),
                };
                self.ensure_surface();
                self.schedule_frame(loop_handle);
            }
            UiCommand::Copied(label) => {
                self.mode = Mode::Copied {
                    label,
                    hide_at: Instant::now() + Duration::from_millis(1800),
                };
                self.ensure_surface();
                self.schedule_frame(loop_handle);
            }
            UiCommand::Cancelled => {
                self.mode = Mode::Cancelled {
                    hide_at: Instant::now() + Duration::from_millis(650),
                };
                self.ensure_surface();
                self.schedule_frame(loop_handle);
            }
            UiCommand::Error(msg) => {
                let short = if msg.chars().count() > 56 {
                    let s: String = msg.chars().take(55).collect();
                    format!("{s}…")
                } else {
                    msg
                };
                self.mode = Mode::Error {
                    msg: short,
                    hide_at: Instant::now() + Duration::from_millis(3200),
                };
                self.ensure_surface();
                self.schedule_frame(loop_handle);
            }
            UiCommand::Hide => {
                if let Some(tok) = self.timer_token.take() {
                    loop_handle.remove(tok);
                }
                self.hide_surface();
            }
        }
    }

    fn compute_size(&self) -> (u32, u32) {
        let h = 40;
        let Ok(surf) = ImageSurface::create(Format::ARgb32, 1, 1) else {
            return (240, h);
        };
        let Ok(cr) = cairo::Context::new(&surf) else {
            return (240, h);
        };

        let w: f64 = match &self.mode {
            Mode::Hidden => 1.0,
            Mode::Listening {
                shortcut_hint,
                copy_hint,
                cancel_hint,
                ..
            } => {
                // left pad (16) + dot (16) + 5 bars (22.5 + 7)
                let mut x = 16.0 + 16.0 + 29.5;
                x += measure_text(&cr, "Listening", "Sans Semi-Bold 9.5") + 8.0;
                x += measure_text(&cr, "00:00", "Monospace 9") + 10.0;
                let paste_label = if copy_hint.is_empty() { "transcribe" } else { "paste" };
                if !shortcut_hint.is_empty() {
                    x += measure_text(&cr, "·", "Sans 9.5") + 7.0;
                    x += measure_text(&cr, shortcut_hint, "Sans Semi-Bold 8") + 12.0 + 5.0;
                    x += measure_text(&cr, paste_label, "Sans 8.5") + 8.0;
                }
                if !copy_hint.is_empty() {
                    x += measure_text(&cr, "·", "Sans 9.5") + 7.0;
                    x += measure_text(&cr, copy_hint, "Sans Semi-Bold 8") + 12.0 + 5.0;
                    x += measure_text(&cr, "copy", "Sans 8.5") + 8.0;
                }
                if !cancel_hint.is_empty() {
                    x += measure_text(&cr, "·", "Sans 9.5") + 7.0;
                    x += measure_text(&cr, cancel_hint, "Sans Semi-Bold 8") + 12.0 + 5.0;
                    x += measure_text(&cr, "cancel", "Sans 8.5");
                }
                x + 16.0
            }
            Mode::Transcribing => {
                36.0 + measure_text(&cr, "Transcribing...", "Sans Semi-Bold 9.5") + 18.0
            }
            Mode::Done { label, .. } => {
                18.0 + measure_text(&cr, "✓", "Sans Bold 10.5")
                    + 7.0
                    + measure_text(&cr, label, "Sans Semi-Bold 9.5")
                    + 18.0
            }
            Mode::Copied { label, .. } => {
                18.0 + measure_text(&cr, "⧉", "Sans Bold 10.5")
                    + 7.0
                    + measure_text(&cr, label, "Sans Semi-Bold 9.5")
                    + 18.0
            }
            Mode::Cancelled { .. } => {
                18.0 + measure_text(&cr, "✕", "Sans Bold 10")
                    + 7.0
                    + measure_text(&cr, "Cancelled", "Sans Semi-Bold 9.5")
                    + 18.0
            }
            Mode::Error { msg, .. } => {
                18.0 + measure_text(&cr, "✕", "Sans Bold 10")
                    + 7.0
                    + measure_text(&cr, msg, "Sans Semi-Bold 9")
                    + 18.0
            }
        };
        ((w.ceil() as u32).clamp(96, 720), h)
    }

    fn ensure_surface(&mut self) {
        let (new_w, new_h) = self.compute_size();
        if let Some(layer) = &self.layer {
            if self.width != new_w || self.height != new_h {
                self.width = new_w;
                self.height = new_h;
                self.configured = false;
                layer.set_size(new_w, new_h);
                layer.commit();
            } else if self.configured {
                self.draw();
            }
            return;
        }

        self.width = new_w;
        self.height = new_h;
        self.configured = false;

        let wl_surface = self.compositor_state.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            wl_surface,
            Layer::Overlay,
            Some("voicetype-pill"),
            None,
        );
        layer.set_anchor(Anchor::BOTTOM);
        layer.set_margin(0, 0, 44, 0);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_exclusive_zone(0);
        layer.set_size(new_w, new_h);
        layer.commit();

        self.layer = Some(layer);
    }

    fn hide_surface(&mut self) {
        self.mode = Mode::Hidden;
        self.configured = false;
        self.layer = None; // Cleanly destroys zwlr_layer_surface_v1 & wl_surface on KWin
    }

    fn schedule_frame(&mut self, loop_handle: &LoopHandle<'static, Self>) {
        if let Some(tok) = self.timer_token.take() {
            loop_handle.remove(tok);
        }
        if let Ok(tok) = loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(40)),
            |_, _, app| match &app.mode {
                Mode::Hidden => {
                    app.timer_token = None;
                    TimeoutAction::Drop
                }
                Mode::Done { hide_at, .. }
                | Mode::Copied { hide_at, .. }
                | Mode::Cancelled { hide_at }
                | Mode::Error { hide_at, .. } => {
                    if Instant::now() >= *hide_at {
                        app.hide_surface();
                        app.timer_token = None;
                        TimeoutAction::Drop
                    } else {
                        TimeoutAction::ToDuration(Duration::from_millis(80))
                    }
                }
                Mode::Listening { .. } | Mode::Transcribing => {
                    app.tick = app.tick.wrapping_add(1);
                    if matches!(app.mode, Mode::Listening { .. }) {
                        let lvl = f32::from_bits(app.audio_level.load(Ordering::Relaxed)) as f64;
                        let phase = app.tick as f64 * 0.35;
                        for (i, bar) in app.bars.iter_mut().enumerate() {
                            let wave = ((phase + i as f64 * 1.15).sin() * 0.5 + 0.5) * 0.35 + 0.65;
                            let target = (0.14 + lvl * 0.86 * wave).clamp(0.14, 1.0);
                            *bar = *bar * 0.45 + target * 0.55;
                        }
                    }
                    if app.configured {
                        app.draw();
                    }
                    TimeoutAction::ToDuration(Duration::from_millis(40))
                }
            },
        ) {
            self.timer_token = Some(tok);
        }
    }

    fn draw(&mut self) {
        let Some(layer) = &self.layer else { return };
        if !self.configured || self.width == 0 || self.height == 0 {
            return;
        }

        let scale = self.scale.max(1);
        let phys_w = (self.width as i32) * scale;
        let phys_h = (self.height as i32) * scale;
        let stride = phys_w * 4;

        let (buffer, canvas) = match self.pool.create_buffer(
            phys_w,
            phys_h,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(b) => b,
            Err(_) => return,
        };

        canvas.fill(0);

        if let Ok(surface) = unsafe {
            ImageSurface::create_for_data_unsafe(
                canvas.as_mut_ptr(),
                Format::ARgb32,
                phys_w,
                phys_h,
                stride,
            )
        } {
            if let Ok(cr) = cairo::Context::new(&surface) {
                cr.scale(scale as f64, scale as f64);
                self.render_pill(&cr, self.width as f64, self.height as f64);
            }
            surface.flush();
        }

        let wl_surf = layer.wl_surface();
        wl_surf.set_buffer_scale(scale);
        let _ = buffer.attach_to(wl_surf);
        wl_surf.damage_buffer(0, 0, phys_w, phys_h);
        wl_surf.commit();
    }

    fn render_pill(&self, cr: &cairo::Context, w: f64, h: f64) {
        let r = h / 2.0;

        // Pill background
        rounded_rect(cr, 0.5, 0.5, w - 1.0, h - 1.0, r - 0.5);
        cr.set_source_rgba(0.094, 0.094, 0.110, 0.94);
        let _ = cr.fill_preserve();
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.15);
        cr.set_line_width(1.0);
        let _ = cr.stroke();

        let cy = h / 2.0;

        match &self.mode {
            Mode::Hidden => {}
            Mode::Listening {
                shortcut_hint,
                copy_hint,
                cancel_hint,
                started,
            } => {
                let mut x = 16.0;

                // Pulsing red recording dot
                let pulse = ((self.tick as f64 * 0.16).sin() * 0.5 + 0.5) * 0.55 + 0.45;
                cr.arc(x + 4.0, cy, 4.5, 0.0, 2.0 * PI);
                cr.set_source_rgba(1.0, 0.30, 0.31, pulse);
                let _ = cr.fill();
                x += 16.0;

                // 5-bar live audio waveform
                for &bar in &self.bars {
                    let bh = (bar * 16.0).clamp(3.0, 16.0);
                    rounded_rect(cr, x, cy - bh / 2.0, 2.5, bh, 1.25);
                    cr.set_source_rgba(1.0, 0.35, 0.36, 0.92);
                    let _ = cr.fill();
                    x += 4.5;
                }
                x += 7.0;

                // "Listening"
                x += draw_text(cr, x, cy, "Listening", "Sans Semi-Bold 9.5", (0.96, 0.96, 0.97, 1.0)) + 8.0;

                // Timer
                let secs = started.elapsed().as_secs();
                let timer = format!("{}:{:02}", secs / 60, secs % 60);
                x += draw_text(cr, x, cy, &timer, "Monospace 9", (0.63, 0.63, 0.67, 1.0)) + 10.0;

                // Shortcut badges
                let paste_label = if copy_hint.is_empty() { "transcribe" } else { "paste" };
                if !shortcut_hint.is_empty() {
                    x += draw_text(cr, x, cy, "·", "Sans 9.5", (1.0, 1.0, 1.0, 0.25)) + 7.0;
                    x += draw_kbd_badge(cr, x, cy, shortcut_hint) + 5.0;
                    x += draw_text(cr, x, cy, paste_label, "Sans 8.5", (0.63, 0.63, 0.67, 1.0)) + 8.0;
                }
                if !copy_hint.is_empty() {
                    x += draw_text(cr, x, cy, "·", "Sans 9.5", (1.0, 1.0, 1.0, 0.25)) + 7.0;
                    x += draw_kbd_badge(cr, x, cy, copy_hint) + 5.0;
                    x += draw_text(cr, x, cy, "copy", "Sans 8.5", (0.63, 0.63, 0.67, 1.0)) + 8.0;
                }
                if !cancel_hint.is_empty() {
                    x += draw_text(cr, x, cy, "·", "Sans 9.5", (1.0, 1.0, 1.0, 0.25)) + 7.0;
                    x += draw_kbd_badge(cr, x, cy, cancel_hint) + 5.0;
                    let _ = draw_text(cr, x, cy, "cancel", "Sans 8.5", (0.63, 0.63, 0.67, 1.0));
                }
            }
            Mode::Transcribing => {
                // Smooth rotating blue arc spinner
                let angle = self.tick as f64 * 0.28;
                cr.set_line_width(2.2);
                cr.arc(22.0, cy, 6.0, 0.0, 2.0 * PI);
                cr.set_source_rgba(0.32, 0.66, 1.0, 0.22);
                let _ = cr.stroke();

                cr.arc(22.0, cy, 6.0, angle, angle + 1.8);
                cr.set_source_rgba(0.32, 0.66, 1.0, 0.98);
                let _ = cr.stroke();

                let _ = draw_text(
                    cr,
                    36.0,
                    cy,
                    "Transcribing...",
                    "Sans Semi-Bold 9.5",
                    (0.96, 0.96, 0.97, 1.0),
                );
            }
            Mode::Done { label, .. } => {
                let x = 18.0;
                let w_icon = draw_text(cr, x, cy, "✓", "Sans Bold 10.5", (0.29, 0.87, 0.50, 1.0));
                let _ = draw_text(
                    cr,
                    x + w_icon + 7.0,
                    cy,
                    label,
                    "Sans Semi-Bold 9.5",
                    (0.96, 0.96, 0.97, 1.0),
                );
            }
            Mode::Copied { label, .. } => {
                let x = 18.0;
                let w_icon = draw_text(cr, x, cy, "⧉", "Sans Bold 10.5", (0.98, 0.75, 0.14, 1.0));
                let _ = draw_text(
                    cr,
                    x + w_icon + 7.0,
                    cy,
                    label,
                    "Sans Semi-Bold 9.5",
                    (0.96, 0.96, 0.97, 1.0),
                );
            }
            Mode::Cancelled { .. } => {
                let x = 18.0;
                let w_icon = draw_text(cr, x, cy, "✕", "Sans Bold 10", (1.0, 0.42, 0.42, 1.0));
                let _ = draw_text(
                    cr,
                    x + w_icon + 7.0,
                    cy,
                    "Cancelled",
                    "Sans Semi-Bold 9.5",
                    (0.96, 0.96, 0.97, 1.0),
                );
            }
            Mode::Error { msg, .. } => {
                let x = 18.0;
                let w_icon = draw_text(cr, x, cy, "✕", "Sans Bold 10", (1.0, 0.42, 0.42, 1.0));
                let _ = draw_text(
                    cr,
                    x + w_icon + 7.0,
                    cy,
                    msg,
                    "Sans Semi-Bold 9",
                    (0.98, 0.82, 0.82, 1.0),
                );
            }
        }
    }
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

fn measure_text(cr: &cairo::Context, text: &str, font: &str) -> f64 {
    let layout = pangocairo::functions::create_layout(cr);
    layout.set_text(text);
    let desc = FontDescription::from_string(font);
    layout.set_font_description(Some(&desc));
    layout.pixel_size().0 as f64
}

fn draw_text(
    cr: &cairo::Context,
    x: f64,
    cy: f64,
    text: &str,
    font: &str,
    rgba: (f64, f64, f64, f64),
) -> f64 {
    let layout = pangocairo::functions::create_layout(cr);
    layout.set_text(text);
    let desc = FontDescription::from_string(font);
    layout.set_font_description(Some(&desc));
    let (pw, ph) = layout.pixel_size();
    cr.move_to(x, cy - (ph as f64) / 2.0);
    cr.set_source_rgba(rgba.0, rgba.1, rgba.2, rgba.3);
    pangocairo::functions::show_layout(cr, &layout);
    pw as f64
}

fn draw_kbd_badge(cr: &cairo::Context, x: f64, cy: f64, text: &str) -> f64 {
    let layout = pangocairo::functions::create_layout(cr);
    layout.set_text(text);
    let desc = FontDescription::from_string("Sans Semi-Bold 8");
    layout.set_font_description(Some(&desc));
    let (pw, ph) = layout.pixel_size();

    let pad_x = 6.0;
    let pad_y = 2.5;
    let bw = pw as f64 + pad_x * 2.0;
    let bh = ph as f64 + pad_y * 2.0;

    rounded_rect(cr, x, cy - bh / 2.0, bw, bh, 5.0);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.10);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.18);
    cr.set_line_width(1.0);
    let _ = cr.stroke();

    cr.move_to(x + pad_x, cy - (ph as f64) / 2.0);
    cr.set_source_rgba(0.90, 0.90, 0.92, 1.0);
    pangocairo::functions::show_layout(cr, &layout);

    bw
}

fn run_wayland_loop(
    rx: channel::Channel<UiCommand>,
    audio_level: Arc<AtomicU32>,
    ready_tx: std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    let conn = Connection::connect_to_env().context("Failed to connect to Wayland display")?;
    let (globals, event_queue) =
        registry_queue_init(&conn).context("Failed to initialize Wayland registry")?;
    let qh = event_queue.handle();

    let compositor_state =
        CompositorState::bind(&globals, &qh).context("wl_compositor unavailable")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("zwlr_layer_shell_v1 unavailable")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm unavailable")?;
    let pool = SlotPool::new(640 * 48 * 4 * 2, &shm).context("Failed to create Wayland SHM pool")?;

    let mut event_loop: EventLoop<PillApp> =
        EventLoop::try_new().context("Failed to create calloop event loop")?;
    let loop_handle = event_loop.handle();

    WaylandSource::new(conn, event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| anyhow::anyhow!("Failed to insert WaylandSource: {e:?}"))?;

    let lh_for_rx = loop_handle.clone();
    loop_handle
        .insert_source(rx, move |event, _, app| {
            if let ChannelEvent::Msg(cmd) = event {
                app.handle_command(cmd, &lh_for_rx);
            }
        })
        .map_err(|e| anyhow::anyhow!("Failed to insert channel source: {e:?}"))?;

    let mut app = PillApp {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        compositor_state,
        layer_shell,
        shm,
        pool,
        qh,
        layer: None,
        configured: false,
        width: 0,
        height: 0,
        scale: 1,
        mode: Mode::Hidden,
        audio_level,
        bars: [0.15; 5],
        tick: 0,
        timer_token: None,
    };

    let _ = ready_tx.send(Ok(()));

    loop {
        event_loop.dispatch(None, &mut app)?;
    }
}

impl CompositorHandler for PillApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        self.scale = new_factor.max(1);
        if self.configured {
            self.draw();
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for PillApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for PillApp {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        self.hide_surface();
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if configure.new_size.0 > 0 {
            self.width = configure.new_size.0;
        }
        if configure.new_size.1 > 0 {
            self.height = configure.new_size.1;
        }
        self.configured = true;
        self.draw();
    }
}

impl ShmHandler for PillApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(PillApp);
delegate_output!(PillApp);
delegate_shm!(PillApp);
delegate_layer!(PillApp);
delegate_registry!(PillApp);

impl ProvidesRegistryState for PillApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}
