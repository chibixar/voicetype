use crate::config::Config;
use gio::prelude::*;
use std::fs;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const BUS_NAME: &str = "org.voicetype.Daemon";
const OBJ_PATH: &str = "/org/voicetype/Window";
const INTROSPECTION_XML: &str = r#"
<node>
  <interface name="org.voicetype.Window">
    <method name="Report">
      <arg name="id" type="s" direction="in"/>
      <arg name="res_class" type="s" direction="in"/>
      <arg name="is_app" type="b" direction="in"/>
    </method>
  </interface>
</node>
"#;

#[derive(Debug, Clone)]
pub enum WindowTarget {
    /// A real application window was focused (KWin internalId UUID).
    Window(String),
    /// No application window was focused (e.g. desktop or panel).
    None,
    /// Compositor does not expose KWin scripting; fall back to direct paste.
    Unsupported,
}

#[derive(Debug, Clone)]
struct ReportMsg {
    id: String,
    is_app: bool,
}

pub struct WindowTracker {
    conn: Option<gio::DBusConnection>,
    rx: Mutex<Receiver<ReportMsg>>,
}

impl WindowTracker {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<ReportMsg>();
        let tx_arc = Arc::new(Mutex::new(tx));

        let conn = match gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!("[voicetype] Session D-Bus unavailable: {e}");
                None
            }
        };

        if let Some(ref c) = conn {
            let c_clone = c.clone();
            let tx_clone = Arc::clone(&tx_arc);

            thread::spawn(move || {
                let ctx = glib::MainContext::new();
                let _ = ctx.with_thread_default(|| {
                    let main_loop = glib::MainLoop::new(Some(&ctx), false);

                    let _reg = gio::DBusNodeInfo::for_xml(INTROSPECTION_XML)
                        .ok()
                        .and_then(|node_info| {
                            let iface_info = node_info.lookup_interface("org.voicetype.Window")?;
                            c_clone
                                .register_object(OBJ_PATH, &iface_info)
                                .method_call(move |_conn, _sender, _path, _iface, method, params, inv| {
                                    if method == "Report" {
                                        if let Some((id, _cls, is_app)) =
                                            params.get::<(String, String, bool)>()
                                        {
                                            if let Ok(sender) = tx_clone.lock() {
                                                let _ = sender.send(ReportMsg { id, is_app });
                                            }
                                        }
                                    }
                                    inv.return_value(None);
                                })
                                .build()
                                .ok()
                        });

                    let _ = c_clone.call_sync(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus",
                        "RequestName",
                        Some(&(BUS_NAME, 0u32).to_variant()),
                        None,
                        gio::DBusCallFlags::NONE,
                        2000,
                        gio::Cancellable::NONE,
                    );

                    main_loop.run();
                });
            });

            // Brief yield so the D-Bus object & name register before first shortcut
            thread::sleep(Duration::from_millis(30));
        }

        Self {
            conn,
            rx: Mutex::new(rx),
        }
    }

    fn drain_rx(&self) {
        if let Ok(rx) = self.rx.lock() {
            while rx.try_recv().is_ok() {}
        }
    }

    fn run_kwin_script(&self, name: &str, js: &str) -> Option<ReportMsg> {
        let conn = self.conn.as_ref()?;
        self.drain_rx();

        let script_path = Config::runtime_dir().join(format!("voicetype-{name}.js"));
        fs::write(&script_path, js).ok()?;
        let path_str = script_path.to_string_lossy().into_owned();

        // Unload any stale script with the same plugin name
        let _ = conn.call_sync(
            Some("org.kde.KWin"),
            "/Scripting",
            "org.kde.kwin.Scripting",
            "unloadScript",
            Some(&(name,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        );

        let load_res = match conn.call_sync(
            Some("org.kde.KWin"),
            "/Scripting",
            "org.kde.kwin.Scripting",
            "loadScript",
            Some(&(&path_str, name).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        ) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[voicetype] KWin loadScript failed: {e}");
                let _ = fs::remove_file(&script_path);
                return None;
            }
        };

        let Some((script_id,)) = load_res.get::<(i32,)>() else {
            eprintln!("[voicetype] KWin loadScript unexpected reply: {load_res:?}");
            let _ = fs::remove_file(&script_path);
            return None;
        };
        if script_id < 0 {
            eprintln!("[voicetype] KWin loadScript returned {script_id}");
            let _ = fs::remove_file(&script_path);
            return None;
        }

        let script_obj = format!("/Scripting/Script{script_id}");
        let run_ok = match conn.call_sync(
            Some("org.kde.KWin"),
            &script_obj,
            "org.kde.kwin.Script",
            "run",
            None,
            None,
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        ) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("[voicetype] KWin Script{script_id}.run failed: {e}");
                false
            }
        };

        let msg = if run_ok {
            match self
                .rx
                .lock()
                .ok()
                .and_then(|rx| rx.recv_timeout(Duration::from_millis(300)).ok())
            {
                Some(m) => Some(m),
                None => {
                    eprintln!("[voicetype] KWin script '{name}' timed out waiting for D-Bus Report");
                    None
                }
            }
        } else {
            None
        };

        let _ = conn.call_sync(
            Some("org.kde.KWin"),
            "/Scripting",
            "org.kde.kwin.Scripting",
            "unloadScript",
            Some(&(name,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        );
        let _ = fs::remove_file(&script_path);

        msg
    }

    pub fn capture_active_window(&self) -> WindowTarget {
        let js = format!(
            r#"
const w = workspace.activeWindow;
if (w && !w.desktopWindow && !w.dock && String(w.resourceClass || "") !== "plasmashell") {{
    callDBus("{BUS_NAME}", "{OBJ_PATH}", "org.voicetype.Window", "Report",
        String(w.internalId), String(w.resourceClass || ""), true);
}} else {{
    callDBus("{BUS_NAME}", "{OBJ_PATH}", "org.voicetype.Window", "Report",
        "", "", false);
}}
"#
        );

        match self.run_kwin_script("voicetype_getwin", &js) {
            Some(msg) if msg.is_app && !msg.id.is_empty() => WindowTarget::Window(msg.id),
            Some(_) => WindowTarget::None,
            None => WindowTarget::Unsupported,
        }
    }

    pub fn focus_window(&self, target_id: &str) -> bool {
        let escaped = target_id.replace('\\', "\\\\").replace('"', "\\\"");
        let js = format!(
            r#"
const target = "{escaped}";
let found = false;
for (const w of workspace.windowList()) {{
    if (String(w.internalId) === target) {{
        workspace.activeWindow = w;
        found = true;
        break;
    }}
}}
callDBus("{BUS_NAME}", "{OBJ_PATH}", "org.voicetype.Window", "Report",
    found ? target : "", "", found);
"#
        );

        match self.run_kwin_script("voicetype_focuswin", &js) {
            Some(msg) => msg.is_app,
            None => false,
        }
    }
}
