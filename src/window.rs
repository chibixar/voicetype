use crate::config::Config;
use gio::prelude::*;
use serde_json::Value;
use std::env;
use std::fs;
use std::process::{Command, Stdio};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowTarget {
    /// A real application window was focused (compositor-specific identifier).
    Window(String),
    /// No application window was focused (e.g. desktop or panel).
    None,
    /// Compositor does not expose active-window control; fall back to direct paste.
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Hyprland,
    Sway,
    KWin,
}

#[derive(Debug, Clone)]
struct ReportMsg {
    id: String,
    is_app: bool,
}

pub struct WindowTracker {
    backend: Backend,
    conn: Option<gio::DBusConnection>,
    rx: Mutex<Receiver<ReportMsg>>,
}

impl WindowTracker {
    pub fn new() -> Self {
        let backend = detect_backend();
        let (tx, rx) = mpsc::channel::<ReportMsg>();

        if backend != Backend::KWin {
            return Self {
                backend,
                conn: None,
                rx: Mutex::new(rx),
            };
        }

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

            thread::sleep(Duration::from_millis(30));
        }

        Self {
            backend,
            conn,
            rx: Mutex::new(rx),
        }
    }

    pub fn capture_active_window(&self) -> WindowTarget {
        match self.backend {
            Backend::Hyprland => capture_hyprland(),
            Backend::Sway => capture_sway(),
            Backend::KWin => self.capture_kwin(),
        }
    }

    pub fn focus_window(&self, target_id: &str) -> bool {
        match self.backend {
            Backend::Hyprland => focus_hyprland(target_id),
            Backend::Sway => focus_sway(target_id),
            Backend::KWin => self.focus_kwin(target_id),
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
            Err(_) => {
                let _ = fs::remove_file(&script_path);
                return None;
            }
        };

        let Some((script_id,)) = load_res.get::<(i32,)>() else {
            let _ = fs::remove_file(&script_path);
            return None;
        };
        if script_id < 0 {
            let _ = fs::remove_file(&script_path);
            return None;
        }

        let script_obj = format!("/Scripting/Script{script_id}");
        let run_ok = conn
            .call_sync(
                Some("org.kde.KWin"),
                &script_obj,
                "org.kde.kwin.Script",
                "run",
                None,
                None,
                gio::DBusCallFlags::NONE,
                500,
                gio::Cancellable::NONE,
            )
            .is_ok();

        let msg = if run_ok {
            self.rx
                .lock()
                .ok()
                .and_then(|rx| rx.recv_timeout(Duration::from_millis(300)).ok())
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

    fn capture_kwin(&self) -> WindowTarget {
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

    fn focus_kwin(&self, target_id: &str) -> bool {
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

fn detect_backend() -> Backend {
    if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        return Backend::Hyprland;
    }
    if env::var_os("SWAYSOCK").is_some() {
        return Backend::Sway;
    }
    Backend::KWin
}

fn capture_hyprland() -> WindowTarget {
    let Ok(out) = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return WindowTarget::Unsupported;
    };
    if !out.status.success() {
        return WindowTarget::Unsupported;
    }
    parse_hyprland_activewindow(&String::from_utf8_lossy(&out.stdout))
}

fn parse_hyprland_activewindow(json_str: &str) -> WindowTarget {
    let Ok(val) = serde_json::from_str::<Value>(json_str) else {
        return WindowTarget::Unsupported;
    };
    match val.get("address").and_then(Value::as_str) {
        Some(addr) if !addr.is_empty() && addr != "0x0" => WindowTarget::Window(addr.to_string()),
        _ => WindowTarget::None,
    }
}

fn focus_hyprland(addr: &str) -> bool {
    Command::new("hyprctl")
        .args(["dispatch", "focuswindow", &format!("address:{addr}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn capture_sway() -> WindowTarget {
    let Ok(out) = Command::new("swaymsg")
        .args(["-t", "get_tree"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return WindowTarget::Unsupported;
    };
    if !out.status.success() {
        return WindowTarget::Unsupported;
    }
    parse_sway_tree(&String::from_utf8_lossy(&out.stdout))
}

fn parse_sway_tree(json_str: &str) -> WindowTarget {
    let Ok(root) = serde_json::from_str::<Value>(json_str) else {
        return WindowTarget::Unsupported;
    };
    match find_sway_focused(&root) {
        Some(id) => WindowTarget::Window(id.to_string()),
        None => WindowTarget::None,
    }
}

fn find_sway_focused(node: &Value) -> Option<i64> {
    let focused = node.get("focused").and_then(Value::as_bool).unwrap_or(false);
    let node_type = node.get("type").and_then(Value::as_str).unwrap_or("");
    if focused && (node_type == "con" || node_type == "floating_con") {
        if let Some(id) = node.get("id").and_then(Value::as_i64) {
            return Some(id);
        }
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                if let Some(id) = find_sway_focused(child) {
                    return Some(id);
                }
            }
        }
    }
    None
}

fn focus_sway(con_id: &str) -> bool {
    Command::new("swaymsg")
        .arg(format!("[con_id={con_id}] focus"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyprland_active_window_and_empty_workspace() {
        assert_eq!(
            parse_hyprland_activewindow(r#"{"address":"0x55a1bc20","class":"kitty"}"#),
            WindowTarget::Window("0x55a1bc20".into())
        );
        assert_eq!(parse_hyprland_activewindow("{}"), WindowTarget::None);
        assert_eq!(
            parse_hyprland_activewindow(r#"{"address":"0x0"}"#),
            WindowTarget::None
        );
    }

    #[test]
    fn parses_sway_focused_container_and_empty_workspace() {
        let tree = r#"{
            "type": "root",
            "focused": false,
            "nodes": [{
                "type": "workspace",
                "focused": false,
                "nodes": [
                    {"id": 12, "type": "con", "focused": false, "nodes": []},
                    {"id": 42, "type": "con", "focused": true, "nodes": []}
                ]
            }]
        }"#;
        assert_eq!(parse_sway_tree(tree), WindowTarget::Window("42".into()));

        let empty = r#"{"type":"root","focused":false,"nodes":[{"type":"workspace","focused":true,"nodes":[]}]}"#;
        assert_eq!(parse_sway_tree(empty), WindowTarget::None);
    }
}
