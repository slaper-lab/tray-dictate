use serde::Serialize;
use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize)]
struct Entry<'a> {
    time: u64,
    action: &'a str,
    language: &'a str,
    text: &'a str,
}

pub fn file() -> Result<PathBuf, String> {
    let root = env::var_os("APPDATA").ok_or("Windows didn't provide an AppData directory.")?;
    Ok(PathBuf::from(root)
        .join("TrayDictate")
        .join("history.jsonl"))
}

pub fn append(action: &str, language: &str, text: &str) -> Result<(), String> {
    append_to(&file()?, action, language, text)
}

fn append_to(path: &Path, action: &str, language: &str, text: &str) -> Result<(), String> {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let mut line = serde_json::to_string(&Entry {
        time,
        action,
        language,
        text,
    })
    .map_err(|e| e.to_string())?;
    line.push('\n');
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Cannot save history: {e}"))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(|e| format!("Cannot save history to {}: {e}", path.display()))
}

pub fn open() -> Result<(), String> {
    let path = file()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Cannot open history: {e}"))?;
    }
    if !path.exists() {
        fs::write(&path, b"").map_err(|e| format!("Cannot create {}: {e}", path.display()))?;
    }
    Command::new("notepad.exe")
        .arg(&path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Cannot open {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_is_appended_as_one_json_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        append_to(&path, "dictation", "en", "Quote \"this\"\nand a new line").unwrap();
        append_to(&path, "translated", "ru", "Поезд отправляется.").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["action"], "dictation");
        assert_eq!(lines[0]["text"], "Quote \"this\"\nand a new line");
        assert_eq!(lines[1]["language"], "ru");
        assert!(lines[1]["time"].as_u64().unwrap() > 0);
    }
}
