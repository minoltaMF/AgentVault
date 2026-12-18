//! Compare ordered, visible dialogue only. A shared title, workspace, timestamp
//! or import ledger entry is never proof of a shared conversation.
use super::legacy;
use crate::{
    error::{ensure_not_cancelled, AppError, AppResult},
    models::{PreviewEvent, SessionSummary},
    rollout::{preview_event_is_conversation, preview_event_text},
};
use serde::Serialize;
use std::{collections::BTreeMap, path::Path, sync::atomic::AtomicBool};

#[derive(Clone, Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Duplicate,
    Continued,
    Shorter,
    Diverged,
    OldOnly,
    Unmatched,
    Unverified,
}

#[derive(Clone, Serialize)]
pub struct Entry {
    pub id: String,
    pub status: Status,
    pub old_messages: Option<usize>,
    pub new_messages: Option<usize>,
    pub added: Option<usize>,
    pub path: Option<String>,
}

impl Entry {
    fn unknown(id: &str) -> Self {
        Self {
            id: id.into(),
            status: Status::Unverified,
            old_messages: None,
            new_messages: None,
            added: None,
            path: None,
        }
    }
}

// Keep only references to this session's dialogue. Do not put text or hashes
// in a report or persist copies in the search index.
fn dialogue(events: &[PreviewEvent]) -> Vec<&PreviewEvent> {
    events
        .iter()
        .filter(|e| preview_event_is_conversation(e))
        .collect()
}

fn compare(old: &[&PreviewEvent], new: &[&PreviewEvent], cancel: &AtomicBool) -> AppResult<Status> {
    if old.is_empty() || new.is_empty() {
        return Ok(Status::Unverified);
    }
    for (a, b) in old.iter().zip(new) {
        ensure_not_cancelled(Some(cancel))?;
        let left = preview_event_text(a);
        let right = preview_event_text(b);
        if left.trim().is_empty() || right.trim().is_empty() {
            return Ok(Status::Unverified);
        }
        if a.role != b.role || left != right {
            return Ok(Status::Diverged);
        }
    }
    Ok(match old.len().cmp(&new.len()) {
        std::cmp::Ordering::Equal => Status::Duplicate,
        std::cmp::Ordering::Less => Status::Continued,
        std::cmp::Ordering::Greater => Status::Shorter,
    })
}

#[derive(Default)]
pub(crate) struct Audit {
    db: Option<rusqlite::Connection>,
    // None means the old store has ambiguous case variants of the same ID.
    old: BTreeMap<String, Option<String>>,
    report: BTreeMap<String, Entry>,
}

impl Audit {
    pub fn open(root: &Path, cancel: &AtomicBool) -> AppResult<Self> {
        let db = legacy::open(root)?;
        let mut old = BTreeMap::new();
        let (ids, damaged) = legacy::ids(&db, cancel)?;
        for id in ids {
            old.entry(id.to_ascii_lowercase())
                .and_modify(|v| *v = None)
                .or_insert(Some(id));
        }
        for id in damaged {
            old.insert(id.to_ascii_lowercase(), None);
        }
        Ok(Self {
            db: Some(db),
            old,
            report: BTreeMap::new(),
        })
    }

    pub fn exclude(&mut self, id: &str) {
        self.old.remove(&id.to_ascii_lowercase());
    }

    pub fn failed(&mut self, id: &str) {
        let key = id.to_ascii_lowercase();
        self.report.entry(key).or_insert_with(|| Entry::unknown(id));
    }

    pub fn observe(
        &mut self,
        session: &SessionSummary,
        events: &[PreviewEvent],
        cancel: &AtomicBool,
    ) -> AppResult<()> {
        ensure_not_cancelled(Some(cancel))?;
        let key = session.id.to_ascii_lowercase();
        let old_id = self.old.get(&key);
        if old_id.is_none()
            && session.source.as_deref() != Some("agent-migrated")
            && !self.report.contains_key(&key)
        {
            return Ok(());
        }
        let mut entry = Entry::unknown(&session.id);
        entry.path = Some(session.rollout_path.clone());
        let new = dialogue(events);
        entry.new_messages = Some(new.len());
        // A partial mirror cannot establish equality or the size of a suffix.
        if session.source.as_deref() != Some("agent-transcript") {
            match (&self.db, old_id) {
                (Some(db), Some(Some(id))) => match legacy::events(db, id, cancel) {
                    Ok(events) => {
                        let old = dialogue(&events);
                        entry.old_messages = Some(old.len());
                        entry.status = compare(&old, &new, cancel)?;
                        if entry.status == Status::Continued {
                            entry.added = Some(new.len() - old.len());
                        }
                    }
                    Err(AppError::Cancelled) => return Err(AppError::Cancelled),
                    Err(_) => {}
                },
                (Some(_), None) => entry.status = Status::Unmatched,
                _ => {}
            }
        }
        self.report.insert(key, entry);
        Ok(())
    }

