//! Strict Composer input for migration audits. Unlike an interactive preview,
//! a missing bubble cannot be replaced by its (possibly truncated) header.
use crate::{
    cursor_sessions::{self, PreviewWriter, PREVIEW_VALUE_SQL},
    error::{ensure_not_cancelled, AppError, AppResult},
    models::PreviewEvent,
    readonly_source,
};
use rusqlite::{types::ValueRef, Connection};
use serde_json::Value;
use std::{path::Path, sync::atomic::AtomicBool};

pub(super) fn open(root: &Path) -> AppResult<Connection> {
    // The first SELECT pins the same WAL snapshot for discovery and comparisons.
    readonly_source::open_db(root, &cursor_sessions::state_db_path(root))
}

fn invalid() -> AppError {
    AppError::Other("旧版 Cursor 会话索引或气泡不完整，无法核验".into())
}

fn bytes(value: ValueRef<'_>) -> AppResult<&[u8]> {
    match value {
        ValueRef::Text(data) | ValueRef::Blob(data) => Ok(data),
        _ => Err(invalid()),
    }
}

pub(super) fn ids(db: &Connection, cancel: &AtomicBool) -> AppResult<(Vec<String>, Vec<String>)> {
    ensure_not_cancelled(Some(cancel))?;
    let mut query =
        db.prepare("SELECT composerId, value FROM composerHeaders WHERE coalesce(isSubagent,0)=0")?;
    let mut rows = query.query([])?;
    let mut ids = Vec::new();
    let mut damaged = Vec::new();
    while let Some(row) = rows.next()? {
        ensure_not_cancelled(Some(cancel))?;
        let id: String = row.get(0)?;
        if id.trim().is_empty() {
            continue;
        }
        let Some(header) = bytes(row.get_ref(1)?)
            .ok()
            .and_then(|data| serde_json::from_slice::<Value>(data).ok())
            .filter(Value::is_object)
        else {
            damaged.push(id);
            continue;
        };
        if header["isSubagent"] == true || header["isDraft"] == true {
            continue;
        }
        ids.push(id);
    }
    Ok((ids, damaged))
}

pub(super) fn events(
    db: &Connection,
    id: &str,
    cancel: &AtomicBool,
) -> AppResult<Vec<PreviewEvent>> {
    ensure_not_cancelled(Some(cancel))?;
    let mut query = db.prepare(PREVIEW_VALUE_SQL)?;
    let order = {
        let mut rows = query.query([format!("composerData:{id}")])?;
        let raw = bytes(rows.next()?.ok_or_else(invalid)?.get_ref(0)?)?;
        cursor_sessions::preview_bubble_order(id, Some(raw))?
    };
    if order.is_empty() {
        return Err(invalid());
    }
    let mut events = Vec::new();
    let mut writer = PreviewWriter::new(0, 0..usize::MAX, |event| events.push(event));
    for entry in order {
        ensure_not_cancelled(Some(cancel))?;
        let key = entry.key(id);
        if key.ends_with(':') {
            return Err(invalid());
        }
        let mut rows = query.query([&key])?;
        let raw = bytes(rows.next()?.ok_or_else(invalid)?.get_ref(0)?)?;
        let bubble: Value = serde_json::from_slice(raw)?;
        if !matches!(bubble["type"].as_i64(), Some(1 | 2))
            || bubble.get("bubbleId").is_some_and(|v| {
                v.as_str()
                    .is_none_or(|b| format!("bubbleId:{id}:{b}") != key)
            })
            || (!bubble["text"].is_null() && !bubble["text"].is_string())
        {
            return Err(invalid());
        }
        drop(bubble);
        let before = writer.next_index();
        cursor_sessions::project_bubble(Some(raw), &entry, &mut writer);
        if writer.next_index() == before {
            return Err(invalid());
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readonly_source::test_support::tempdir;

    #[test]
    fn grok_legacy_reads_one_snapshot_and_never_uses_a_preview_as_evidence() -> AppResult<()> {
        let dir = tempdir()?;
        let root = dir.path();
        let path = cursor_sessions::state_db_path(root);
        std::fs::create_dir_all(path.parent().unwrap())?;
        assert!(open(root).is_err());
        assert!(!path.exists());
        let db = Connection::open(path)?;
        db.execute_batch(r#"PRAGMA journal_mode=WAL;
            CREATE TABLE composerHeaders(composerId TEXT PRIMARY KEY, isSubagent INTEGER, value TEXT);
            CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY, value BLOB);
            INSERT INTO composerHeaders VALUES
                ('Parent',NULL,'{"name":"main"}'), ('sub',1,'{}'),
                ('other',0,'{"isSubagent":true}'), ('blank',0,'{"isDraft":true}');
            INSERT INTO cursorDiskKV VALUES
                ('composerData:Parent','{"fullConversationHeadersOnly":[{"bubbleId":"a","type":1,"grouping":{"textPreview":"preview"}},{"bubbleId":"b","type":2}]}'),
                ('bubbleId:Parent:b',CAST('{"type":2,"text":"response"}' AS BLOB)),
                ('bubbleId:Parent:a','{"type":1,"text":"<user_query>original</user_query>"}');"#)?;
        let cancel = AtomicBool::new(false);
        let reader = open(root)?;
        assert_eq!(ids(&reader, &cancel)?.0, ["Parent"]);
        assert!(reader.execute("DELETE FROM composerHeaders", []).is_err());
        db.execute("DELETE FROM cursorDiskKV WHERE key='bubbleId:Parent:a'", [])?;
        let old = events(&reader, "Parent", &cancel)?;
        assert_eq!(old.len(), 2);
        assert_eq!(crate::rollout::preview_event_text(&old[0]), "original");
        assert_eq!(crate::rollout::preview_event_text(&old[1]), "response");
        assert!(events(&open(root)?, "Parent", &cancel).is_err());
        for raw in [
            "not JSON",
            "{}",
            r#"{"type":1,"text":"x","bubbleId":"wrong"}"#,
            r#"{"type":1,"text":""}"#,
        ] {
            db.execute(
                "INSERT OR REPLACE INTO cursorDiskKV VALUES ('bubbleId:Parent:a',?1)",
                [raw],
            )?;
            assert!(events(&open(root)?, "Parent", &cancel).is_err());
        }
        let stop = AtomicBool::new(true);
        assert!(matches!(ids(&reader, &stop), Err(AppError::Cancelled)));
        assert!(matches!(
            events(&reader, "Parent", &stop),
            Err(AppError::Cancelled)
        ));
        Ok(())
    }
}
