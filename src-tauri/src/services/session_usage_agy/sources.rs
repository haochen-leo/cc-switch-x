//! Read only the native Antigravity usage sources. No conversation content is persisted here.
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

pub(super) fn session_roots() -> Vec<PathBuf> {
    let mut roots = crate::agy_config::session_roots();
    let profiles = crate::config::get_app_config_dir().join("agy");
    for entry in fs::read_dir(profiles).into_iter().flatten().flatten() {
        roots.push(entry.path().join("antigravity-cli/brain"));
    }
    roots
}

pub(super) fn transcript_files() -> Vec<(String, PathBuf)> {
    transcript_files_in_roots(&session_roots())
}

pub(super) fn transcript_files_in_roots(roots: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let Ok(canonical) = root.canonicalize() else {
            continue;
        };
        for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            let path = entry
                .path()
                .join(".system_generated/logs/transcript_full.jsonl");
            if path.is_file()
                && path.canonicalize().is_ok_and(|p| p.starts_with(&canonical))
                && seen.insert(id.clone())
            {
                files.push((id, path));
            }
        }
    }
    files
}

pub(super) fn native_usage_files() -> Vec<(String, PathBuf)> {
    let mut files = Vec::new();
    for root in session_roots() {
        let Some(base) = root.parent().and_then(|p| p.canonicalize().ok()) else {
            continue;
        };
        for entry in fs::read_dir(base.join("conversations"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "db")
                && path.canonicalize().is_ok_and(|p| p.starts_with(&base))
            {
                if let Some(id) = path.file_stem().and_then(|id| id.to_str()) {
                    files.push((id.to_string(), path));
                }
            }
        }
    }
    files
}

pub(super) fn records(path: &Path) -> Result<Vec<Value>, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut steps = BTreeMap::new();
    // Native exports rewrite completed steps; retain the latest record and tolerate a partial tail.
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| e.to_string())?;
        if let Ok(row) = serde_json::from_str::<Value>(&line) {
            if let Some(step) = row["step_index"].as_u64() {
                steps.insert(step, row);
            }
        }
    }
    Ok(steps.into_values().collect())
}

pub(super) fn model_from_settings_change(content: &str) -> Option<String> {
    let rest = &content[content.find("Model Selection")?..];
    let tail = &rest[rest.find(" to ")? + 4..];
    let end = tail
        .find(". ")
        .or_else(|| tail.find('\n'))
        .or_else(|| tail.find('`'))
        .unwrap_or(tail.len());
    let model = tail[..end].trim().trim_matches('.').trim();
    (!model.is_empty() && !model.eq_ignore_ascii_case("none")).then(|| model.to_string())
}

pub(super) fn timestamp(row: &Value) -> Option<i64> {
    let value = &row["created_at"];
    value
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis())
        .or_else(|| {
            value
                .as_i64()
                .map(|n| if n < 10_000_000_000 { n * 1000 } else { n })
        })
}

pub(super) fn open_db(path: &Path) -> Option<rusqlite::Connection> {
    let db = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::ZERO).ok()?;
    Some(db)
}
