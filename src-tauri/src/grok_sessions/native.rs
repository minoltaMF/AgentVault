//! Grok Build agent-host: ordered prompt references, never an enumeration of all blobs.
//! SQL and fixtures adapted from ay-bh/chat-history 5120a126b4b6e59f5a67c831346c1747b87e3378
//! (MIT, Copyright (c) 2026 Ayush Bhardwaj). See THIRD_PARTY_NOTICES.md.
use crate::{
    cursor_agent_store,
    cursor_sessions::PreviewWriter,
    error::{ensure_not_cancelled, AppError, AppResult},
    models::PreviewEvent,
    readonly_source,
};
use rusqlite::types::ValueRef;
use serde_json::Value;
use std::{path::Path, sync::atomic::AtomicBool};

fn invalid(reason: &str) -> AppError {
    AppError::Other(format!("Grok Build Agents 会话无法完整读取，{reason}"))
}

fn bytes(value: ValueRef<'_>) -> AppResult<&[u8]> {
    match value {
        ValueRef::Text(data) | ValueRef::Blob(data) => Ok(data),
        _ => Err(invalid("缺少有效的记录内容")),
    }
}

pub(super) fn is_child(root: &Path, id: &str) -> AppResult<bool> {
    let registry = root.join("agent-host-daemon/data.sqlite");
    match std::fs::symlink_metadata(&registry) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let db = readonly_source::open_db(root, &registry)?;
    let mut query = db.prepare(
        "SELECT value FROM ItemTable
         WHERE key >= 'agentHostDaemon:subagentChild:' AND key < 'agentHostDaemon:subagentChild;'",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let child: String = serde_json::from_slice(bytes(row.get_ref(0)?)?)?;
        if child.trim().is_empty() {
            return Err(invalid("子会话登记信息无效"));
        }
        if child.eq_ignore_ascii_case(id) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn decode(data: &[u8]) -> AppResult<Value> {
    // Some host builds frame JSON with a four-byte byte count. Never search
    // arbitrary binary blobs for an embedded object or accept a truncated frame.
    let payload = data
        .split_first_chunk::<4>()
        .and_then(|(header, payload)| {
            let len = u32::try_from(payload.len()).ok()?;
            (u32::from_le_bytes(*header) == len || u32::from_be_bytes(*header) == len)
                .then_some(payload)
        })
        .unwrap_or(data);
    serde_json::from_slice(payload).map_err(|_| invalid("消息格式或长度无效"))
}

// Agent-host represents environmental context and completion notices as
// synthetic user messages. Do not let them become titles or search results.
fn user_text(text: &mut String) -> bool {
    let raw = text.trim();
    let mut rest = raw;
    while let Some(after) = rest.strip_prefix("<timestamp>") {
        let Some((_, tail)) = after.split_once("</timestamp>") else {
            break;
        };
        rest = tail.trim_start();
    }
    let injected = [
        "user_info",
        "environment_context",
        "additional_data",
        "mcp_file_system",
        "mcp_meta_tools",
        "mcp_server_catalog",
        "system_notification",
        "conversation_summary",
        "rules",
        "attached_files",
        "image_files",
        "uploaded_documents",
    ];
    let mut context = false;
    while let Some((tag, after)) = rest.strip_prefix('<').and_then(|v| v.split_once('>')) {
        if !injected.contains(&tag) {
            break;
        }
        let Some((_, tail)) = after.split_once(&format!("</{tag}>")) else {
            break;
        };
        rest = tail.trim_start();
        context = true;
    }
    if let Some(query) = rest.strip_prefix("<user_query>") {
        if let Some((body, tail)) = query.rsplit_once("</user_query>") {
            if tail.trim().is_empty() || tail.trim().starts_with("<timestamp>") {
                *text = body.trim().to_owned();
                return !text.is_empty();
            }
        }
    }
    if rest.is_empty()
        || rest.starts_with("Your conversation was summarized due to context constraints.")
        || rest.starts_with("[Previous conversation summary]:")
        || (context && rest.starts_with("If the available MCP tools do not fully support"))
    {
        return false;
    }
    if !context && rest != raw {
        *text = rest.to_owned();
    }
    true
}

pub(super) fn normalize_user_content(content: &mut Value) -> bool {
    match content {
        Value::String(text) => user_text(text),
        Value::Array(parts) => {
            parts.retain_mut(|part| {
                if part["type"] == "text" {
                    if let Value::String(text) = &mut part["text"] {
                        return user_text(text);
                    }
                }
                true
            });
            !parts.is_empty()
        }
        _ => false,
    }
}

fn prepare_message(message: &mut Value) -> AppResult<bool> {
    let user = match message["role"].as_str() {
        Some("system") => return Ok(false),
        Some("user") => true,
        Some("assistant" | "tool") => false,
        _ => return Err(invalid("未知消息角色")),
    };
    match &message["content"] {
        Value::String(_) => {}
        Value::Array(parts) => {
            for part in parts {
                match part["type"].as_str() {
                    Some("text") if part["text"].is_string() => {}
                    Some("tool-call" | "tool-result" | "reasoning" | "image" | "file") => {}
                    _ => return Err(invalid("未知消息块格式")),
                }
            }
        }
        _ => return Err(invalid("消息正文格式无效")),
    }
    Ok(!user || normalize_user_content(&mut message["content"]))
}
pub(super) fn events(
    root: &Path,
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> AppResult<Vec<PreviewEvent>> {
    ensure_not_cancelled(cancel)?;
    let db = readonly_source::open_db(root, path)?;
    // A missing reference must be visible to the reader. An inner join would
    // silently drop it, presenting a discontinuous conversation as complete.
    let mut query = db.prepare(
        "SELECT p.key, p.value, b.value FROM cursorDiskKV p
         LEFT JOIN cursorDiskKV b ON b.key = 'agentKv:blob:' || lower(hex(p.value))
         WHERE p.key >= 'agentHost:prompt:' AND p.key < 'agentHost:prompt;'
         ORDER BY p.key",
    )?;
    let mut rows = query.query([])?;
    let mut out = Vec::new();
    let mut writer = PreviewWriter::new(0, 0..usize::MAX, |event| out.push(event));
    let mut previous = None;
    loop {
        ensure_not_cancelled(cancel)?;
        let Some(row) = rows.next()? else { break };
        let key = row
            .get_ref(0)?
            .as_str()
            .map_err(|_| invalid("消息键无效"))?;
        let ordinal = key
            .strip_prefix("agentHost:prompt:")
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| invalid("消息序号无效"))?;
        if previous.is_some_and(|n| n >= ordinal) {
            return Err(invalid("消息序号重复或顺序异常"));
        }
        previous = Some(ordinal);
        let ValueRef::Blob(pointer) = row.get_ref(1)? else {
            return Err(invalid("消息指针不是二进制值"));
        };
        if pointer.len() != 32 {
            return Err(invalid("消息指针长度无效"));
        }
        let mut message = decode(bytes(row.get_ref(2)?)?)?;
        if prepare_message(&mut message)? {
            cursor_agent_store::push_message_events(&mut writer, &hex::encode(pointer), &message);
        }
    }
    if out.is_empty() {
        return Err(invalid("未找到可读取的有序消息"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readonly_source::test_support::tempdir;
    use rusqlite::{params, Connection};
    use serde_json::json;

    fn prompt(db: &Connection, n: u8, message: Value, framed: bool) -> AppResult<()> {
        let pointer = [n; 32];
        let mut blob = serde_json::to_vec(&message)?;
        if framed {
            let size = (blob.len() as u32).to_le_bytes();
            blob.splice(..0, size);
        }
        db.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            params![format!("agentKv:blob:{}", hex::encode(pointer)), blob],
        )?;
        db.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            params![format!("agentHost:prompt:{n:012}"), &pointer[..]],
        )?;
        Ok(())
    }

    #[test]
    fn filter_host_injections_without_losing_the_question() {
        let mut parts = json!([
            {"type":"text","text":"<mcp_file_system>tools</mcp_file_system>"},
            {"type":"text","text":"<timestamp>now</timestamp><user_query>真实提问</user_query>"}
        ]);
        assert!(normalize_user_content(&mut parts));
        assert_eq!(parts, json!([{"type":"text","text":"真实提问"}]));
        assert!(!normalize_user_content(&mut json!(
            "<timestamp>now</timestamp><system_notification>done</system_notification>"
        )));
        let mut plain = json!("Explain <user_query>x</user_query>");
        assert!(normalize_user_content(&mut plain));
        assert_eq!(plain, "Explain <user_query>x</user_query>");
        let mut xml = json!("<rules>x</rules> is this valid XML?");
        assert!(normalize_user_content(&mut xml));
        assert_eq!(xml, "<rules>x</rules> is this valid XML?");
    }

    #[test]
    fn ordered_live_prompts_reject_incomplete_snapshots() -> AppResult<()> {
        let root = tempdir()?;
        let dir = root.path().join("agent-host-daemon/sessions/demo");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("session.sqlite");
        let db = Connection::open(&path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY, value BLOB);
             INSERT INTO cursorDiskKV VALUES ('agentKv:blob:orphan', 'not a message');",
        )?;
        assert!(events(root.path(), &path, None).is_err());
        prompt(
            &db,
            9,
            json!({"role":"assistant","content":[
                {"type":"reasoning","text":"internal"},{"type":"text","text":"answer"},
                {"type":"tool-call","toolName":"Read","toolCallId":"call"}
            ]}),
            true,
        )?;
        prompt(
            &db,
            0,
            json!({"role":"system","content":"environment"}),
            false,
        )?;
        prompt(
            &db,
            3,
            json!({"role":"user","content":[{"type":"text",
            "text":"<timestamp>now</timestamp><user_query>问题</user_query>"}]}),
            true,
        )?;
        let rows = events(root.path(), &path, None)?;
        assert_eq!(
            rows.iter().map(|e| e.role.as_str()).collect::<Vec<_>>(),
            ["user", "assistant", "tool_call"]
        );
        assert_eq!(rows[0].raw["message"]["content"][0]["text"], "问题");
        assert_eq!(rows[1].raw["message"]["content"][0]["text"], "answer");
        assert!(matches!(
            events(root.path(), &path, Some(&AtomicBool::new(true))),
            Err(AppError::Cancelled)
        ));
        prompt(
            &db,
            10,
            json!({"role":"tool","content":[
                {"type":"tool-result","toolCallId":"call","result":"done"}
            ]}),
            false,
        )?;
        assert_eq!(events(root.path(), &path, None)?[3].role, "tool_result");
        db.execute(
            "DELETE FROM cursorDiskKV WHERE key = ?1",
            [format!("agentKv:blob:{}", hex::encode([9; 32]))],
        )?;
        assert!(events(root.path(), &path, None).is_err());
        assert!(decode(b"\x01\0\0\0{}").is_err());
        Ok(())
    }

    #[test]
    fn child_registry_observes_wal_and_rejects_broken_entries() -> AppResult<()> {
        let root = tempdir()?;
        let daemon = root.path().join("agent-host-daemon");
        std::fs::create_dir(&daemon)?;
        assert!(!is_child(root.path(), "aBc")?);
        let db = Connection::open(daemon.join("data.sqlite"))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE ItemTable(key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO ItemTable VALUES ('agentHostDaemon:subagentChild:1', '\"AbC\"');",
        )?;
        assert!(is_child(root.path(), "aBc")?);
        assert!(!is_child(root.path(), "other")?);
        db.execute("UPDATE ItemTable SET value = 'invalid'", [])?;
        assert!(is_child(root.path(), "other").is_err());
        Ok(())
    }
}
