use crate::config::Config;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const MAX_ENTRIES: usize = 20;

pub fn history_path() -> PathBuf {
    Config::runtime_dir().join("voicetype.history")
}

pub fn append(text: &str) {
    let clean = text.trim();
    if clean.is_empty() {
        return;
    }
    let path = history_path();
    append_to_path(&path, clean, MAX_ENTRIES);
}

pub fn list(limit: usize) -> Vec<String> {
    list_from_path(&history_path(), limit)
}

pub fn last() -> Option<String> {
    list(1).into_iter().next()
}

fn append_to_path(path: &Path, text: &str, max_entries: usize) {
    let mut entries = read_entries(path);
    entries.push(text.to_string());
    if entries.len() > max_entries {
        let drain_count = entries.len() - max_entries;
        entries.drain(0..drain_count);
    }

    if let Ok(json) = serde_json::to_string(&entries) {
        let tmp = path.with_extension("history.tmp");
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
        {
            if f.write_all(json.as_bytes()).is_ok() {
                let _ = fs::rename(&tmp, path);
            } else {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn read_entries(path: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn list_from_path(path: &Path, limit: usize) -> Vec<String> {
    let entries = read_entries(path);
    entries.into_iter().rev().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn stores_most_recent_entries_up_to_cap() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("voicetype-hist-test-{nanos}.history"));

        append_to_path(&path, "first", 3);
        append_to_path(&path, "second", 3);
        append_to_path(&path, "third", 3);
        append_to_path(&path, "fourth", 3);

        let recent = list_from_path(&path, 10);
        assert_eq!(recent, vec!["fourth", "third", "second"]);
        assert_eq!(list_from_path(&path, 1), vec!["fourth"]);

        let _ = fs::remove_file(&path);
    }
}
