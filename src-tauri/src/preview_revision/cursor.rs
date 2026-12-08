//! Reuse Cursor projections after checking their inputs in a fresh SQLite read
//! transaction. The cache owns no live connections or transactions.

use super::{events_revision, expect_revision, open_database, GuardedPreview};
use crate::cursor_agent_store;
use crate::cursor_sessions;
use crate::error::AppResult;
use crate::models::PreviewEvent;
use rusqlite::{types::ValueRef, Connection, OptionalExtension};
use serde_json::Value;
use std::collections::VecDeque;
use std::mem::size_of;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

const CACHE_BYTES: usize = 64 * 1024 * 1024;
const CACHE_SESSIONS: usize = 4;
static CACHE: Mutex<SessionCache> = Mutex::new(SessionCache {
    entries: VecDeque::new(),
    readers: Vec::new(),
});

#[derive(PartialEq, Eq)]
enum Store {
    Composer,
    Agent(Option<String>),
}

struct RecordedRow {
    key: String,
    bytes: Option<Vec<u8>>,
}

struct RowRecorder {
    rows: Option<Vec<RecordedRow>>,
    bytes: usize,
}

impl RowRecorder {
    fn new() -> Self {
        Self {
            rows: Some(Vec::new()),
            bytes: 0,
        }
    }

    fn record(&mut self, key: String, bytes: Option<Vec<u8>>) {
        if let Some(rows) = self.rows.as_mut() {
            self.bytes += key.capacity() + bytes.as_ref().map_or(0, Vec::capacity);
            rows.push(RecordedRow { key, bytes });
            if self.total_bytes() > CACHE_BYTES {
                self.rows = None;
            }
        }
    }

    fn total_bytes(&self) -> usize {
        self.bytes
            + self
                .rows
                .as_ref()
                .map_or(0, |rows| rows.capacity() * size_of::<RecordedRow>())
    }
}

struct Snapshot {
    revision: String,
    events: Vec<PreviewEvent>,
}

struct CacheEntry {
    locator: String,
    store: Store,
    rows: Vec<RecordedRow>,
    snapshot: Arc<Snapshot>,
    bytes: usize,
}

impl CacheEntry {
    fn matches(&self, connection: &Connection, store: &Store) -> AppResult<bool> {
        // The CLI header is resolved again in the same transaction as the blobs.
        // The Composer index is itself the first recorded key.
        if &self.store != store {
            return Ok(false);
        }
        if self.rows.is_empty() {
            return Ok(true);
        }
        let sql = match store {
            Store::Composer => cursor_sessions::PREVIEW_VALUE_SQL,
            Store::Agent(_) => cursor_agent_store::PREVIEW_BLOB_SQL,
        };
        let mut statement = connection.prepare(sql)?;
        for input in &self.rows {
            let expected = input.bytes.as_deref();
            let matches = statement
                .query_row([&input.key], |row| {
                    let current = match (store, row.get_ref(0)?) {
                        (_, ValueRef::Blob(bytes)) | (Store::Composer, ValueRef::Text(bytes)) => {
                            Some(bytes)
                        }
                        (Store::Composer, _) => None,
                        // The CLI reader requires BLOBs. A type change must use
                        // that reader's error path rather than accept a cache hit.
                        (Store::Agent(_), _) => return Ok(false),
                    };
                    Ok(current == expected)
                })
                .optional()?
                .unwrap_or(expected.is_none());
            if !matches {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Default)]
struct SessionCache {
    entries: VecDeque<Arc<CacheEntry>>,
    readers: Vec<(String, Weak<Mutex<()>>)>,
}

impl SessionCache {
    fn reader_for(&mut self, locator: &str) -> Arc<Mutex<()>> {
        self.readers.retain(|(_, reader)| reader.strong_count() > 0);
        if let Some(reader) = self
            .readers
            .iter()
            .find(|(key, _)| key == locator)
            .and_then(|(_, reader)| reader.upgrade())
        {
            return reader;
        }
        let reader = Arc::new(Mutex::new(()));
        self.readers
            .push((locator.to_owned(), Arc::downgrade(&reader)));
        reader
    }

    fn get(&mut self, locator: &str) -> Option<Arc<CacheEntry>> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.locator == locator)?;
        let entry = self.entries.remove(index)?;
        self.entries.push_back(Arc::clone(&entry));
        Some(entry)
    }

    fn forget(&mut self, locator: &str) {
        self.entries.retain(|entry| entry.locator != locator);
    }

