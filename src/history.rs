use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize, Serialize)]
pub struct Entry<T = String> {
    pub time: u64,
    pub action: T,
    pub language: T,
    pub text: T,
}

impl Entry {
    pub fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || [&self.text, &self.action, &self.language]
                .iter()
                .any(|field| field.to_lowercase().contains(query))
    }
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

pub fn read() -> Result<(Vec<Entry>, usize), String> {
    let path = file()?;
    read_from(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))
}

fn read_from(path: &Path) -> io::Result<(Vec<Entry>, usize)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    let mut skipped = 0;
    for line in BufReader::new(file).split(b'\n') {
        let line = line?;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice(&line) {
            Ok(entry) => entries.push(entry),
            Err(_) => skipped += 1,
        }
    }
    Ok((entries, skipped))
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

    #[test]
    fn reads_old_entries_and_skips_a_bad_line_without_hiding_other_results() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        assert!(read_from(&path).unwrap().0.is_empty());
        append_to(&path, "dictation", "en", "First line\nSecond line").unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\xffbad line\n")
            .unwrap();
        append_to(&path, "saved", "ru", "Поезд отправляется.").unwrap();
        let (entries, skipped) = read_from(&path).unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(entries[0].text, "First line\nSecond line");
        assert!(entries[1].matches("поезд"));
        assert!(entries[1].matches("saved"));
        assert!(!entries[0].matches("поезд"));
    }
}