    pub fn finish(mut self, complete: bool) -> Vec<Entry> {
        for (key, id) in self.old {
            self.report.entry(key.clone()).or_insert_with(|| {
                let mut entry = Entry::unknown(id.as_deref().unwrap_or(&key));
                if id.is_some() && complete {
                    entry.status = Status::OldOnly;
                }
                entry
            });
        }
        self.report.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readonly_source::test_support::tempdir;
    use rusqlite::{params, Connection};
    use serde_json::json;
    use std::fs;

    fn user(role: &str, text: &str) -> PreviewEvent {
        crate::claude_sessions::build_preview_event(
            0,
            json!({"type":role,"message":{"role":role,"content":text}}),
        )
    }

    #[test]
    fn grok_comparison_requires_exact_role_order_and_complete_prefix() -> AppResult<()> {
        let cancel = AtomicBool::new(false);
        let q = user("user", "same");
        let a = user("assistant", "same");
        let b = user("assistant", "sAme");
        let longer = user("assistant", "same again");
        let old = [&q, &a];
        assert_eq!(compare(&old, &old, &cancel)?, Status::Duplicate);
        assert_eq!(
            compare(&old, &[&q, &a, &longer], &cancel)?,
            Status::Continued
        );
        assert_eq!(compare(&old, &[&q], &cancel)?, Status::Shorter);
        for other in [[&a, &q], [&q, &b], [&q, &longer]] {
            assert_eq!(compare(&old, &other, &cancel)?, Status::Diverged);
        }
        assert_eq!(compare(&[], &old, &cancel)?, Status::Unverified);
        assert!(matches!(
            compare(&old, &old, &AtomicBool::new(true)),
            Err(AppError::Cancelled)
        ));
        Ok(())
    }

    #[test]
    fn grok_reconciliation_isolates_unknowns_and_counts_only_continuation_text() -> AppResult<()> {
        let temp = tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("globalStorage"))?;
        let db = Connection::open(crate::cursor_sessions::state_db_path(root))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
        CREATE TABLE composerHeaders(composerId TEXT PRIMARY KEY,isSubagent INTEGER,value TEXT);
        CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY,value BLOB);",
        )?;
        for id in [
            "match",
            "old",
            "broken",
            "unknown",
            "ambiguous",
            "AMBIGUOUS",
            "mirror",
        ] {
            db.execute(
                "INSERT INTO composerHeaders VALUES(?1,0,?2)",
                params![
                    id,
                    if id == "unknown" {
                        "{"
                    } else {
                        r#"{"name":"identical title"}"#
                    }
                ],
            )?;
            db.execute(
                "INSERT INTO cursorDiskKV VALUES(?1,?2)",
                params![
                    format!("composerData:{id}"),
                    r#"{"fullConversationHeadersOnly":[{"bubbleId":"a","type":1}]}"#
                ],
            )?;
            if id != "broken" {
                db.execute(
                    "INSERT INTO cursorDiskKV VALUES(?1,?2)",
                    params![
                        format!("bubbleId:{id}:a"),
                        r#"{"type":1,"text":"private question"}"#
                    ],
                )?;
            }
        }
        let cancel = AtomicBool::new(false);
        let mut audit = Audit::open(root, &cancel)?;
        let events = [
            user("user", "private question"),
            user("tool_call", "ignore"),
            user("assistant", "private answer"),
        ];
        for id in [
            "MATCH",
            "broken",
            "unknown",
            "ambiguous",
            "mirror",
            "new",
            "independent",
        ] {
            let mut s = crate::readonly_source::summary(
                "grok",
                id.into(),
                format!("/test/{id}"),
                String::new(),
                "identical title".into(),
                0,
                0,
                &events,
                0,
            );
            s.source = Some(
                match id {
                    "mirror" => "agent-transcript",
                    "independent" => "agent-host",
                    _ => "agent-migrated",
                }
                .into(),
            );
            audit.observe(&s, &events, &cancel)?;
        }
        let rows = audit.finish(true);
        assert_eq!(rows.len(), 7);
        let get = |id: &str| rows.iter().find(|e| e.id == id).unwrap();
        assert_eq!(get("MATCH").status, Status::Continued);
        assert_eq!(get("MATCH").added, Some(1));
        assert_eq!(get("MATCH").new_messages, Some(2));
        assert_eq!(get("old").status, Status::OldOnly);
        assert_eq!(get("new").status, Status::Unmatched);
        for id in ["broken", "unknown", "ambiguous", "mirror"] {
            assert_eq!(get(id).status, Status::Unverified);
            assert!(get(id).added.is_none());
        }
        assert!(!serde_json::to_string(&rows)?.contains("private"));
        assert!(Audit::open(root, &cancel)?
            .finish(false)
            .iter()
            .all(|r| r.status == Status::Unverified));
        Ok(())
    }
}
