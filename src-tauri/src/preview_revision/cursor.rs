//! Verify every ordered Cursor input in a fresh read transaction. The
//! in-memory index keeps row evidence, event boundaries and timeline summaries.

use super::{expect_revision, open_database, GuardedPreview};
use crate::cursor_agent_store;
use crate::cursor_sessions::{self, BubbleRef, PreviewWriter};
use crate::error::AppResult;
use crate::models::{PreviewEvent, UserPromptBrief, UserPromptList};
use crate::rollout::UserPromptCollector;
use rusqlite::{types::ValueRef, Statement};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::mem::size_of;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

const CACHE_BYTES: usize = 64 * 1024 * 1024;
const CACHE_SESSIONS: usize = 4;
// Keep exact comparison cheap for small inputs and compressible tool results.
// Each request still reads every referenced row in its own SQLite snapshot.
const MIN_PACKED_BYTES: usize = 8 * 1024;
const MAX_PACKED_BYTES: usize = 2 * 1024 * 1024;
const PACKED_SESSION_BYTES: usize = 16 * 1024 * 1024;
const INLINE_ROW_BYTES: usize = 4 * 1024;
// Composer indexes and CLI roots are often larger than their individual messages.
const INLINE_ANCHOR_BYTES: usize = 2 * 1024 * 1024;
const INLINE_SESSION_BYTES: usize = 16 * 1024 * 1024;
static CACHE: Mutex<SessionCache> = Mutex::new(SessionCache {
    entries: VecDeque::new(),
    readers: Vec::new(),
});

#[derive(PartialEq, Eq)]
enum Store {
    Composer,
    Agent(String),
}

impl Store {
    fn sql(&self) -> &'static str {
        match self {
            Self::Composer => cursor_sessions::PREVIEW_VALUE_SQL,
            Self::Agent(_) => cursor_agent_store::PREVIEW_BLOB_SQL,
        }
    }

    fn with_row<T>(
        &self,
        statement: &mut Statement<'_>,
        key: &str,
        read: impl FnOnce(Option<&[u8]>) -> AppResult<T>,
    ) -> AppResult<T> {
        let mut rows = statement.query([key])?;
        let bytes = match rows.next()?.map(|row| row.get_ref(0)).transpose()? {
            Some(ValueRef::Blob(bytes)) => Some(bytes),
            Some(ValueRef::Text(bytes)) if matches!(self, Self::Composer) => Some(bytes),
            Some(value) if matches!(self, Self::Agent(_)) => {
                return Err(rusqlite::Error::InvalidColumnType(
                    0,
                    "data".into(),
                    value.data_type(),
                )
                .into());
            }
            _ => None,
        };
        read(bytes)
    }
}

enum Proof {
    Missing,
    Bytes(Box<[u8]>),
    Packed(Box<[u8]>),
    Digest([u8; 32]),
}

#[derive(Default)]
struct VerificationBuffer {
    bytes: Vec<u8>,
    decoder: Option<zstd::bulk::Decompressor<'static>>,
}

impl VerificationBuffer {
    fn matches_packed(&mut self, packed: &[u8], data: &[u8]) -> bool {
        if !(MIN_PACKED_BYTES..=MAX_PACKED_BYTES).contains(&data.len()) {
            return false;
        }
        if self.decoder.is_none() {
            self.decoder = zstd::bulk::Decompressor::new().ok();
        }
        let Some(decoder) = &mut self.decoder else {
            return false;
        };
        // Bound the destination by the current SQLite row, never by the frame header.
        self.bytes.resize(data.len(), 0);
        decoder
            .decompress_to_buffer(packed, self.bytes.as_mut_slice())
            .ok()
            == Some(data.len())
            && self.bytes.as_slice() == data
    }
}

impl Proof {
    fn matches(&self, bytes: Option<&[u8]>, buffer: &mut VerificationBuffer) -> bool {
        match (self, bytes) {
            (Self::Missing, None) => true,
            (Self::Bytes(expected), Some(data)) => expected.as_ref() == data,
            (Self::Packed(packed), Some(data)) => buffer.matches_packed(packed, data),
            (Self::Digest(expected), Some(data)) => {
                let digest: [u8; 32] = Sha256::digest(data).into();
                digest == *expected
            }
            _ => false,
        }
    }

    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Bytes(bytes) | Self::Packed(bytes) => bytes.len(),
            _ => 0,
        }
    }
}

