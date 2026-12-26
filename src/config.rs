use anyhow::{Context, Result};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub groq_api_key: String,
    pub whisper_model: String,
    pub language: String,
    pub whisper_prompt: String,
    pub ai_cleanup: bool,
    pub llm_model: String,
    pub paste_mode: String,
    pub preserve_clipboard: bool,
    pub proxy: String,
    pub shortcut_hint: String,
    pub copy_hint: String,
    pub cancel_hint: String,
    pub ydotool_socket: String,
}

impl Config {
    pub fn config_path() -> PathBuf {
        if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("voicetype/config.env");
            }
        }
        let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        PathBuf::from(home).join(".config/voicetype/config.env")
    }

    pub fn runtime_dir() -> PathBuf {
        if let Ok(dir) = env::var("XDG_RUNTIME_DIR") {
            if !dir.is_empty() {
                return PathBuf::from(dir);
            }
        }
        PathBuf::from("/tmp")
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Missing config: {}", path.display()))?;

        let map = Self::parse_env(&raw);

        let get = |k: &str, default: &str| -> String {
            map.get(k)
                .cloned()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_string())
        };

        let ydotool_socket = env::var("YDOTOOL_SOCKET")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                let sys_sock = PathBuf::from("/tmp/.ydotool_socket");
                if sys_sock.exists() {
                    return sys_sock.to_string_lossy().into_owned();
                }
                let user_sock = Self::runtime_dir().join(".ydotool_socket");
                if user_sock.exists() {
                    return user_sock.to_string_lossy().into_owned();
                }
                "/tmp/.ydotool_socket".to_string()
            });

        Ok(Self {
            groq_api_key: map.get("GROQ_API_KEY").cloned().unwrap_or_default(),
            whisper_model: get("WHISPER_MODEL", "whisper-large-v3"),
            language: map.get("LANGUAGE").cloned().unwrap_or_default(),
            whisper_prompt: map.get("WHISPER_PROMPT").cloned().unwrap_or_default(),
            ai_cleanup: get("AI_CLEANUP", "true").eq_ignore_ascii_case("true"),
            llm_model: get("LLM_MODEL", "openai/gpt-oss-20b"),
            paste_mode: get("PASTE_MODE", "paste"),
            preserve_clipboard: get("PRESERVE_CLIPBOARD", "true").eq_ignore_ascii_case("true"),
            proxy: map.get("PROXY").cloned().unwrap_or_default(),
            shortcut_hint: get("SHORTCUT_HINT", "Ctrl+Alt+V"),
            copy_hint: map.get("COPY_HINT").cloned().unwrap_or_default(),
            cancel_hint: map.get("CANCEL_HINT").cloned().unwrap_or_default(),
            ydotool_socket,
        })
    }

    pub fn parse_env(raw: &str) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim().to_string();
                let mut val = v.trim().to_string();
                if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
                    || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
                {
                    val = val[1..val.len() - 1].to_string();
                }
                map.insert(key, val);
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_and_unquoted_env_lines() {
        let raw = r#"
            # Comment line
            GROQ_API_KEY="gsk_test123"
            LANGUAGE=''
            AI_CLEANUP=true
            PRESERVE_CLIPBOARD="false"
            PROXY='http://127.0.0.1:12334'
        "#;
        let map = Config::parse_env(raw);
        assert_eq!(map.get("GROQ_API_KEY").map(String::as_str), Some("gsk_test123"));
        assert_eq!(map.get("LANGUAGE").map(String::as_str), Some(""));
        assert_eq!(map.get("AI_CLEANUP").map(String::as_str), Some("true"));
        assert_eq!(map.get("PRESERVE_CLIPBOARD").map(String::as_str), Some("false"));
        assert_eq!(map.get("PROXY").map(String::as_str), Some("http://127.0.0.1:12334"));
    }

    #[test]
    fn ignores_malformed_lines_and_preserves_equals_in_values() {
        let raw = "NO_EQUALS_HERE\nWHISPER_PROMPT=\"a=b, Groq, Rust\"\n";
        let map = Config::parse_env(raw);
        assert!(!map.contains_key("NO_EQUALS_HERE"));
        assert_eq!(
            map.get("WHISPER_PROMPT").map(String::as_str),
            Some("a=b, Groq, Rust")
        );
    }
}