    fn insert(&mut self, entry: CacheEntry) {
        self.forget(&entry.locator);
        self.entries.push_back(Arc::new(entry));
        while self.entries.len() > CACHE_SESSIONS
            || self.entries.iter().map(|entry| entry.bytes).sum::<usize>() > CACHE_BYTES
        {
            self.entries.pop_front();
        }
    }
}

// Account for retained strings and vectors plus an estimate of serde_json map
// allocations. In-flight projections and SQLite's page cache are separate.
fn json_heap_bytes(value: &Value) -> usize {
    match value {
        Value::String(value) => value.capacity(),
        Value::Array(items) => {
            items.capacity() * size_of::<Value>() + items.iter().map(json_heap_bytes).sum::<usize>()
        }
        Value::Object(fields) => {
            let map_entry_bytes = 2 * (size_of::<(String, Value)>() + size_of::<usize>());
            fields.len() * map_entry_bytes
                + fields
                    .iter()
                    .map(|(key, value)| key.capacity() + json_heap_bytes(value))
                    .sum::<usize>()
        }
        _ => 0,
    }
}

fn cache_cost(
    locator: &str,
    store: &Store,
    recorded: &RowRecorder,
    snapshot: &Snapshot,
) -> Option<usize> {
    recorded.rows.as_ref()?;
    let mut bytes = size_of::<CacheEntry>()
        + size_of::<Snapshot>()
        + locator.len()
        + recorded.total_bytes()
        + snapshot.revision.capacity()
        + snapshot.events.capacity() * size_of::<PreviewEvent>();
    if let Store::Agent(Some(root)) = store {
        bytes += root.capacity();
    }
    for event in &snapshot.events {
        bytes += event.timestamp.capacity()
            + event.role.capacity()
            + event.kind.capacity()
            + event.text_summary.capacity()
            + json_heap_bytes(&event.raw);
        if bytes > CACHE_BYTES {
            return None;
        }
    }
    (bytes <= CACHE_BYTES).then_some(bytes)
}

fn snapshot(cache: &Mutex<SessionCache>, locator_value: &str) -> AppResult<Arc<Snapshot>> {
    let locator = cursor_sessions::decode_locator(locator_value)?;
    // First page and timeline can arrive together. Build the snapshot once per
    // locator and let the next request validate it in its own transaction.
    let reader = cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .reader_for(locator_value);
    let _request = reader.lock().unwrap_or_else(|error| error.into_inner());
    let path = Path::new(&locator.path);
    let connection = if locator.is_agent() {
        open_database(&cursor_agent_store::store_path(path))?
    } else {
        open_database(path)?
    };
    let store = if locator.is_agent() {
        Store::Agent(cursor_agent_store::preview_root_id(&connection)?)
    } else {
        Store::Composer
    };

    let previous = cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(locator_value);
    if let Some(previous) = previous {
        if previous.matches(&connection, &store)? {
            return Ok(Arc::clone(&previous.snapshot));
        }
        cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .forget(locator_value);
    }

    let mut recorded = RowRecorder::new();
    let record = |key, bytes| recorded.record(key, bytes);
    let events = match &store {
        Store::Composer => {
            cursor_sessions::load_composer_events_guarded(&connection, &locator.session, record)?
        }
        Store::Agent(root) => cursor_agent_store::load_preview_events_from_connection(
            &connection,
            root.as_deref(),
            record,
        )?,
    };
    // Release the read transaction before CPU work on the consistent result.
    drop(connection);
    let revision = events_revision("cursor", locator_value, &events)?;
    let snapshot = Arc::new(Snapshot { revision, events });
    if let (Some(bytes), Some(rows)) = (
        cache_cost(locator_value, &store, &recorded, &snapshot),
        recorded.rows,
    ) {
        let entry = CacheEntry {
            locator: locator_value.to_owned(),
            store,
            rows,
            snapshot: Arc::clone(&snapshot),
            bytes,
        };
        cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(entry);
    }
    Ok(snapshot)
}

pub(super) fn read<T>(
    locator: &str,
    expected: Option<&str>,
    project: impl FnOnce(&[PreviewEvent]) -> T,
) -> AppResult<GuardedPreview<T>> {
    let snapshot = snapshot(&CACHE, locator)?;
    expect_revision(&snapshot.revision, expected)?;
    Ok(GuardedPreview {
        revision: snapshot.revision.clone(),
        data: project(&snapshot.events),
    })
}

#[cfg(test)]
mod tests;