struct Evidence {
    revision: Sha256,
    inline_bytes: usize,
    packed_bytes: usize,
    compressor: Option<zstd::bulk::Compressor<'static>>,
}

impl Evidence {
    fn new(locator: &str) -> Self {
        let mut revision = Sha256::new();
        revision.update(b"agentvault-cursor-preview-v2");
        revision.update((locator.len() as u64).to_le_bytes());
        revision.update(locator.as_bytes());
        Self {
            revision,
            inline_bytes: 0,
            packed_bytes: 0,
            compressor: None,
        }
    }

    fn record(&mut self, key: &str, bytes: Option<&[u8]>, inline_limit: usize) -> Proof {
        // Length-prefix the row key and reserve independent representations for
        // missing rows and full-content digests. Record order comes from the anchor.
        self.revision.update((key.len() as u64).to_le_bytes());
        self.revision.update(key.as_bytes());
        let Some(bytes) = bytes else {
            self.revision.update([0]);
            return Proof::Missing;
        };
        self.revision.update([1]);
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        self.revision.update(digest);
        if bytes.len() <= inline_limit && self.inline_bytes + bytes.len() <= INLINE_SESSION_BYTES {
            self.inline_bytes += bytes.len();
            Proof::Bytes(bytes.into())
        } else {
            self.pack(bytes).unwrap_or(Proof::Digest(digest))
        }
    }

    fn pack(&mut self, bytes: &[u8]) -> Option<Proof> {
        if !(MIN_PACKED_BYTES..=MAX_PACKED_BYTES).contains(&bytes.len())
            || self.packed_bytes >= PACKED_SESSION_BYTES
        {
            return None;
        }
        if self.compressor.is_none() {
            self.compressor = zstd::bulk::Compressor::new(1).ok();
        }
        let packed = self.compressor.as_mut()?.compress(bytes).ok()?;
        if packed.len() > bytes.len() / 2 || self.packed_bytes + packed.len() > PACKED_SESSION_BYTES
        {
            return None;
        }
        self.packed_bytes += packed.len();
        Some(Proof::Packed(packed.into_boxed_slice()))
    }

    fn finish(self) -> String {
        format!(
            "preview-cursor-v2:{}",
            hex::encode(self.revision.finalize())
        )
    }
}

struct Record {
    key: String,
    proof: Proof,
}

impl Record {
    fn allocated_bytes(&self) -> usize {
        self.key.capacity() + self.proof.allocated_bytes()
    }
}

struct MessageRow {
    record: Record,
    bubble: Option<BubbleRef>,
}

struct CacheEntry {
    locator: String,
    store: Store,
    anchor: Record,
    messages: Vec<MessageRow>,
    revision: String,
    input_bytes: usize,
    // Cumulative event counts for a contiguous prefix of native rows. A native
    // row can project to zero or multiple events, including across a page edge.
    event_ends: Vec<usize>,
    timeline: Option<(UserPromptList, usize)>,
    projected: Option<(Vec<PreviewEvent>, usize)>,
}

