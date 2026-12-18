//! Grok Build Agents. Keep daemon sessions separate from legacy CLI updates.
//! Layout and test cases adapted from ay-bh/chat-history 5120a126 (MIT).
use super::{
    native, AppError, AppResult, AtomicBool, Path, PathBuf, PreviewEvent, SessionSummary, Value,
};
use crate::{error::ensure_not_cancelled, readonly_source as ro};
use std::{
    collections::HashMap,
    fs,
    io::BufRead,
    sync::{Mutex, OnceLock},
};

static REGISTERED: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();

pub(crate) fn is_db(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "session.sqlite")
}

pub(crate) fn id<'a>(root: &Path, path: &'a Path) -> Option<&'a str> {
    let relative = path.strip_prefix(root.join("agent-host-daemon")).ok()?;
    let mut parts = relative.iter().map(|p| p.to_str());
    let kind = parts.next()??;
    let id = match kind {
        "sessions" => {
            let id = parts.next()??;
            if parts.next()?? != "session.sqlite" {
                return None;
            }
            id
        }
        "projects" => {
            parts.next()??;
            if parts.next()?? != "agent-transcripts" {
                return None;
            }
            let id = parts.next()??;
            if parts.next()??.strip_suffix(".jsonl")? != id {
                return None;
            }
            id
        }
        _ => return None,
    };
    (parts.next().is_none()
        && !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(id)
}

fn invalid() -> AppError {
    AppError::Path("Grok Agents 来源、版本或会话标识无效，请重新扫描".into())
}

fn visible_meta(root: &Path, path: &Path) -> AppResult<Option<Value>> {
    let id = id(root, path).ok_or_else(invalid)?;
    ro::validate_file(root, path)?;
    if native::is_child(root, id)? {
        return Ok(None);
    }
    let dir = root.join("agent-host-daemon/sessions").join(id);
    let meta = dir.join("meta.json");
    // Allow transcript-only sessions, but never bypass a native visibility
    // or migration decision when an accompanying session directory exists.
    if !is_db(path) && !dir.try_exists()? {
        return Ok(Some(Value::Null));
    }
    ro::validate_file(root, &meta)?;
    let m: Value = serde_json::from_reader(fs::File::open(meta)?)?;
    if m["schemaVersion"] != 1 || m["sessionId"] != id {
        return Err(invalid());
    }
    match m["origin"].as_str() {
        Some("host-native" | "migrated-from-renderer-cas") if !super::hidden(&m) => Ok(Some(m)),
        Some("host-native" | "migrated-from-renderer-cas") => Ok(None),
        _ => Err(invalid()),
    }
}

fn transcript(path: &Path, cancel: Option<&AtomicBool>) -> AppResult<Vec<PreviewEvent>> {
    let mut out = Vec::new();
    for (i, line) in std::io::BufReader::new(fs::File::open(path)?)
        .lines()
        .enumerate()
    {
        ensure_not_cancelled(cancel)?;
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let mut row: Value = serde_json::from_str(&line)?;
        if row["type"] == "turn_ended" {
            continue;
        }
        let role = match row["role"].as_str() {
            Some("user") => "user",
            Some("assistant") => "assistant",
            Some("system") => continue,
            _ => {
                return Err(AppError::Other(format!(
                    "Grok Agents 转录第 {} 行角色未知",
                    i + 1
                )))
            }
        };
        if !row["message"]["content"].is_array() && !row["message"]["content"].is_string() {
            return Err(invalid());
        }
        row["message"]["role"] = role.into();
        row["type"] = role.into();
        if role == "user" && !native::normalize_user_content(&mut row["message"]["content"]) {
            continue;
        }
        out.push(crate::claude_sessions::build_preview_event(i, row));
    }
    if out.is_empty() {
        return Err(AppError::Other("Grok Agents 转录没有可识别的消息".into()));
    }
    Ok(out)
}

fn read(root: &Path, path: &Path, cancel: Option<&AtomicBool>) -> AppResult<Vec<PreviewEvent>> {
    if is_db(path) {
        native::events(root, path, cancel)
    } else {
        transcript(path, cancel)
    }
}

