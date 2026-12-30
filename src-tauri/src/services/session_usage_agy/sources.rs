//! 只读发现 Antigravity 原生目录、私有账号及 Orca 槽位中的用量来源，不在此持久化会话内容。
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

/// 每次同步重新发现来源；同一来源的 brain 与 conversations 仍共用其父目录。
///
/// Orca 恢复旧会话时会把它迁入独立槽位，旧副本可能仍在使用而被保留。因此先列槽位、
/// 再列原生目录，让后续按会话 ID 去重时选中继续增长的副本；各槽位与账号按路径排序。
/// 不要求 brain 已存在，确保只留下 conversations 数据库的来源仍可被同步发现。
pub(super) fn session_roots() -> Vec<PathBuf> {
    let orca = orca_user_data_dir();
    let mut roots: Vec<_> = [
        orca.join("agy-sessions"),
        crate::config::get_home_dir().join(".gemini/sessions"),
    ]
    .iter()
    .flat_map(|base| sorted_subdirs(base))
    .filter(|slot| {
        // Orca 使用聊天 ID 的 SHA-256 前 32 位十六进制字符命名槽位，其他子目录不属于会话槽位。
        slot.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()))
    })
    .map(|slot| slot.join("brain"))
    .collect();
    roots.extend(crate::agy_config::session_roots());
    for profiles in [
        crate::config::get_app_config_dir().join("agy"),
        orca.join("antigravity-profiles"),
    ] {
        roots.extend(
            sorted_subdirs(&profiles)
                .into_iter()
                .map(|profile| profile.join("antigravity-cli/brain")),
        );
    }
    roots
}

/// 使用 Electron 默认的 Orca 用户数据目录，同时与项目的测试主目录覆盖保持一致。
///
/// dirs 不识别 CC_SWITCH_TEST_HOME；显式覆盖或测试构建时必须从隔离主目录推导，
/// 避免读取真实用户目录。正常运行则沿用系统配置目录，包括 Linux 的 XDG 配置。
fn orca_user_data_dir() -> PathBuf {
    let home = crate::config::get_home_dir();
    let isolated = cfg!(test)
        || std::env::var("CC_SWITCH_TEST_HOME").is_ok_and(|value| !value.trim().is_empty());
    let app_data = if isolated { None } else { dirs::config_dir() }.unwrap_or_else(|| {
        home.join(match std::env::consts::OS {
            "macos" => "Library/Application Support",
            "windows" => "AppData/Roaming",
            _ => ".config",
        })
    });
    app_data.join("orca")
}

/// 只读枚举实际子目录并按路径排序；缺失或不可读目录保持现有发现逻辑的跳过语义。
fn sorted_subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    dirs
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
        for entry in fs::read_dir(root).into_iter().flatten().flatten() {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// 即使系统应用数据变量指向别处，测试仍只发现隔离主目录内的合法槽位与账号。
    #[test]
    #[serial_test::serial]
    fn session_roots_sort_orca_slots_before_native_and_ignore_non_hex_names() {
        let home = crate::test_support::TestHome::new();
        let ambient = tempfile::tempdir().unwrap();
        let _env = crate::test_support::EnvVars::new()
            .set("XDG_CONFIG_HOME", ambient.path())
            .set("APPDATA", ambient.path());
        let orca = home.path().join(match std::env::consts::OS {
            "macos" => "Library/Application Support/orca",
            "windows" => "AppData/Roaming/orca",
            _ => ".config/orca",
        });
        let slots = orca.join("agy-sessions");
        let fallback = home.path().join(".gemini/sessions");
        let profiles = crate::config::get_app_config_dir().join("agy");
        let accounts = orca.join("antigravity-profiles");
        let first = "0123456789abcdef0123456789abcdef";
        let last = "fedcba9876543210fedcba9876543210";
        let uppercase = "ABCDEF0123456789ABCDEF0123456789";
        // 倒序创建，避免把文件系统恰好返回的顺序误当成代码保证的排序。
        for base in [&slots, &fallback] {
            for name in [
                last,
                first,
                "notes",
                "0123456789abcdef0123456789abcde",
                "0123456789abcdef0123456789abcdef0",
                "g123456789abcdef0123456789abcdef",
            ] {
                fs::create_dir_all(base.join(name)).unwrap();
            }
        }
        fs::create_dir_all(fallback.join(uppercase)).unwrap();
        // 合法名字的普通文件也不是槽位；槽位本身则无需已有 brain，以覆盖纯 DB 来源。
        fs::write(slots.join(uppercase), "not a directory").unwrap();
        for base in [&profiles, &accounts] {
            for name in ["z-account", "a-account"] {
                fs::create_dir_all(base.join(name)).unwrap();
            }
        }
        let mut expected = vec![
            slots.join(first).join("brain"),
            slots.join(last).join("brain"),
            fallback.join(first).join("brain"),
            fallback.join(uppercase).join("brain"),
            fallback.join(last).join("brain"),
        ];
        expected.extend(crate::agy_config::session_roots());
        for base in [&profiles, &accounts] {
            for name in ["a-account", "z-account"] {
                expected.push(base.join(name).join("antigravity-cli/brain"));
            }
        }
        assert_eq!(session_roots(), expected);
        assert!(session_roots()
            .iter()
            .all(|root| root.starts_with(home.path())));
    }
}