impl CacheEntry {
    fn capture(
        store: Store,
        statement: &mut Statement<'_>,
        locator: &str,
        session: &str,
    ) -> AppResult<Self> {
        let mut evidence = Evidence::new(locator);
        let key = match &store {
            Store::Composer => format!("composerData:{session}"),
            Store::Agent(root) => root.clone(),
        };
        let (proof, order) = store.with_row(statement, &key, |bytes| {
            let order = match store {
                Store::Composer => cursor_sessions::preview_bubble_order(session, bytes)?
                    .into_iter()
                    .map(|bubble| (bubble.key(session), Some(bubble)))
                    .collect(),
                Store::Agent(_) => bytes
                    .map(cursor_agent_store::child_blob_ids)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|id| (id, None))
                    .collect::<Vec<_>>(),
            };
            Ok((evidence.record(&key, bytes, INLINE_ANCHOR_BYTES), order))
        })?;
        let anchor = Record { key, proof };
        let mut messages = Vec::with_capacity(order.len());
        for (key, bubble) in order {
            let proof = store.with_row(statement, &key, |bytes| {
                Ok(evidence.record(&key, bytes, INLINE_ROW_BYTES))
            })?;
            messages.push(MessageRow {
                record: Record { key, proof },
                bubble,
            });
        }
        let revision = evidence.finish();
        let input_bytes = size_of::<Self>()
            + locator.len()
            + revision.capacity()
            + match &store {
                Store::Agent(root) => root.capacity(),
                _ => 0,
            }
            + anchor.allocated_bytes()
            + messages.capacity() * size_of::<MessageRow>()
            + messages
                .iter()
                .map(|row| {
                    row.record.allocated_bytes()
                        + row.bubble.as_ref().map_or(0, BubbleRef::allocated_bytes)
                })
                .sum::<usize>();
        Ok(Self {
            locator: locator.to_owned(),
            store,
            anchor,
            messages,
            revision,
            input_bytes,
            event_ends: Vec::new(),
            timeline: None,
            projected: None,
        })
    }

    fn matches(&self, statement: &mut Statement<'_>, store: &Store) -> AppResult<bool> {
        if &self.store != store {
            return Ok(false);
        }
        let records =
            std::iter::once(&self.anchor).chain(self.messages.iter().map(|row| &row.record));
        let mut buffer = VerificationBuffer::default();
        for record in records {
            if !store.with_row(statement, &record.key, |bytes| {
                Ok(record.proof.matches(bytes, &mut buffer))
            })? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn project_row(
        store: &Store,
        statement: &mut Statement<'_>,
        row: &MessageRow,
        writer: &mut PreviewWriter<impl FnMut(PreviewEvent)>,
    ) -> AppResult<()> {
        let mut project = |bytes: Option<&[u8]>| {
            if let Some(bubble) = &row.bubble {
                cursor_sessions::project_bubble(bytes, bubble, writer);
            } else {
                cursor_agent_store::project_message(bytes, &row.record.key, writer);
            }
            Ok(())
        };
        // Byte copies were verified in this transaction. Other rows
        // still need a read from the same snapshot to construct their events.
        match &row.record.proof {
            Proof::Missing => project(None),
            Proof::Bytes(bytes) => project(Some(bytes)),
            Proof::Digest(_) | Proof::Packed(_) => {
                store.with_row(statement, &row.record.key, project)
            }
        }
    }

    fn page(
        &mut self,
        statement: &mut Statement<'_>,
        offset: usize,
        limit: usize,
    ) -> AppResult<Vec<PreviewEvent>> {
        let end = offset.saturating_add(limit);
        if offset == end {
            return Ok(Vec::new());
        }
        if let Some((events, _)) = &self.projected {
            return Ok(events.iter().skip(offset).take(limit).cloned().collect());
        }
        let first_row = self.event_ends.partition_point(|count| *count <= offset);
        let first_event = first_row
            .checked_sub(1)
            .map_or(0, |row| self.event_ends[row]);
        let mut events = Vec::new();
        let mut writer = PreviewWriter::new(first_event, offset..end, |event| events.push(event));
        for (index, row) in self.messages.iter().enumerate().skip(first_row) {
            if writer.next_index() >= end {
                break;
            }
            Self::project_row(&self.store, statement, row, &mut writer)?;
            if index == self.event_ends.len() {
                self.event_ends.push(writer.next_index());
            }
        }
        Ok(events)
    }

    fn prompts(&mut self, statement: &mut Statement<'_>) -> AppResult<UserPromptList> {
        if let Some((timeline, _)) = &self.timeline {
            return Ok(timeline.clone());
        }
        // Keep the previous fast warm-page path when the raw messages all
        // fitted in the small byte cache. Large sessions only stream the timeline.
        let small = self
            .messages
            .iter()
            .all(|row| matches!(&row.record.proof, Proof::Bytes(_) | Proof::Missing));
        let budget = CACHE_BYTES.saturating_sub(self.bytes());
        let mut projected = small.then(Vec::new);
        let mut heap_bytes = 0;
        let mut prompts = UserPromptCollector::default();
        let mut writer = PreviewWriter::new(0, 0..usize::MAX, |event: PreviewEvent| {
            prompts.push(&event, |event| {
                matches!(event.role.as_str(), "assistant" | "reasoning" | "tool_call")
            });
            if let Some(events) = projected.as_mut() {
                heap_bytes += event.timestamp.capacity()
                    + event.role.capacity()
                    + event.kind.capacity()
                    + event.text_summary.capacity()
                    + json_heap_bytes(&event.raw);
                events.push(event);
                if heap_bytes + events.capacity() * size_of::<PreviewEvent>() > budget {
                    projected = None;
                }
            }
        });
        self.event_ends.clear();
        for row in &self.messages {
            Self::project_row(&self.store, statement, row, &mut writer)?;
            self.event_ends.push(writer.next_index());
        }
        let timeline = prompts.finish();
        let bytes = timeline.prompts.capacity() * size_of::<UserPromptBrief>()
            + timeline
                .prompts
                .iter()
                .map(|prompt| {
                    prompt.timestamp.capacity()
                        + prompt.text.capacity()
                        + prompt.response.as_ref().map_or(0, |response| {
                            response.timestamp.capacity() + response.text.capacity()
                        })
                })
                .sum::<usize>();
        if self.bytes() + bytes <= CACHE_BYTES {
            self.timeline = Some((timeline.clone(), bytes));
        }
        if let Some(events) = projected {
            let bytes = heap_bytes + events.capacity() * size_of::<PreviewEvent>();
            if self.bytes() + bytes <= CACHE_BYTES {
                self.projected = Some((events, bytes));
            }
        }
        Ok(timeline)
    }

    fn bytes(&self) -> usize {
        self.input_bytes
            + self.event_ends.capacity() * size_of::<usize>()
            + self.timeline.as_ref().map_or(0, |(_, bytes)| *bytes)
            + self.projected.as_ref().map_or(0, |(_, bytes)| *bytes)
    }
}

// Estimate retained serde_json map and vector allocations for the existing
// cache budget, including results built while deriving the timeline.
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

#[derive(Default)]
struct SessionCache {
    entries: VecDeque<CacheEntry>,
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

    fn take(&mut self, locator: &str) -> Option<CacheEntry> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.locator == locator)?;
        self.entries.remove(index)
    }

    fn insert(&mut self, entry: CacheEntry) {
        if entry.bytes() > CACHE_BYTES {
            return;
        }
        self.entries.push_back(entry);
        while self.entries.len() > CACHE_SESSIONS
            || self.entries.iter().map(CacheEntry::bytes).sum::<usize>() > CACHE_BYTES
        {
            self.entries.pop_front();
        }
    }
}