pub(crate) fn parse(
    root: &Path,
    path: &Path,
    cancel: Option<&AtomicBool>,
    metadata_only: bool,
) -> AppResult<Option<SessionSummary>> {
    Ok(parse_with_events(root, path, cancel, metadata_only, true)?.map(|(session, _)| session))
}

pub(crate) fn parse_with_events(
    root: &Path,
    path: &Path,
    cancel: Option<&AtomicBool>,
    metadata_only: bool,
    include_migrated: bool,
) -> AppResult<Option<(SessionSummary, Vec<PreviewEvent>)>> {
    ensure_not_cancelled(cancel)?;
    let Some(m) = visible_meta(root, path)? else {
        return Ok(None);
    };
    let migrated = m["origin"] == "migrated-from-renderer-cas";
    if migrated && !include_migrated {
        return Ok(None);
    }
    // Search projects the current WAL snapshot immediately after resolution.
    // A titled native session needs no second full body read for that step.
    let events = if metadata_only && m["title"].as_str().is_some_and(|s| !s.is_empty()) {
        Vec::new()
    } else {
        read(root, path, cancel)?
    };
    let stat = fs::metadata(path)?;
    let modified = stat
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let created = m["createdAtMs"]
        .as_i64()
        .map(|t| t / 1000)
        .unwrap_or(modified);
    let mut session = ro::summary(
        "grok",
        id(root, path).ok_or_else(invalid)?.into(),
        path.to_string_lossy().into_owned(),
        m["workspacePaths"][0].as_str().unwrap_or_default().into(),
        m["title"].as_str().unwrap_or_default().into(),
        created,
        m["updatedAtMs"]
            .as_i64()
            .map(|t| t / 1000)
            .unwrap_or(modified),
        &events,
        stat.len(),
    );
    session.source = Some(
        if is_db(path) && migrated {
            "agent-migrated"
        } else if is_db(path) {
            "agent-host"
        } else {
            "agent-transcript"
        }
        .into(),
    );
    REGISTERED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(path.into(), root.into());
    Ok(Some((session, events)))
}

pub(super) fn root(path: &Path) -> AppResult<PathBuf> {
    let root = REGISTERED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .cloned()
        .ok_or_else(invalid)?;
    if visible_meta(&root, path)?.is_none() {
        return Err(invalid());
    }
    Ok(root)
}
pub(super) fn events(path: &Path, cancel: Option<&AtomicBool>) -> AppResult<Vec<PreviewEvent>> {
    read(&root(path)?, path, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grok_mirror_requires_exact_layout_registration_and_live_visibility() -> AppResult<()> {
        let temp = ro::test_support::tempdir()?;
        let root = temp.path();
        let dir = root.join("agent-host-daemon/projects/project/agent-transcripts/ab");
        fs::create_dir_all(&dir)?;
        let path = dir.join("ab.jsonl");
        let line =
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"answer"}]}}"#;
        fs::write(&path, format!("{line}\n{{\"type\":\"turn_ended\"}}\n"))?;
        assert!(events(&path, None).is_err());
        assert!(id(root, &dir.join("other.jsonl")).is_none());
        assert!(id(root, &dir.join("subagents/ab.jsonl")).is_none());
        assert!(parse(root, &path, Some(&AtomicBool::new(true)), false).is_err());
        assert!(parse(root, &path, None, false)?.is_some());
        assert_eq!(events(&path, None)?.len(), 1);
        let native = root.join("agent-host-daemon/sessions/ab");
        fs::create_dir_all(&native)?;
        let meta = native.join("meta.json");
        fs::write(
            &meta,
            r#"{"schemaVersion":1,"sessionId":"other","origin":"host-native"}"#,
        )?;
        assert!(events(&path, None).is_err());
        fs::write(
            &meta,
            r#"{"schemaVersion":1,"sessionId":"ab","origin":"host-native","hidden":true}"#,
        )?;
        assert!(events(&path, None).is_err());
        assert!(parse(root, &path, None, false)?.is_none());
        Ok(())
    }
}