fn read<T: Default>(
    cache: &Mutex<SessionCache>,
    locator_value: &str,
    expected: Option<&str>,
    project: impl FnOnce(&mut CacheEntry, &mut Statement<'_>) -> AppResult<T>,
) -> AppResult<GuardedPreview<T>> {
    let locator = cursor_sessions::decode_locator(locator_value)?;
    // First page and timeline can arrive together. Only one request at a time
    // builds or extends a given session's index.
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
    let previous = cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take(locator_value);
    let store = if locator.is_agent() {
        let Some(root) = cursor_agent_store::preview_root_id(&connection)? else {
            // CLI can have written its metadata table before creating blobs.
            let revision = Evidence::new(locator_value).finish();
            expect_revision(&revision, expected)?;
            return Ok(GuardedPreview {
                revision,
                data: T::default(),
            });
        };
        Store::Agent(root)
    } else {
        Store::Composer
    };
    let mut statement = connection.prepare(store.sql())?;
    let mut entry = match previous {
        Some(entry) if entry.matches(&mut statement, &store)? => entry,
        _ => CacheEntry::capture(store, &mut statement, locator_value, &locator.session)?,
    };

    // Keep the verified SQLite snapshot pinned for the page's indexed reads.
    let data = expect_revision(&entry.revision, expected)
        .and_then(|()| project(&mut entry, &mut statement));
    drop(statement);
    drop(connection);
    let revision = entry.revision.clone();
    cache
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(entry);
    Ok(GuardedPreview {
        revision,
        data: data?,
    })
}

pub(super) fn range(
    locator: &str,
    offset: usize,
    limit: usize,
    expected: Option<&str>,
) -> AppResult<GuardedPreview<Vec<PreviewEvent>>> {
    read(&CACHE, locator, expected, |entry, statement| {
        entry.page(statement, offset, limit)
    })
}

pub(super) fn prompts(
    locator: &str,
    expected: Option<&str>,
) -> AppResult<GuardedPreview<UserPromptList>> {
    read(&CACHE, locator, expected, CacheEntry::prompts)
}

#[cfg(test)]
mod tests;
